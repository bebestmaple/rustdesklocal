//! 主控端会话：连接被控设备、完成挑战响应认证、后台线程接收屏幕帧与控制消息，
//! 并提供键鼠输入、剪贴板、画质调整、隐私屏开关与文件发送的接口。

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use restdesk_protocol::auth::compute_hmac_hex;
use restdesk_protocol::frame::{FrameKind, PROTOCOL_VERSION};
use restdesk_protocol::message::{
    AuthFail, AuthRequest, AuthResult, ByeMsg, Challenge, ClipboardMsg, FileAccept, FileDone,
    FileOffer, FileResult, InputEvent, MAX_FILE_CHUNK_DATA, OwnedVideoFrame, PingMsg, PongMsg,
    PrivacyMsg, QualityMsg, SessionInfo, decode_json, decode_video_payload, encode_file_chunk,
    encode_json,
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
/// 发送文件时每个数据块的大小（不超过协议单块上限）。
pub const FILE_CHUNK_SIZE: usize = 64 * 1024;
/// 文件发送过程中每累计发送这么多字节上报一次进度。
const FILE_PROGRESS_STEP: u64 = 256 * 1024;
/// 等待被控端响应 FileOffer 的超时。
const FILE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
/// 等待被控端返回 FileResult 的超时。
const FILE_RESULT_TIMEOUT: Duration = Duration::from_secs(120);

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

/// 文件发送的进度/结果更新（主控端 -> 被控端）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTransferUpdate {
    /// 文件传输编号
    pub id: u32,
    /// 文件名（不含路径）
    pub name: String,
    /// 已发送字节数
    pub transferred: u64,
    /// 文件总字节数
    pub total: u64,
    /// 是否已结束（成功或失败）
    pub finished: bool,
    /// 结束时是否成功
    pub ok: bool,
    /// 成功时文件在被控端的保存路径
    pub remote_path: Option<String>,
    /// 失败原因
    pub error: Option<String>,
}

impl FileTransferUpdate {
    /// 发送中的进度更新。
    pub fn progress(id: u32, name: impl Into<String>, transferred: u64, total: u64) -> Self {
        Self {
            id,
            name: name.into(),
            transferred,
            total,
            finished: false,
            ok: false,
            remote_path: None,
            error: None,
        }
    }

    /// 发送成功。
    pub fn success(id: u32, name: impl Into<String>, total: u64, remote_path: Option<String>) -> Self {
        Self {
            id,
            name: name.into(),
            transferred: total,
            total,
            finished: true,
            ok: true,
            remote_path,
            error: None,
        }
    }

    /// 发送失败。
    pub fn failed(id: u32, name: impl Into<String>, transferred: u64, total: u64, error: impl Into<String>) -> Self {
        Self {
            id,
            name: name.into(),
            transferred,
            total,
            finished: true,
            ok: false,
            remote_path: None,
            error: Some(error.into()),
        }
    }
}

/// 被控端对文件传输请求的回复（由读线程分发给正在发送文件的线程）。
#[derive(Debug, Clone)]
enum FileReply {
    Accept { accepted: bool, reason: Option<String> },
    Result { ok: bool, path: Option<String>, reason: Option<String> },
}

/// 单个待发送文件的任务描述（由发送线程持有）。
struct FileJob {
    id: u32,
    path: PathBuf,
    name: String,
    size: u64,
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
    /// 隐私屏实际生效状态（被控端回发；系统不支持时即使请求开启也为 `false`）
    Privacy(bool),
    /// 文件发送进度/结果
    FileTransfer(FileTransferUpdate),
    /// 连接已断开（含原因）
    Disconnected(String),
}

/// 一次已认证的主控端会话。
///
/// - 后台读线程负责收帧、收剪贴板、收隐私屏确认、分发文件传输回复、回传心跳延迟，并在断连时发送 [`ClientEvent::Disconnected`]；
/// - 通过 [`ClientSession::events`] 取出事件；
/// - 通过 `send_*` 方法向被控端发送输入、剪贴板、画质参数、隐私屏开关与文件。
pub struct ClientSession {
    writer: Arc<Mutex<Conn>>,
    events: Receiver<ClientEvent>,
    events_tx: Sender<ClientEvent>,
    info: SessionInfo,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    /// 下一个文件传输编号（从 1 开始）
    next_file_id: Arc<AtomicU32>,
    /// 文件传输编号 -> 等待被控端回复的发送者
    file_waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>>,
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
        let events_tx = tx.clone();
        let file_waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>> = Arc::new(Mutex::new(HashMap::new()));
        let thread_writer = Arc::clone(&writer);
        let thread_stop = Arc::clone(&stop);
        let thread_waiters = Arc::clone(&file_waiters);
        let reader = thread::Builder::new()
            .name("restdesk-client-read".to_string())
            .spawn(move || {
                reader_loop(conn, thread_writer, tx, thread_stop, thread_waiters);
            })?;

