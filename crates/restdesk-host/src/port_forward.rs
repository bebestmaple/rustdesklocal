//! 被控端端口转发多路复用（参照 RustDesk `src/server/port_forward_mux.rs` 与
//! `src/port_forward_mux.rs`）。
//!
//! - 同一会话连接上可同时承载多条通道，每条通道独立 `channel_id` 与窗口；
//! - 主控端在收到 `opened` 前最多可管道化 [`INITIAL_WINDOW`] 字节，被控端连接目标期间
//!   先缓存，连接成功后授予完整 [`CHANNEL_WINDOW`] 并发送 `opened`；
//! - 目标服务发回的数据受主控端通告窗口约束，主控端通过 `window_update` 追加信用；
//! - 任一方向超过窗口视为协议违规，立即移除通道并发送一次 `close`；
//! - 对端关闭不回声 `close`，只有本地原因结束时才发送一次 `close`；
//! - 隧道权限在每次 `open` 时实时检查，会话中关闭「端口转发」权限只拒绝新通道，
//!   已建立通道继续工作（与 RustDesk 一致）。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use restdesk_protocol::frame::FrameKind;
use restdesk_protocol::message::{
    PortForwardChannel, PortForwardClose, PortForwardData, PortForwardOpen, PortForwardOpened,
    PortForwardWindowUpdate, encode_msg,
};
use restdesk_protocol::netaddr::is_lan_ip;
use restdesk_protocol::port_forward::{
    CHANNEL_WINDOW, INITIAL_WINDOW, MAX_CHANNELS, MAX_FRAME, RecvWindow, SendCredit, charge,
    effective_window,
};
use restdesk_transport::Conn;

/// 连接目标服务的超时时间（参照 RustDesk `CONNECT_TIMEOUT_MS`）。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// 来自会话主控端的数据/关闭事件。
enum PfInbound {
    Data(Vec<u8>),
    Close,
    Violation,
}

struct Shared {
    id: i32,
    /// 目标服务 -> 主控端的发送信用（额度来自主控端通告窗口）。
    credit: Arc<SendCredit>,
    /// 主控端 -> 目标服务的接收窗口。
    window: Arc<Mutex<RecvWindow>>,
    stop: AtomicBool,
    close_sent: AtomicBool,
    /// 已连接目标的克隆，用于关闭时唤醒阻塞在目标 socket 上的线程。
    socket: Mutex<Option<TcpStream>>,
    /// 串行化本通道的数据帧与关闭帧，确保 `close` 永远排在最后。
    frame_lock: Mutex<()>,
}

impl Shared {
    fn wake(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.credit.close();
        self.shutdown_socket();
    }

