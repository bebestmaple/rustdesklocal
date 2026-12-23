//! 主控端会话：连接被控设备、完成挑战响应认证、后台线程接收屏幕帧与控制消息，
//! 并提供键鼠输入、剪贴板、画质调整的发送接口。

use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use restdesk_protocol::auth::compute_hmac_hex;
use restdesk_protocol::frame::{FrameKind, PROTOCOL_VERSION};
use restdesk_protocol::message::{
    AuthFail, AuthRequest, AuthResult, ByeMsg, Challenge, ClipboardMsg, InputEvent, OwnedVideoFrame,
    PingMsg, PongMsg, QualityMsg, SessionInfo, decode_json, decode_video_payload, encode_json,
};
use restdesk_transport::Conn;

/// 心跳探测间隔（读取超时即触发一次 Ping）。
pub const PING_INTERVAL: Duration = Duration::from_secs(2);
/// 超过该时长未收到被控端任何数据（帧/心跳应答/剪贴板）则判定连接断开。
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(12);
/// 握手阶段读超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
/// 会话期间写超时。
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// 默认 TCP 连接超时。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 连接失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// 网络/IO 错误（连接被拒绝、不可达等）
    Io(String),
    /// 连接超时
    Timeout,
    /// 被控端拒绝认证（密码错误、忙碌、暂停等）
    Auth(AuthFail),
    /// 协议错误（对端不是 RestDesk 或版本不兼容）
    Protocol(String),
}

impl ConnectError {
    /// 面向用户的中文说明。
    pub fn zh_message(&self) -> String {
        match self {
            Self::Io(msg) => format!("无法连接到被控端：{msg}"),
            Self::Timeout => "连接被控端超时".to_string(),
            Self::Auth(reason) => reason.zh_message().to_string(),
            Self::Protocol(msg) => format!("协议错误：{msg}"),
        }
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.zh_message())
    }
}

impl std::error::Error for ConnectError {}

impl From<io::Error> for ConnectError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::TimedOut {
            Self::Timeout
        } else {
            Self::Io(e.to_string())
        }
    }
}

/// 主控端连接参数。
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// 被控端控制地址（IP:端口）
    pub addr: SocketAddr,
    /// 访问密码
    pub password: String,
    /// 主控端名称（展示在被控端界面上）
    pub client_name: String,
    /// TCP 连接超时
    pub connect_timeout: Duration,
}

impl ConnectOptions {
    /// 使用默认超时构造连接参数。
    pub fn new(addr: SocketAddr, password: impl Into<String>, client_name: impl Into<String>) -> Self {
        Self {
            addr,
            password: password.into(),
            client_name: client_name.into(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        }
    }
}

/// 主控端收到的事件。
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// 收到一帧屏幕画面（JPEG 原始数据）
    Frame(OwnedVideoFrame),
    /// 被控端剪贴板文本变化
    Clipboard(String),
    /// 心跳往返延迟（毫秒）
    Latency(u32),
    /// 连接已断开（含原因）
    Disconnected(String),
}