        Ok(Self {
            writer,
            events: rx,
            events_tx,
            info,
            stop,
            reader: Some(reader),
            next_file_id: Arc::new(AtomicU32::new(1)),
            file_waiters,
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

    /// 请求开启或关闭被控端隐私屏。被控端会通过 [`ClientEvent::Privacy`] 回发实际生效状态。
    pub fn send_privacy(&self, enabled: bool) -> Result<(), String> {
        let payload = encode_json(&PrivacyMsg { enabled }).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::Privacy, &payload).map_err(|e| e.to_string())
    }

    /// 在后台线程中依次发送多个文件到被控端，立即返回各文件对应的传输编号。
    ///
    /// - 发送进度与结果通过 [`ClientEvent::FileTransfer`] 事件上报；
    /// - `to_clipboard = true` 时，全部文件发送成功后会通知被控端把这些文件放入其剪贴板，
    ///   被控端在资源管理器中按 `Ctrl+V` 即可粘贴（即“复制文件 → 远程粘贴”）。
    pub fn send_files(&self, paths: &[PathBuf], to_clipboard: bool) -> Result<Vec<u32>, String> {
        if paths.is_empty() {
            return Err("没有要发送的文件".to_string());
        }
        // 先校验全部文件，任何一项不合法都不启动发送
        let mut jobs: Vec<FileJob> = Vec::with_capacity(paths.len());
        for path in paths {
            let meta = std::fs::metadata(path).map_err(|e| format!("无法读取文件 {}: {e}", path.display()))?;
            if !meta.is_file() {
                return Err(format!("不是普通文件，无法发送: {}", path.display()));
            }
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| format!("文件名无效: {}", path.display()))?
                .to_string();
            let id = self.next_file_id.fetch_add(1, Ordering::Relaxed);
            jobs.push(FileJob {
                id,
                path: path.clone(),
                name,
                size: meta.len(),
            });
        }
        let ids: Vec<u32> = jobs.iter().map(|j| j.id).collect();

        // 预先登记等待回复的通道，避免被控端回复早于发送线程开始等待
        let mut receivers: HashMap<u32, Receiver<FileReply>> = HashMap::new();
        {
            let mut waiters = lock_waiters(&self.file_waiters);
            for job in &jobs {
                let (reply_tx, reply_rx) = mpsc::channel();
                waiters.insert(job.id, reply_tx);
                receivers.insert(job.id, reply_rx);
            }
        }
        let writer = Arc::clone(&self.writer);
        let events_tx = self.events_tx.clone();
        let stop = Arc::clone(&self.stop);
        let waiters = Arc::clone(&self.file_waiters);
        let spawned = thread::Builder::new()
            .name("restdesk-client-file".to_string())
            .spawn(move || file_send_loop(writer, events_tx, waiters, receivers, stop, jobs, to_clipboard));
        if let Err(e) = spawned {
            let mut waiters = lock_waiters(&self.file_waiters);
            for id in &ids {
                waiters.remove(id);
            }
            return Err(format!("创建文件发送线程失败: {e}"));
        }
        Ok(ids)
    }

    /// 主动断开连接（发送 Bye、关闭套接字并等待读线程退出），幂等。
    pub fn close(&mut self) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        // 清空等待表：正在等待被控端回复的文件发送线程会立即收到“通道关闭”并退出
        lock_waiters(&self.file_waiters).clear();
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

fn lock_waiters(
    waiters: &Mutex<HashMap<u32, Sender<FileReply>>>,
) -> MutexGuard<'_, HashMap<u32, Sender<FileReply>>> {
    waiters.lock().unwrap_or_else(|e| e.into_inner())
}

/// 读线程收到 FileAccept / FileResult 后，把回复转交给正在发送该文件的后台线程。
fn dispatch_file_reply(waiters: &Mutex<HashMap<u32, Sender<FileReply>>>, id: u32, reply: FileReply) {
    if let Some(tx) = lock_waiters(waiters).get(&id) {
        let _ = tx.send(reply);
    }
}

/// 等待某个文件的被控端回复（带超时）；超时或通道关闭均返回说明文字。
fn wait_file_reply(rx: &Receiver<FileReply>, timeout: Duration) -> Result<FileReply, String> {
    match rx.recv_timeout(timeout) {
        Ok(reply) => Ok(reply),
        Err(RecvTimeoutError::Timeout) => Err("等待被控端响应超时".to_string()),
        Err(RecvTimeoutError::Disconnected) => Err("会话已断开".to_string()),
    }
}