    fn shutdown_socket(&self) {
        if let Some(stream) = lock(&self.socket).as_ref() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

struct Entry {
    inbound: Sender<PfInbound>,
    shared: Arc<Shared>,
}

/// 被控端端口转发多路复用器（会话线程持有，各通道使用独立工作线程）。
#[derive(Clone)]
pub(crate) struct PortForwardMux {
    writer: Arc<Mutex<Conn>>,
    channels: Arc<Mutex<HashMap<i32, Entry>>>,
    session_stop: Arc<AtomicBool>,
    /// 登录阶段绑定的唯一端口转发目标（`主机:端口`），后续通道只能打开该目标
    login_target: String,
}

impl PortForwardMux {
    pub fn new(
        writer: Arc<Mutex<Conn>>,
        session_stop: Arc<AtomicBool>,
        login_target: impl Into<String>,
    ) -> Self {
        Self {
            writer,
            channels: Arc::new(Mutex::new(HashMap::new())),
            session_stop,
            login_target: login_target.into(),
        }
    }

    /// 处理一帧通道消息；`tunnel_permitted` 只在 `open` 时求值（与 RustDesk 一致）。
    pub fn handle(&self, msg: PortForwardChannel, tunnel_permitted: impl FnOnce() -> bool) {
        match msg {
            PortForwardChannel::Open(open) => {
                let permitted = tunnel_permitted();
                self.on_open(open, permitted);
            }
            PortForwardChannel::Data(data) => self.on_data(data),
            PortForwardChannel::Close(close) => self.on_close(close.channel_id),
            PortForwardChannel::WindowUpdate(update) => {
                if let Some(shared) = self.shared(&update.channel_id) {
                    shared.credit.add(update.add);
                }
            }
            PortForwardChannel::Opened(opened) => {
                log::debug!("忽略被控端收到的 opened（通道 {}）", opened.channel_id);
            }
        }
    }

    /// 会话结束时清理全部通道（不发送 close 帧，连接本身已结束）。
    pub fn close_all(&self) {
        let entries: Vec<Entry> = lock(&self.channels).drain().map(|(_, e)| e).collect();
        for entry in entries {
            entry.shared.wake();
        }
    }

    #[cfg(test)]
    pub fn active_channels(&self) -> usize {
        lock(&self.channels).len()
    }

    fn shared(&self, id: &i32) -> Option<Arc<Shared>> {
        lock(&self.channels).get(id).map(|e| Arc::clone(&e.shared))
    }

    fn send_channel(&self, msg: &PortForwardChannel) -> io::Result<()> {
        let payload = encode_msg(msg)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        write_locked(&self.writer, FrameKind::PortForwardChannel, &payload)
    }

    fn reply_opened(&self, id: i32, success: bool, message: &str, window: u32) {
        let _ = self.send_channel(&PortForwardChannel::Opened(PortForwardOpened {
            channel_id: id,
            success,
            message: message.to_string(),
            window,
        }));
    }

    fn send_close_once(&self, shared: &Shared) {
        let _guard = lock(&shared.frame_lock);
        if shared.close_sent.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.send_channel(&PortForwardChannel::Close(PortForwardClose {
            channel_id: shared.id,
        }));
    }

    fn remove_if_same(&self, shared: &Arc<Shared>) {
        let mut channels = lock(&self.channels);
        if channels
            .get(&shared.id)
            .map(|entry| Arc::ptr_eq(&entry.shared, shared))
            .unwrap_or(false)
        {
            channels.remove(&shared.id);
        }
    }

    /// 本地原因（目标 EOF / 写目标失败 / 本地异常）结束通道：发送一次 close 并唤醒对向线程。
    fn finish_local(&self, shared: &Arc<Shared>) {
        self.remove_if_same(shared);
        // 先置停止标记，阻止对向线程再发新数据，再发送一次 close
        shared.stop.store(true, Ordering::SeqCst);
        if !self.session_stop.load(Ordering::Relaxed) {
            self.send_close_once(shared);
        }
        shared.wake();
    }

    /// 协议违规：立即移除并通知对端关闭，不再接收该通道后续数据。
    fn finish_violation(&self, shared: &Arc<Shared>, notify: Option<&Sender<PfInbound>>) {
        self.remove_if_same(shared);
        shared.stop.store(true, Ordering::SeqCst);
        self.send_close_once(shared);
        if let Some(tx) = notify {
            let _ = tx.send(PfInbound::Violation);
        }
        shared.wake();
    }

    fn on_open(&self, open: PortForwardOpen, permitted: bool) {
        let id = open.channel_id;
        if id <= 0 {
            self.reply_opened(id, false, "端口转发通道编号无效", 0);
            return;
        }
        if !permitted {
            self.reply_opened(id, false, "被控端未允许端口转发", 0);
            return;
        }
        if lock(&self.channels).len() >= MAX_CHANNELS {
            self.reply_opened(id, false, "端口转发通道数量已达上限", 0);
            return;
        }
        if lock(&self.channels).contains_key(&id) {
            // RustDesk：重复 open 正在使用的通道直接忽略
            log::debug!("忽略正在使用的端口转发通道 {id} 的重复 open");
            return;
        }
        if !(1..=65535).contains(&open.port) {
            self.reply_opened(id, false, "端口转发目标端口无效", 0);
            return;
        }
        // 参照 RustDesk PortForwardMux::on_open：先规范化目标，再与登录目标严格比对
        let (host, _port, normalized) =
            match restdesk_protocol::port_forward::normalize_target(&open.host, open.port as u32) {
                Ok(v) => v,
                Err(err) => {
                    self.reply_opened(id, false, &err, 0);
                    return;
                }
            };
        if normalized != self.login_target {
            log::info!(
                "端口转发通道 {id} 请求目标 {normalized} 与登录目标 {} 不一致，拒绝",
                self.login_target
            );
            self.reply_opened(id, false, "端口转发目标未授权", 0);
            return;
        }
        let addrs = match resolve_lan_target(&host, open.port as u16) {
            Ok(addrs) => addrs,
            Err(err) => {
                log::info!("端口转发目标不可用（{host}:{}）：{err}", open.port);
                self.reply_opened(id, false, &err, 0);
                return;
            }
        };
        let (inbound_tx, inbound_rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            id,
            credit: Arc::new(SendCredit::new(effective_window(open.window))),
            window: Arc::new(Mutex::new(RecvWindow::new(INITIAL_WINDOW))),
            stop: AtomicBool::new(false),
            close_sent: AtomicBool::new(false),
            socket: Mutex::new(None),
            frame_lock: Mutex::new(()),
        });
        {
            let mut channels = lock(&self.channels);
            if channels.len() >= MAX_CHANNELS {
                drop(channels);
                self.reply_opened(id, false, "端口转发通道数量已达上限", 0);
                return;
            }
            channels.insert(
                id,
                Entry {
                    inbound: inbound_tx,
                    shared: Arc::clone(&shared),
                },
            );
        }
        let mux = self.clone();
        let worker_shared = Arc::clone(&shared);
        let spawned = thread::Builder::new()
            .name(format!("restdesk-host-pf-{id}"))
            .spawn(move || {
                channel_worker(mux, id, host, addrs, inbound_rx, worker_shared);
            });
        if let Err(e) = spawned {
            log::warn!("启动端口转发工作线程失败: {e}");
            self.remove_if_same(&shared);
            self.reply_opened(id, false, &format!("启动端口转发线程失败：{e}"), 0);
        }
    }

    fn on_data(&self, data: PortForwardData) {
        let (sender, shared) = match lock(&self.channels).get(&data.channel_id) {
            Some(entry) => (entry.inbound.clone(), Arc::clone(&entry.shared)),
            None => {
                log::debug!("端口转发通道 {} 的数据到达未知通道", data.channel_id);
                return;
            }
        };
        let accepted = lock(&shared.window).accept(data.data.len());
        if !accepted {
            log::warn!("端口转发通道 {} 超过接收窗口", data.channel_id);
            self.finish_violation(&shared, Some(&sender));
            return;
        }
        if sender.send(PfInbound::Data(data.data)).is_err() {
            // 工作线程已退出：只移除通道，不额外发送 close（与对端关闭一致）
            self.remove_if_same(&shared);
        }
    }

    fn on_close(&self, id: i32) {
        let entry = lock(&self.channels).remove(&id);
        match entry {
            Some(entry) => {
                // 对端关闭：通知工作线程结束但不回声 close
                let _ = entry.inbound.send(PfInbound::Close);
                entry.shared.wake();
            }
            None => log::debug!("端口转发关闭通知到达未知通道 {id}"),
        }
    }
}

/// 单条通道生命周期：连接目标 -> 发送 opened -> 双工转发。
fn channel_worker(
    mux: PortForwardMux,
    id: i32,
    host: String,
    addrs: Vec<SocketAddr>,
    inbound_rx: Receiver<PfInbound>,
    shared: Arc<Shared>,
) {
    let stream = match connect_target(&addrs) {
        Ok(stream) => stream,
        Err(err) => {
            log::info!("端口转发目标连接失败（{host}:{id}）：{err}");
            if !shared.stop.load(Ordering::Relaxed) && !mux.session_stop.load(Ordering::Relaxed) {
                mux.reply_opened(id, false, &err, 0);
            }
            mux.remove_if_same(&shared);
            shared.credit.close();
            return;
        }
    };
    if shared.stop.load(Ordering::Relaxed) || mux.session_stop.load(Ordering::Relaxed) {
        let _ = stream.shutdown(Shutdown::Both);
        mux.remove_if_same(&shared);
        shared.credit.close();
        return;
    }
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let reader_stream = match stream.try_clone() {
        Ok(reader) => reader,
        Err(e) => {
            mux.reply_opened(id, false, &format!("克隆端口转发目标连接失败：{e}"), 0);
            mux.remove_if_same(&shared);
            shared.credit.close();
            return;
        }
    };
    let socket_clone = match stream.try_clone() {
        Ok(socket) => socket,
        Err(e) => {
            mux.reply_opened(id, false, &format!("克隆端口转发目标连接失败：{e}"), 0);
            mux.remove_if_same(&shared);
            shared.credit.close();
            return;
        }
    };
    *lock(&shared.socket) = Some(socket_clone);
    // 在 opened 发出前授予完整窗口，确保主控端收到的窗口与可发送额度一致
    lock(&shared.window).grant(CHANNEL_WINDOW - INITIAL_WINDOW);
    if mux
        .send_channel(&PortForwardChannel::Opened(PortForwardOpened {
            channel_id: id,
            success: true,
            message: String::new(),
            window: CHANNEL_WINDOW,
        }))
        .is_err()
    {
        // 会话连接已断开：不必发送 close
        mux.remove_if_same(&shared);
        shared.wake();
        return;
    }
    let reader_mux = mux.clone();
    let reader_shared = Arc::clone(&shared);
    let reader_spawned = thread::Builder::new()
        .name(format!("restdesk-host-pf-read-{id}"))
        .spawn(move || target_reader_loop(reader_stream, reader_mux, reader_shared));
    if let Err(e) = reader_spawned {
        log::warn!("启动端口转发读线程失败: {e}");
        mux.finish_local(&shared);
        return;
    }

    let mut writer = stream;
    loop {
        if shared.stop.load(Ordering::Relaxed) || mux.session_stop.load(Ordering::Relaxed) {
            break;
        }
        match inbound_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(PfInbound::Data(data)) => {
                if writer.write_all(&data).is_err() {
                    mux.finish_local(&shared);
                    return;
                }
                if let Some(add) = lock(&shared.window).drained(data.len()) {
                    let msg = PortForwardChannel::WindowUpdate(PortForwardWindowUpdate {
                        channel_id: id,
                        add,
                    });
                    if mux.send_channel(&msg).is_err() {
                        // 会话连接消失：清理但不再发 close
                        mux.remove_if_same(&shared);
                        shared.wake();
                        return;
                    }
                }
            }
            Ok(PfInbound::Close) | Ok(PfInbound::Violation) => break,
            Err(RecvTimeoutError::Timeout) => {
                if shared.stop.load(Ordering::Relaxed) || mux.session_stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    mux.remove_if_same(&shared);
    shared.wake();
}

/// 目标服务 -> 主控端：按发送信用分帧读取并写入会话。
fn target_reader_loop(mut reader: TcpStream, mux: PortForwardMux, shared: Arc<Shared>) {
    let mut scratch = vec![0u8; MAX_FRAME];
    loop {
        if shared.stop.load(Ordering::Relaxed) || mux.session_stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(allow) = shared.credit.take(MAX_FRAME) else {
            return;
        };
        if shared.stop.load(Ordering::Relaxed) || mux.session_stop.load(Ordering::Relaxed) {
            shared.credit.add(allow as u32);
            return;
        }
        let got = match reader.read(&mut scratch[..allow]) {
            Ok(0) => {
                shared.credit.add(allow as u32);
                break;
            }
            Ok(n) => {
                let spent = charge(n);
                if (spent as usize) < allow {
                    shared.credit.add(allow as u32 - spent);
                }
                n
            }
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {
                shared.credit.add(allow as u32);
                continue;
            }
            Err(_) => {
                shared.credit.add(allow as u32);
                break;
            }
        };
        let msg = PortForwardChannel::Data(PortForwardData {
            channel_id: shared.id,
            data: scratch[..got].to_vec(),
        });
        // 与关闭帧共用通道锁：已开始发送的数据会先写完，置停止标记后不再发新帧
        let frame_guard = lock(&shared.frame_lock);
        if shared.stop.load(Ordering::Relaxed) || mux.session_stop.load(Ordering::Relaxed) {
            drop(frame_guard);
            return;
        }
        let send_result = mux.send_channel(&msg);
        drop(frame_guard);
        if send_result.is_err() {
            // 会话连接消失：清理但不再发 close
            mux.remove_if_same(&shared);
            shared.wake();
            return;
        }
    }
    // 对端关闭/违规/会话结束已经触发 stop，不会再走本地关闭分支
    if shared.stop.load(Ordering::Relaxed) {
        return;
    }
    if mux.session_stop.load(Ordering::Relaxed) {
        shared.wake();
        return;
    }
    mux.finish_local(&shared);
}

fn resolve_lan_target(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("无法解析端口转发目标：{e}"))?
        .filter(|addr| is_lan_ip(addr.ip()))
        .collect();
    if addrs.is_empty() {
        return Err("端口转发仅支持局域网目标地址".to_string());
    }
    Ok(addrs)
}

fn connect_target(addrs: &[SocketAddr]) -> Result<TcpStream, String> {
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(addr, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(format!(
        "连接端口转发目标失败：{}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "未知错误".to_string())
    ))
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
    use restdesk_protocol::decode_msg;

    #[test]
    fn 非局域网目标在打开阶段即被拒绝() {
        assert!(resolve_lan_target("8.8.8.8", 53).is_err());
        assert!(resolve_lan_target("127.0.0.1", 80).is_ok());
        assert!(resolve_lan_target("localhost", 80).is_ok());
    }

    #[test]
    fn 多通道复用回显并执行权限校验与窗口违规关闭() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        // 回显目标
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let echo_addr = listener.local_addr().unwrap();
        let accept_thread = thread::spawn(move || {
            let mut conns = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                conns.push(stream.try_clone().unwrap());
                thread::spawn(move || {
                    let mut buf = [0u8; 4096];
                    loop {
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        if stream.write_all(&buf[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
            conns
        });
        // 模拟会话连接（mux 写端 -> 测试端读帧）
        let session_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let session_addr = session_listener.local_addr().unwrap();
        let server = thread::spawn(move || session_listener.accept().unwrap().0);
        let client_conn = Conn::connect(session_addr, Some(Duration::from_secs(2))).unwrap();
        let server_stream = server.join().unwrap();
        let mut peer = Conn::new(server_stream).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let echo_target = format!("127.0.0.1:{}", echo_addr.port());
        let mux = PortForwardMux::new(
            Arc::new(Mutex::new(client_conn)),
            Arc::clone(&stop),
            echo_target,
        );

        let read_channel = |peer: &mut Conn| -> PortForwardChannel {
            loop {
                let (kind, payload) = peer.read_frame().unwrap();
                if kind == FrameKind::PortForwardChannel {
                    return decode_msg::<PortForwardChannel>(&payload).unwrap();
                }
            }
        };

        // 与登录目标不一致的请求即使目标本身是局域网地址也被拒绝
        mux.handle(
            PortForwardChannel::Open(PortForwardOpen {
                channel_id: 99,
                host: "127.0.0.2".into(),
                port: echo_addr.port() as i32,
                window: CHANNEL_WINDOW,
            }),
            || true,
        );
        match read_channel(&mut peer) {
            PortForwardChannel::Opened(o) => {
                assert_eq!(o.channel_id, 99);
                assert!(!o.success);
                assert!(o.message.contains("未授权"), "意外提示: {}", o.message);
            }
            other => panic!("期望 opened，实际 {other:?}"),
        }

        // 权限关闭：拒绝打开
        mux.handle(
            PortForwardChannel::Open(PortForwardOpen {
                channel_id: 1,
                host: "127.0.0.1".into(),
                port: echo_addr.port() as i32,
                window: CHANNEL_WINDOW,
            }),
            || false,
        );
        match read_channel(&mut peer) {
            PortForwardChannel::Opened(o) => {
                assert_eq!(o.channel_id, 1);
                assert!(!o.success);
            }
            other => panic!("期望 opened，实际 {other:?}"),
        }

        // 两条通道同时打开并各自回显
        for id in 1..=2 {
            mux.handle(
                PortForwardChannel::Open(PortForwardOpen {
                    channel_id: id,
                    host: "127.0.0.1".into(),
                    port: echo_addr.port() as i32,
                    window: CHANNEL_WINDOW,
                }),
                || true,
            );
            match read_channel(&mut peer) {
                PortForwardChannel::Opened(o) => {
                    assert_eq!(o.channel_id, id);
                    assert!(o.success, "打开失败: {}", o.message);
                    assert_eq!(o.window, CHANNEL_WINDOW);
                }
                other => panic!("期望 opened，实际 {other:?}"),
            }
        }
        assert_eq!(mux.active_channels(), 2);
        for (id, text) in [(1, b"one".as_slice()), (2, b"two".as_slice())] {
            mux.handle(
                PortForwardChannel::Data(PortForwardData {
                    channel_id: id,
                    data: text.to_vec(),
                }),
                || true,
            );
            match read_channel(&mut peer) {
                PortForwardChannel::Data(d) => {
                    assert_eq!(d.channel_id, id);
                    assert_eq!(d.data, text);
                }
                other => panic!("期望 data，实际 {other:?}"),
            }
        }

        // 超过窗口的帧立即移除该通道并收到一次 close，另一条通道不受影响
        let too_much = vec![0u8; CHANNEL_WINDOW as usize + 1];
        mux.handle(
            PortForwardChannel::Data(PortForwardData {
                channel_id: 1,
                data: too_much,
            }),
            || true,
        );
        match read_channel(&mut peer) {
            PortForwardChannel::Close(c) => assert_eq!(c.channel_id, 1),
            other => panic!("期望 close，实际 {other:?}"),
        }
        assert_eq!(mux.active_channels(), 1);
        mux.handle(
            PortForwardChannel::Data(PortForwardData {
                channel_id: 2,
                data: b"still".to_vec(),
            }),
            || true,
        );
        match read_channel(&mut peer) {
            PortForwardChannel::Data(d) => {
                assert_eq!(d.channel_id, 2);
                assert_eq!(d.data, b"still");
            }
            other => panic!("期望 data，实际 {other:?}"),
        }

        // 对端关闭通道 2，不应回发 close
        mux.handle(
            PortForwardChannel::Close(PortForwardClose { channel_id: 2 }),
            || true,
        );
        assert_eq!(mux.active_channels(), 0);
        stop.store(true, Ordering::Relaxed);
        mux.close_all();
        drop(peer);
        let _ = accept_thread.join();
    }
}
