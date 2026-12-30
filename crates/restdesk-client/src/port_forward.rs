//! 端口转发主控端（参照 RustDesk `src/port_forward_mux.rs` 与 `src/port_forward.rs`）。
//!
//! 一条会话连接上通过 [`PortForwardChannel`] 多路复用承载多条转发通道：
//! - 每条通道有独立 `channel_id`、接收窗口与发送信用；
//! - `opened` 到达前最多发送 [`INITIAL_WINDOW`] 字节，随后按对端通告窗口重设；
//! - 本地消费数据达到阈值后发送 `window_update` 归还额度；
//! - 接收超过窗口视为协议违规，立即关闭该通道。

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use restdesk_protocol::frame::FrameKind;
use restdesk_protocol::message::{
    PortForwardChannel, PortForwardClose, PortForwardData, PortForwardOpen, PortForwardOpened,
    PortForwardWindowUpdate, encode_msg,
};
use restdesk_protocol::port_forward::{
    CHANNEL_WINDOW, MAX_CHANNELS, MAX_FRAME, RecvWindow, SendCredit, charge,
};
use restdesk_transport::Conn;

/// 等待被控端建立目标连接的超时时间。
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

struct ChannelEntry {
    credit: Arc<SendCredit>,
    window: Arc<Mutex<RecvWindow>>,
    inbound: Sender<Vec<u8>>,
    opened_tx: Option<Sender<Result<u32, String>>>,
    opened: bool,
    /// 串行化本通道的数据发送与本地关闭帧，保证 `close` 排在最后。
    send_lock: Arc<Mutex<()>>,
}

struct Inner {
    writer: Arc<Mutex<Conn>>,
    channels: Mutex<HashMap<i32, ChannelEntry>>,
    next_id: AtomicU32,
}

/// 可克隆的端口转发客户端：与所属会话共享连接和通道表，可移入后台线程使用。
#[derive(Clone)]
pub struct PortForwardClient {
    inner: Arc<Inner>,
}

impl PortForwardClient {
    /// 由会话内部构造（共享写端）。
    pub(crate) fn new(writer: Arc<Mutex<Conn>>) -> Self {
        Self {
            inner: Arc::new(Inner {
                writer,
                channels: Mutex::new(HashMap::new()),
                next_id: AtomicU32::new(1),
            }),
        }
    }