/// 文件发送线程主循环：依次发送每个文件；全部成功后（且 `to_clipboard = true`）通知被控端写入剪贴板。
fn file_send_loop(
    writer: Arc<Mutex<Conn>>,
    tx: Sender<ClientEvent>,
    waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>>,
    mut receivers: HashMap<u32, Receiver<FileReply>>,
    stop: Arc<AtomicBool>,
    jobs: Vec<FileJob>,
    to_clipboard: bool,
) {
    let mut all_ok = true;
    for job in jobs {
        let Some(rx) = receivers.remove(&job.id) else {
            continue;
        };
        match send_one_file(&writer, &job, to_clipboard, &rx, &tx, &stop) {
            Ok(remote_path) => {
                let _ = tx.send(ClientEvent::FileTransfer(FileTransferUpdate::success(
                    job.id,
                    job.name.clone(),
                    job.size,
                    remote_path,
                )));
            }
            Err((transferred, err)) => {
                all_ok = false;
                let _ = tx.send(ClientEvent::FileTransfer(FileTransferUpdate::failed(
                    job.id,
                    job.name.clone(),
                    transferred,
                    job.size,
                    err,
                )));
            }
        }
        lock_waiters(&waiters).remove(&job.id);
    }
    if to_clipboard && all_ok && !stop.load(Ordering::Relaxed) {
        // 通知被控端把本轮接收的文件写入其剪贴板（空负载）；被控端本地 Ctrl+V 即可粘贴
        match write_locked(&writer, FrameKind::ClipboardFiles, &[]) {
            Ok(()) => log::info!("已通知被控端将接收的文件放入剪贴板"),
            Err(e) => log::warn!("通知被控端写入文件剪贴板失败: {e}"),
        }
    }
    log::debug!("文件发送线程已退出");
}