/// 一次已认证的主控端会话。
///
/// - 后台读线程负责收帧、收剪贴板、回传心跳延迟，并在断连时发送 [`ClientEvent::Disconnected`]；
/// - 通过 [`ClientSession::events`] 取出事件；
/// - 通过 `send_*` 方法向被控端发送输入、剪贴板与画质参数。
pub struct ClientSession {
    writer: Arc<Mutex<Conn>>,
    events: Receiver<ClientEvent>,
    info: SessionInfo,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl ClientSession {
    /// 连接到被控端并完成挑战响应认证。
    ///
    /// 该函数阻塞执行握手流程（通常几十毫秒），成功后启动后台读线程。
    pub fn connect(options: ConnectOptions) -> Result<Self, ConnectError> {
        let mut conn = Conn::connect(options.addr, Some(options.connect_timeout))?;
        conn.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        conn.set_write_timeout(Some(WRITE_TIMEOUT))?;

        // ---- 1. 读取首帧：通常为 Challenge；也可能是被控端直接拒绝的 AuthResult ----
        let (kind, payload) = conn.read_frame()?;
        let challenge: Challenge = match kind {
            FrameKind::Challenge => {
                decode_json(&payload).map_err(|e| ConnectError::Protocol(e.to_string()))?
            }
            FrameKind::AuthResult => {
                let result: AuthResult =
                    decode_json(&payload).map_err(|e| ConnectError::Protocol(e.to_string()))?;
                return Err(ConnectError::Auth(result.reason.unwrap_or(AuthFail::BadPassword)));
            }
            other => {
                return Err(ConnectError::Protocol(format!(
                    "握手首帧类型异常: {other:?}，对端可能不是 RestDesk"
                )));
            }
        };
        if challenge.protocol != PROTOCOL_VERSION {
            return Err(ConnectError::Auth(AuthFail::ProtocolMismatch));
        }

        // ---- 2. 计算挑战响应并发送认证请求 ----
        let hmac = compute_hmac_hex(&options.password, &challenge.nonce);
        let request = AuthRequest {
            client_name: options.client_name,
            hmac,
            want_control: true,
        };
        let request_payload = encode_json(&request).map_err(|e| ConnectError::Protocol(e.to_string()))?;
        conn.write_frame(FrameKind::Auth, &request_payload)?;

        // ---- 3. 读取认证结果 ----
        let (kind, payload) = conn.read_frame()?;
        if kind != FrameKind::AuthResult {
            return Err(ConnectError::Protocol(format!(
                "认证阶段收到意外帧类型: {kind:?}"
            )));
        }
        let result: AuthResult =
            decode_json(&payload).map_err(|e| ConnectError::Protocol(e.to_string()))?;
        if !result.ok {
            return Err(ConnectError::Auth(result.reason.unwrap_or(AuthFail::BadPassword)));
        }
        let info = result
            .info
            .ok_or_else(|| ConnectError::Protocol("认证成功但缺少会话信息".to_string()))?;

        // ---- 4. 启动后台读线程 ----
        let writer_conn = conn.try_clone()?;
        let writer = Arc::new(Mutex::new(writer_conn));
        // 读线程用 2 秒读超时驱动心跳：每次超时发送一次 Ping
        conn.set_read_timeout(Some(PING_INTERVAL))?;

        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let thread_writer = Arc::clone(&writer);
        let thread_stop = Arc::clone(&stop);
        let reader = thread::Builder::new()
            .name("restdesk-client-read".to_string())
            .spawn(move || {
                reader_loop(conn, thread_writer, tx, thread_stop);
            })?;

        Ok(Self {
            writer,
            events: rx,
            info,
            stop,
            reader: Some(reader),
        })
    }

    /// 认证通过后由被控端下发的会话信息。
    pub fn info(&self) -> &SessionInfo {
        &self.info
    }

    /// 事件接收端（非阻塞 `try_recv` 读取）。
    pub fn events(&self) -> &Receiver<ClientEvent> {
        &self.events
    }

    /// 会话是否仍然连接。
    pub fn is_connected(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }

    /// 发送一条键鼠输入事件。
    pub fn send_input(&self, event: &InputEvent) -> Result<(), String> {
        let payload = encode_json(event).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::Input, &payload).map_err(|e| e.to_string())
    }

    /// 发送剪贴板文本到被控端（写入被控端系统剪贴板）。
    pub fn send_clipboard(&self, text: &str) -> Result<(), String> {
        let msg = ClipboardMsg { text: text.to_string() };
        let payload = encode_json(&msg).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::Clipboard, &payload).map_err(|e| e.to_string())
    }

    /// 请求被控端调整推流参数（帧率 1..=60，JPEG 质量 10..=95）。
    pub fn send_quality(&self, fps: u8, quality: u8) -> Result<(), String> {
        let msg = QualityMsg { fps, quality };
        let payload = encode_json(&msg).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::Quality, &payload).map_err(|e| e.to_string())
    }

    /// 主动断开连接（发送 Bye、关闭套接字并等待读线程退出），幂等。
    pub fn close(&mut self) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        if let Ok(payload) = encode_json(&ByeMsg {
            reason: "主控端主动断开".to_string(),
        }) {
            let mut w = lock_conn(&self.writer);
            let _ = w.write_frame(FrameKind::Bye, &payload);
            w.shutdown();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for ClientSession {
    fn drop(&mut self) {
        self.close();
    }
}

fn lock_conn(writer: &Mutex<Conn>) -> MutexGuard<'_, Conn> {
    writer.lock().unwrap_or_else(|e| e.into_inner())
}