    /// 请求被控端连接 `target`（`主机:端口`），成功返回通道编号和接收远端数据的通道。
    pub fn open(&self, target: &str) -> Result<(i32, Receiver<Vec<u8>>), String> {
        let (host, port) = parse_target(target)?;
        let channel_id = self.allocate_id()?;
        let (wait_tx, wait_rx) = mpsc::channel();
        let (data_tx, data_rx) = mpsc::channel();
        {
            let mut channels = lock(&self.inner.channels);
            if channels.len() >= MAX_CHANNELS {
                return Err("端口转发通道数量已达上限".to_string());
            }
            channels.insert(
                channel_id,
                ChannelEntry {
                    credit: Arc::new(SendCredit::new(
                        restdesk_protocol::port_forward::INITIAL_WINDOW,
                    )),
                    window: Arc::new(Mutex::new(RecvWindow::new(CHANNEL_WINDOW))),
                    inbound: data_tx,
                    opened_tx: Some(wait_tx),
                    opened: false,
                    send_lock: Arc::new(Mutex::new(())),
                },
            );
        }
        let msg = PortForwardChannel::Open(PortForwardOpen {
            channel_id,
            host,
            port: i32::from(port),
            window: CHANNEL_WINDOW,
        });
        if let Err(e) = self.send_channel(&msg) {
            self.cleanup(channel_id, false);
            return Err(format!("发送端口转发请求失败：{e}"));
        }
        match wait_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(_window)) => Ok((channel_id, data_rx)),
            Ok(Err(message)) => {
                self.cleanup(channel_id, false);
                Err(message)
            }
            Err(_) => {
                self.cleanup(channel_id, true);
                Err("等待被控端建立端口转发超时".to_string())
            }
        }
    }

    /// 向指定转发通道发送数据（自动按协议上限分块并遵守发送窗口）。
    pub fn send(&self, channel_id: i32, data: &[u8]) -> Result<(), String> {
        if data.is_empty() {
            return Ok(());
        }
        for chunk in data.chunks(MAX_FRAME) {
            let (credit, send_lock) = {
                let channels = lock(&self.inner.channels);
                match channels.get(&channel_id) {
                    Some(entry) => (Arc::clone(&entry.credit), Arc::clone(&entry.send_lock)),
                    None => return Err("端口转发通道已关闭".to_string()),
                }
            };
            // 持有发送锁期间：先确认通道仍在，再等信用并发送，关闭帧会排在数据之后
            let _guard = lock(&send_lock);
            if !lock(&self.inner.channels).contains_key(&channel_id) {
                return Err("端口转发通道已关闭".to_string());
            }
            if !credit.wait_charge(charge(chunk.len())) {
                return Err("端口转发通道已关闭".to_string());
            }
            let msg = PortForwardChannel::Data(PortForwardData {
                channel_id,
                data: chunk.to_vec(),
            });
            if let Err(e) = self.send_channel(&msg) {
                drop(_guard);
                self.cleanup(channel_id, false);
                return Err(format!("发送端口转发数据失败：{e}"));
            }
        }
        Ok(())
    }

    /// 本地已消费（写入 socket）`len` 字节后调用，达到阈值时发送 `window_update`。
    pub fn confirm_drained(&self, channel_id: i32, len: usize) {
        let update = {
            let channels = lock(&self.inner.channels);
            match channels.get(&channel_id) {
                Some(entry) => lock(&entry.window).drained(len),
                None => None,
            }
        };
        if let Some(add) = update {
            let msg = PortForwardChannel::WindowUpdate(PortForwardWindowUpdate { channel_id, add });
            let _ = self.send_channel(&msg);
        }
    }

    /// 关闭指定转发通道（幂等）；对端已关闭时不会回发关闭帧。
    pub fn close(&self, channel_id: i32) {
        self.cleanup(channel_id, true);
    }

    /// 会话断开时关闭全部通道，唤醒等待信用的本地转发线程。
    pub fn close_all(&self) {
        let entries: Vec<(i32, ChannelEntry)> = lock(&self.inner.channels).drain().collect();
        for (_id, entry) in entries {
            entry.credit.close();
        }
    }

    /// 当前仍存在的通道数（测试/诊断用）。
    pub fn active_channels(&self) -> usize {
        lock(&self.inner.channels).len()
    }

    fn allocate_id(&self) -> Result<i32, String> {
        for _ in 0..MAX_CHANNELS * 2 {
            let raw = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
            // 与 RustDesk 的 int32 channel_id 对齐，跳过 0 与负数回绕。
            let id = (raw & 0x7fff_ffff) as i32;
            if id == 0 {
                continue;
            }
            if !lock(&self.inner.channels).contains_key(&id) {
                return Ok(id);
            }
        }
        Err("无法分配端口转发通道编号".to_string())
    }

    fn cleanup(&self, channel_id: i32, send_close: bool) {
        let removed = lock(&self.inner.channels).remove(&channel_id);
        let Some(entry) = removed else {
            return;
        };
        entry.credit.close();
        if send_close {
            let _guard = lock(&entry.send_lock);
            let _ = self.send_channel(&PortForwardChannel::Close(PortForwardClose { channel_id }));
        }
    }

    fn send_channel(&self, msg: &PortForwardChannel) -> io::Result<()> {
        let payload = encode_msg(msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        write_locked(&self.inner.writer, FrameKind::PortForwardChannel, &payload)
    }

    /// 读线程收到 `PortForwardChannel` 后交给客户端状态机处理。
    pub(crate) fn dispatch(&self, msg: PortForwardChannel) {
        match msg {
            PortForwardChannel::Open(_) => {}
            PortForwardChannel::Opened(opened) => self.on_opened(opened),
            PortForwardChannel::Data(data) => self.on_data(data),
            PortForwardChannel::Close(close) => {
                if let Some(entry) = lock(&self.inner.channels).remove(&close.channel_id) {
                    entry.credit.close();
                }
            }
            PortForwardChannel::WindowUpdate(update) => {
                let channels = lock(&self.inner.channels);
                if let Some(entry) = channels.get(&update.channel_id) {
                    entry.credit.add(update.add);
                }
            }
        }
    }

    fn on_opened(&self, opened: PortForwardOpened) {
        let waiter = {
            let mut channels = lock(&self.inner.channels);
            let Some(entry) = channels.get_mut(&opened.channel_id) else {
                return;
            };
            if entry.opened {
                return;
            }
            entry.opened = true;
            let waiter = entry.opened_tx.take();
            if opened.success {
                entry.credit.raise_initial(opened.window);
                Some((waiter, true, opened.message))
            } else {
                let entry = channels.remove(&opened.channel_id);
                if let Some(entry) = entry {
                    entry.credit.close();
                }
                Some((waiter, false, opened.message))
            }
        };
        if let Some((waiter, success, message)) = waiter {
            if let Some(tx) = waiter {
                if success {
                    let _ = tx.send(Ok(opened.window));
                } else {
                    let msg = if message.is_empty() {
                        "被控端拒绝了端口转发".to_string()
                    } else {
                        message
                    };
                    let _ = tx.send(Err(msg));
                }
            }
        }
    }

    fn on_data(&self, data: PortForwardData) {
        let removed = {
            let mut channels = lock(&self.inner.channels);
            let Some(entry) = channels.get(&data.channel_id) else {
                return;
            };
            let accepted = lock(&entry.window).accept(data.data.len());
            if accepted && entry.inbound.send(data.data).is_ok() {
                return;
            }
            if !accepted {
                log::warn!("端口转发通道 {} 超过接收窗口", data.channel_id);
            }
            channels.remove(&data.channel_id)
        };
        if let Some(entry) = removed {
            entry.credit.close();
            // 等已开始发送的数据写完，再告知对端停止发送
            let _guard = lock(&entry.send_lock);
            let _ = self.send_channel(&PortForwardChannel::Close(PortForwardClose {
                channel_id: data.channel_id,
            }));
        }
    }
}

