//! 本地端口转发监听：在 127.0.0.1 上监听本地端口，把连接经会话隧道转发到被控端目标服务。
//!
//! 参照 RustDesk 端口转发：仅监听回环地址，避免把隧道暴露给局域网其他主机。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use restdesk_client::PortForwardClient;

/// 单个本地转发最多同时保持的连接数。
const MAX_CONNECTIONS: usize = 32;
/// 接受循环空闲休眠时间。
const ACCEPT_IDLE: Duration = Duration::from_millis(15);

/// 一条本地端口转发绑定（析构或 `stop` 时关闭监听与已建立的连接）。
pub struct PortForwardBinding {
    local_port: u16,
    target: String,
    stop: Arc<AtomicBool>,
    active: Arc<Mutex<HashMap<i32, ()>>>,
    client: PortForwardClient,
    accept_thread: Option<JoinHandle<()>>,
}

impl PortForwardBinding {
    /// 在 `127.0.0.1:local_port` 启动监听（端口为 0 时自动选择空闲端口）。
    pub fn start(
        client: PortForwardClient,
        local_port: u16,
        target: impl Into<String>,
    ) -> Result<Self, String> {
        let target = target.into();
        let listener = TcpListener::bind(("127.0.0.1", local_port))
            .map_err(|e| format!("无法监听本地端口 {local_port}：{e}"))?;
        let actual_port = listener
            .local_addr()
            .map_err(|e| format!("读取本地监听地址失败：{e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("设置监听为非阻塞失败：{e}"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let active: Arc<Mutex<HashMap<i32, ()>>> = Arc::new(Mutex::new(HashMap::new()));
        let thread_stop = Arc::clone(&stop);
        let thread_active = Arc::clone(&active);
        let thread_client = client.clone();
        let thread_target = target.clone();
        let accept_thread = thread::Builder::new()
            .name("restdesk-app-pf-listen".to_string())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((local, _)) => {
                            // 超过连接上限时直接关闭新连接
                            if lock(&thread_active).len() >= MAX_CONNECTIONS {
                                let _ = local.shutdown(Shutdown::Both);
                                continue;
                            }
                            let pf = thread_client.clone();
                            let target = thread_target.clone();
                            let active = Arc::clone(&thread_active);
                            let stop = Arc::clone(&thread_stop);
                            let _ = thread::Builder::new()
                                .name("restdesk-app-pf-conn".to_string())
                                .spawn(move || {
                                    handle_local_connection(local, pf, target, active, stop)
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(ACCEPT_IDLE);
                        }
                        Err(_) => {
                            if thread_stop.load(Ordering::Relaxed) {
                                break;
                            }
                            thread::sleep(ACCEPT_IDLE);
                        }
                    }
                }
            })
            .map_err(|e| format!("启动端口转发线程失败：{e}"))?;
        Ok(Self {
            local_port: actual_port,
            target,
            stop,
            active,
            client,
            accept_thread: Some(accept_thread),
        })
    }

    /// 实际监听的本地端口（`127.0.0.1`）。
    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    /// 被控端目标地址。
    pub fn target(&self) -> &str {
        &self.target
    }

    /// 停止监听并关闭全部已建立的转发连接（幂等）。
    pub fn stop(&mut self) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        // 关闭当前全部转发连接，使对应连接线程退出
        let ids: Vec<i32> = lock(&self.active).keys().copied().collect();
        for id in ids {
            self.client.close(id);
        }
        lock(&self.active).clear();
        // 唤醒可能阻塞在 accept 的线程（非阻塞模式下仅作兜底）
        let _ = TcpStream::connect(("127.0.0.1", self.local_port));
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PortForwardBinding {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 处理一条本地 TCP 连接：双向桥接本地套接字与会话端口转发通道。
fn handle_local_connection(
    local: TcpStream,
    client: PortForwardClient,
    target: String,
    active: Arc<Mutex<HashMap<i32, ()>>>,
    stop: Arc<AtomicBool>,
) {
    if stop.load(Ordering::Relaxed) {
        let _ = local.shutdown(Shutdown::Both);
        return;
    }
    let _ = local.set_nodelay(true);
    let (id, incoming) = match client.open(&target) {
        Ok(v) => v,
        Err(e) => {
            log::debug!("端口转发连接目标 {target} 失败: {e}");
            let _ = local.shutdown(Shutdown::Both);
            return;
        }
    };
    if stop.load(Ordering::Relaxed) {
        client.close(id);
        let _ = local.shutdown(Shutdown::Both);
        return;
    }
    lock(&active).insert(id, ());
    let mut local_reader = match local.try_clone() {
        Ok(s) => s,
        Err(_) => {
            client.close(id);
            lock(&active).remove(&id);
            return;
        }
    };
    let mut local_writer = local;
    let read_pf = client.clone();
    let read_active = Arc::clone(&active);
    let reader = thread::Builder::new()
        .name("restdesk-app-pf-up".to_string())
        .spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match local_reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if read_pf.send(id, &buf[..n]).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = local_reader.shutdown(Shutdown::Both);
            read_pf.close(id);
            lock(&read_active).remove(&id);
        });

    // 当前线程接收被控端回传数据并写入本地连接
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match incoming.recv_timeout(Duration::from_millis(200)) {
            Ok(data) => {
                if local_writer.write_all(&data).is_err() {
                    break;
                }
                // 参照 RustDesk：本地 socket 消费后归还窗口额度
                client.confirm_drained(id, data.len());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = local_writer.shutdown(Shutdown::Both);
    client.close(id);
    lock(&active).remove(&id);
    if let Ok(handle) = reader {
        let _ = handle.join();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