fn write_locked(writer: &Mutex<Conn>, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    let mut w = lock_conn(writer);
    w.write_frame(kind, payload)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 后台读线程：收帧、收剪贴板、收心跳应答，并每隔 [`PING_INTERVAL`] 发送一次 Ping。
///
/// 注意：被控端画面持续变化时视频帧会源源不断到达，读操作不会超时，
/// 因此心跳必须按时间节拍在循环末尾统一发送，而不能只依赖读超时触发。
fn reader_loop(
    mut conn: Conn,
    writer: Arc<Mutex<Conn>>,
    tx: Sender<ClientEvent>,
    stop: Arc<AtomicBool>,
) {
    let mut last_data = Instant::now();
    let mut last_ping = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        match conn.read_frame() {
            Ok((kind, payload)) => {
                last_data = Instant::now();
                match kind {
                    FrameKind::VideoFrame => match decode_video_payload(&payload) {
                        Ok(frame) => {
                            if tx.send(ClientEvent::Frame(frame.to_owned_frame())).is_err() {
                                // 接收端已丢弃，无人消费事件，主动退出
                                break;
                            }
                        }
                        Err(e) => log::debug!("收到非法的视频帧负载: {e}"),
                    },
                    FrameKind::Clipboard => {
                        if let Ok(msg) = decode_json::<ClipboardMsg>(&payload) {
                            let _ = tx.send(ClientEvent::Clipboard(msg.text));
                        }
                    }
                    FrameKind::Pong => {
                        if let Ok(pong) = decode_json::<PongMsg>(&payload) {
                            let rtt = now_ms().saturating_sub(pong.ts_ms) as u32;
                            let _ = tx.send(ClientEvent::Latency(rtt));
                        }
                    }
                    FrameKind::Bye => {
                        let reason = decode_json::<ByeMsg>(&payload)
                            .map(|b| b.reason)
                            .unwrap_or_default();
                        let reason = if reason.is_empty() {
                            "被控端已断开连接".to_string()
                        } else {
                            reason
                        };
                        let _ = tx.send(ClientEvent::Disconnected(reason));
                        stop.store(true, Ordering::Relaxed);
                        break;
                    }
                    other => log::debug!("忽略未预期的帧类型: {other:?}"),
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                // 读超时：期间没有任何数据到达，检查是否已超过心跳容忍时间
                if last_data.elapsed() >= HEARTBEAT_TIMEOUT {
                    if !stop.load(Ordering::Relaxed) {
                        let _ = tx.send(ClientEvent::Disconnected(
                            "与被控端的心跳超时，连接已断开".to_string(),
                        ));
                    }
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
            Err(e) => {
                // 对端关闭或网络异常
                if !stop.load(Ordering::Relaxed) {
                    let msg = if e.kind() == io::ErrorKind::UnexpectedEof {
                        "被控端已关闭连接".to_string()
                    } else {
                        format!("连接已断开: {e}")
                    };
                    let _ = tx.send(ClientEvent::Disconnected(msg));
                }
                stop.store(true, Ordering::Relaxed);
                break;
            }
        }

        // 按时间节拍发送心跳探测（读超时分支与数据到达分支都覆盖）
        if !stop.load(Ordering::Relaxed) && last_ping.elapsed() >= PING_INTERVAL {
            last_ping = Instant::now();
            let ping = PingMsg { ts_ms: now_ms() };
            if let Ok(payload) = encode_json(&ping) {
                if let Err(e) = write_locked(&writer, FrameKind::Ping, &payload) {
                    if !stop.load(Ordering::Relaxed) {
                        let _ = tx.send(ClientEvent::Disconnected(format!(
                            "向被控端发送心跳失败: {e}"
                        )));
                    }
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
    }
    log::debug!("主控端读线程已退出");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 连接错误的中文说明与显示() {
        let cases = [
            ConnectError::Io("拒绝连接".into()),
            ConnectError::Timeout,
            ConnectError::Auth(AuthFail::BadPassword),
            ConnectError::Protocol("x".into()),
        ];
        for c in &cases {
            let msg = c.zh_message();
            assert!(!msg.is_empty());
            assert_eq!(format!("{c}"), msg);
            let _: &dyn std::error::Error = c;
        }
        assert!(ConnectError::Auth(AuthFail::Busy).zh_message().contains("其他主控端"));
        assert!(ConnectError::Timeout.zh_message().contains("超时"));
    }

    #[test]
    fn io_错误转换规则() {
        let timeout: ConnectError = io::Error::new(io::ErrorKind::TimedOut, "t").into();
        assert_eq!(timeout, ConnectError::Timeout);
        let refused: ConnectError = io::Error::new(io::ErrorKind::ConnectionRefused, "r").into();
        assert!(matches!(refused, ConnectError::Io(_)));
        assert!(refused.zh_message().starts_with("无法连接到被控端"));
    }

    #[test]
    fn 连接参数默认超时() {
        let opts = ConnectOptions::new("127.0.0.1:21118".parse().unwrap(), "123456", "测试主控端");
        assert_eq!(opts.connect_timeout, DEFAULT_CONNECT_TIMEOUT);
        assert_eq!(opts.password, "123456");
        assert_eq!(opts.client_name, "测试主控端");
    }

    #[test]
    fn 连接不存在的端口返回错误() {
        // 先绑定再释放，得到一个大概率无人监听的端口
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let mut opts = ConnectOptions::new(addr, "123456", "test");
        opts.connect_timeout = Duration::from_millis(500);
        let err = match ClientSession::connect(opts) {
            Ok(_) => panic!("不应连接到未监听的端口"),
            Err(e) => e,
        };
        assert!(matches!(err, ConnectError::Io(_) | ConnectError::Timeout), "{err:?}");
    }
}