/// 解析 `主机:端口`（允许 `[IPv6]:端口`），拒绝空白/控制字符与 0 端口。
fn parse_target(target: &str) -> Result<(String, u16), String> {
    let target = target.trim();
    if target.is_empty()
        || target.len() > 255
        || target.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("端口转发目标地址无效（格式：主机:端口）".to_string());
    }
    let (host, port_text) = target
        .rsplit_once(':')
        .ok_or_else(|| "端口转发目标地址无效（格式：主机:端口）".to_string())?;
    let port = port_text
        .parse::<u16>()
        .map_err(|_| "端口转发目标端口必须是 1-65535".to_string())?;
    if port == 0 {
        return Err("端口转发目标端口必须是 1-65535".to_string());
    }
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty() {
        return Err("端口转发目标主机不能为空".to_string());
    }
    Ok((host.to_string(), port))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn write_locked(writer: &Mutex<Conn>, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    lock(writer).write_frame(kind, payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 目标地址解析支持主机与IPv6并拒绝非法输入() {
        assert_eq!(
            parse_target("127.0.0.1:3389").unwrap(),
            ("127.0.0.1".to_string(), 3389)
        );
        assert_eq!(parse_target("[::1]:22").unwrap(), ("::1".to_string(), 22));
        assert!(parse_target("").is_err());
        assert!(parse_target("127.0.0.1").is_err());
        assert!(parse_target("127.0.0.1:0").is_err());
        assert!(parse_target("127.0.0.1:70000").is_err());
        assert!(parse_target("127.0.0.1 :80").is_err());
        assert!(parse_target(":80").is_err());
    }

    #[test]
    fn 通道状态机按opened窗口与关闭事件工作() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || listener.accept().unwrap().0);
        let client_conn = Conn::connect(addr, Some(Duration::from_secs(2))).unwrap();
        let server_stream = server.join().unwrap();
        let mut server_conn = Conn::new(server_stream).unwrap();
        let pf = PortForwardClient::new(Arc::new(Mutex::new(client_conn)));

        // 直接插入通道模拟 open 已完成插入、等待 opened 的状态
        let (wait_tx, wait_rx) = mpsc::channel();
        let (data_tx, data_rx) = mpsc::channel();
        lock(&pf.inner.channels).insert(
            5,
            ChannelEntry {
                credit: Arc::new(SendCredit::new(
                    restdesk_protocol::port_forward::INITIAL_WINDOW,
                )),
                window: Arc::new(Mutex::new(RecvWindow::new(CHANNEL_WINDOW))),
                inbound: data_tx,
                opened_tx: Some(wait_tx),
                opened: false,
                send_lock: Arc::new(Mutex::new(())),
            },
        );
        pf.dispatch(PortForwardChannel::Opened(PortForwardOpened {
            channel_id: 5,
            success: true,
            message: String::new(),
            window: CHANNEL_WINDOW,
        }));
        assert_eq!(
            wait_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            Ok(CHANNEL_WINDOW)
        );
        pf.dispatch(PortForwardChannel::Data(PortForwardData {
            channel_id: 5,
            data: b"ping".to_vec(),
        }));
        assert_eq!(
            data_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            b"ping"
        );
        pf.dispatch(PortForwardChannel::Close(PortForwardClose {
            channel_id: 5,
        }));
        assert!(data_rx.recv_timeout(Duration::from_millis(50)).is_err());
        assert_eq!(pf.active_channels(), 0);

        // 失败结果应通知 waiting 的 open 调用
        let (wait_tx, wait_rx) = mpsc::channel();
        let (data_tx, _data_rx) = mpsc::channel();
        lock(&pf.inner.channels).insert(
            6,
            ChannelEntry {
                credit: Arc::new(SendCredit::new(
                    restdesk_protocol::port_forward::INITIAL_WINDOW,
                )),
                window: Arc::new(Mutex::new(RecvWindow::new(CHANNEL_WINDOW))),
                inbound: data_tx,
                opened_tx: Some(wait_tx),
                opened: false,
                send_lock: Arc::new(Mutex::new(())),
            },
        );
        pf.dispatch(PortForwardChannel::Opened(PortForwardOpened {
            channel_id: 6,
            success: false,
            message: "连接被拒绝".into(),
            window: 0,
        }));
        assert_eq!(
            wait_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            Err("连接被拒绝".to_string())
        );
        assert_eq!(pf.active_channels(), 0);

        // 窗口更新会写出 WindowUpdate 帧
        let (data_tx, _data_rx) = mpsc::channel();
        lock(&pf.inner.channels).insert(
            7,
            ChannelEntry {
                credit: Arc::new(SendCredit::new(
                    restdesk_protocol::port_forward::INITIAL_WINDOW,
                )),
                window: Arc::new(Mutex::new(RecvWindow::new(CHANNEL_WINDOW))),
                inbound: data_tx,
                opened_tx: None,
                opened: true,
                send_lock: Arc::new(Mutex::new(())),
            },
        );
        let big = vec![0u8; 64 * 1024];
        pf.dispatch(PortForwardChannel::Data(PortForwardData {
            channel_id: 7,
            data: big.clone(),
        }));
        pf.confirm_drained(7, big.len());
        pf.confirm_drained(7, big.len());
        let (kind, payload) = server_conn.read_frame().unwrap();
        assert_eq!(kind, FrameKind::PortForwardChannel);
        assert_eq!(
            restdesk_protocol::decode_msg::<PortForwardChannel>(&payload).unwrap(),
            PortForwardChannel::WindowUpdate(PortForwardWindowUpdate {
                channel_id: 7,
                add: 128 * 1024,
            })
        );
        pf.close_all();
    }
}