/// 发送单个文件：FileOffer -> 等待 FileAccept -> 分块 FileChunk -> FileDone -> 等待 FileResult。
///
/// 成功返回被控端保存路径（可能为空），失败返回 `(已发送字节数, 错误说明)`。
fn send_one_file(
    writer: &Mutex<Conn>,
    job: &FileJob,
    to_clipboard: bool,
    rx: &Receiver<FileReply>,
    tx: &Sender<ClientEvent>,
    stop: &AtomicBool,
) -> Result<Option<String>, (u64, String)> {
    // 1. 发送文件元数据
    let offer = FileOffer {
        id: job.id,
        name: job.name.clone(),
        size: job.size,
        to_clipboard,
    };
    let payload = encode_json(&offer).map_err(|e| (0, format!("编码文件信息失败: {e}")))?;
    write_locked(writer, FrameKind::FileOffer, &payload).map_err(|e| (0, format!("发送文件信息失败: {e}")))?;
    let _ = tx.send(ClientEvent::FileTransfer(FileTransferUpdate::progress(
        job.id,
        job.name.clone(),
        0,
        job.size,
    )));

    // 2. 等待被控端接受
    match wait_file_reply(rx, FILE_ACCEPT_TIMEOUT) {
        Ok(FileReply::Accept { accepted: true, .. }) => {}
        Ok(FileReply::Accept { accepted: false, reason }) => {
            return Err((0, reason.unwrap_or_else(|| "被控端拒绝接收文件".to_string())));
        }
        Ok(FileReply::Result { .. }) => return Err((0, "被控端返回了意外的响应".to_string())),
        Err(e) => return Err((0, e)),
    }

    // 3. 分块发送文件数据
    let mut file = File::open(&job.path).map_err(|e| (0, format!("打开文件失败: {e}")))?;
    let mut buf = vec![0u8; FILE_CHUNK_SIZE.min(MAX_FILE_CHUNK_DATA)];
    let mut transferred = 0u64;
    let mut last_report = 0u64;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err((transferred, "会话已断开".to_string()));
        }
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err((transferred, format!("读取文件失败: {e}"))),
        };
        let chunk = encode_file_chunk(job.id, &buf[..n]);
        if let Err(e) = write_locked(writer, FrameKind::FileChunk, &chunk) {
            return Err((transferred, format!("发送文件数据失败: {e}")));
        }
        transferred += n as u64;
        if transferred - last_report >= FILE_PROGRESS_STEP {
            last_report = transferred;
            let _ = tx.send(ClientEvent::FileTransfer(FileTransferUpdate::progress(
                job.id,
                job.name.clone(),
                transferred,
                job.size,
            )));
        }
    }

    // 4. 通知被控端数据发送完毕并等待保存结果
    let done = encode_json(&FileDone { id: job.id }).map_err(|e| (transferred, format!("编码完成消息失败: {e}")))?;
    write_locked(writer, FrameKind::FileDone, &done).map_err(|e| (transferred, format!("发送完成消息失败: {e}")))?;
    match wait_file_reply(rx, FILE_RESULT_TIMEOUT) {
        Ok(FileReply::Result { ok: true, path, .. }) => Ok(path),
        Ok(FileReply::Result { ok: false, reason, .. }) => Err((
            transferred,
            reason.unwrap_or_else(|| "被控端保存文件失败".to_string()),
        )),
        Ok(FileReply::Accept { .. }) => Err((transferred, "被控端返回了意外的响应".to_string())),
        Err(e) => Err((transferred, e)),
    }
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
    waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>>,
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
                    FrameKind::Privacy => {
                        if let Ok(msg) = decode_json::<PrivacyMsg>(&payload) {
                            let _ = tx.send(ClientEvent::Privacy(msg.enabled));
                        }
                    }
                    FrameKind::FileAccept => {
                        if let Ok(msg) = decode_json::<FileAccept>(&payload) {
                            dispatch_file_reply(
                                &waiters,
                                msg.id,
                                FileReply::Accept {
                                    accepted: msg.accepted,
                                    reason: msg.reason,
                                },
                            );
                        }
                    }
                    FrameKind::FileResult => {
                        if let Ok(msg) = decode_json::<FileResult>(&payload) {
                            dispatch_file_reply(
                                &waiters,
                                msg.id,
                                FileReply::Result {
                                    ok: msg.ok,
                                    path: msg.path,
                                    reason: msg.reason,
                                },
                            );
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

    #[test]
    fn 文件传输更新构造与完成状态() {
        let p = FileTransferUpdate::progress(3, "a.bin", 10, 100);
        assert_eq!((p.id, p.transferred, p.total, p.finished, p.ok), (3, 10, 100, false, false));
        assert!(p.error.is_none());
        assert!(p.remote_path.is_none());

        let s = FileTransferUpdate::success(3, "a.bin", 100, Some(r"D:\recv\a.bin".into()));
        assert!(s.finished && s.ok);
        assert_eq!(s.transferred, 100);
        assert_eq!(s.remote_path.as_deref(), Some(r"D:\recv\a.bin"));
        assert!(s.error.is_none());

        let f = FileTransferUpdate::failed(3, "a.bin", 40, 100, "连接已断开");
        assert!(f.finished && !f.ok);
        assert_eq!(f.transferred, 40);
        assert_eq!(f.error.as_deref(), Some("连接已断开"));
        assert!(f.remote_path.is_none());

        // 便于日志/界面直接调试输出
        assert!(format!("{p:?}").contains("a.bin"));
    }

    #[test]
    fn 等待文件回复的超时与通道关闭() {
        let (tx, rx) = mpsc::channel::<FileReply>();
        tx.send(FileReply::Accept {
            accepted: true,
            reason: None,
        })
        .unwrap();
        assert!(matches!(wait_file_reply(&rx, Duration::from_millis(200)), Ok(FileReply::Accept { accepted: true, .. })));
        // 通道无消息：超时
        let err = wait_file_reply(&rx, Duration::from_millis(30)).unwrap_err();
        assert!(err.contains("超时"), "err={err}");
        // 发送端全部释放：通道关闭
        drop(tx);
        drop(rx);
        let (tx2, rx2) = mpsc::channel::<FileReply>();
        drop(tx2);
        let err = wait_file_reply(&rx2, Duration::from_millis(200)).unwrap_err();
        assert!(err.contains("断开"), "err={err}");
    }

    #[test]
    fn 等待表分发回复给对应发送线程() {
        let waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>> = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();
        lock_waiters(&waiters).insert(9, tx);
        // 未登记的编号不会 panic
        dispatch_file_reply(&waiters, 100, FileReply::Accept { accepted: false, reason: None });
        dispatch_file_reply(
            &waiters,
            9,
            FileReply::Result {
                ok: true,
                path: Some("p".into()),
                reason: None,
            },
        );
        match rx.try_recv().unwrap() {
            FileReply::Result { ok, path, .. } => {
                assert!(ok);
                assert_eq!(path.as_deref(), Some("p"));
            }
            other => panic!("收到意外回复: {other:?}"),
        }
        // 取出后再次分发不会 panic 且无接收者
        lock_waiters(&waiters).remove(&9);
        dispatch_file_reply(&waiters, 9, FileReply::Accept { accepted: true, reason: None });
        assert!(rx.try_recv().is_err());
    }
}