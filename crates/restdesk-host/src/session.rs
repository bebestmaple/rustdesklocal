//! 单个被控会话：握手认证（含加密协商）-> 创建采集/输入/剪贴板/隐私屏 -> 推流线程 +
//! 剪贴板线程 + 隐私屏监视线程 + 读循环。
//!
//! 线程模型（每个已认证会话）：
//! - 当前线程：读循环，处理 Input / Ping / MultiClipboards / ClipboardChunk / Quality /
//!   Privacy / Display / FileOffer / FileChunk / FileDone / FileCancel / FilePull /
//!   ClipboardFiles / Bye
//! - `restdesk-host-stream`：屏幕采集（支持多显示器切换与缩放）-> JPEG 编码 -> 写入 VideoFrame
//! - `restdesk-host-clip`：轮询本机剪贴板（文件 > 图片 > 文本）并推送给主控端
//! - `restdesk-host-privacy`：监视本机 Ctrl+P 解除隐私屏并回发状态
//! - 下载线程：按 `FilePull` 请求把被控端文件分块发给主控端
//!
//! 所有写操作通过 `Arc<Mutex<Conn>>` 串行化（推流帧最大，控制消息很小，锁竞争可忽略）。

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use restdesk_platform::{
    AudioPlayer, ClipboardAccess, InputSink, PlatformError, PrivacyOptions, PrivacyShield,
    ScreenFrame, ScreenSource, TerminalManager, VideoCodec, VideoEncoder, acquire_terminal_service,
    codec_bitrate_kbps, create_video_encoder, finish_terminal_service, release_terminal_service,
    rgba_to_png, supported_video_encode_codecs,
};
use restdesk_protocol::auth::{NONCE_BYTES, random_hex, sha256_hex, to_hex};
use restdesk_protocol::clipboard::ClipboardChunkReassembler;
use restdesk_protocol::crypto::{
    EphemeralKeypair, HandshakeTranscript, decode_hex32, derive_session_keys, handshake_transcript,
    negotiate_encryption,
};
use restdesk_protocol::frame::{FrameKind, PROTOCOL_VERSION};
use restdesk_protocol::message::{
    ALL_DISPLAYS_INDEX, AudioFormatMsg, AuthFail, AuthRequest, AuthResult, BackNotificationMsg,
    BlockInputState, ByeMsg, CLIPBOARD_FORMAT_EXCEL_XML, Challenge, ChatMsg, ClipboardEntry,
    ClipboardFormat, ConnType, CursorDataMsg, CursorPositionMsg, DirRequest, DisplayInfo,
    DisplayListMsg, DisplayMsg, DownloadStart, FileAccept, FileCancel, FileDone, FileOffer,
    FilePullRequest, FileResult, FollowCurrentDisplayMsg, InputEvent, MouseButton,
    MultiClipboardsMsg, PermissionInfoMsg, PermissionKind, Permissions, PingMsg, PongMsg,
    PortForwardChannel, PrivacyMsg, QualityMsg, RemoteClipboardFiles, RemoteFileEntry,
    SelectedSidMsg, SessionInfo, SessionOptionMsg, SwitchSidesMsg, SystemActionKind,
    SystemActionMsg, TerminalActionMsg, TerminalError, TerminalResponseMsg, TestDelayMsg,
    VideoCodecKind, VideoCodecUpdateMsg, VirtualDisplayMsg, VoiceCallRequestMsg,
    VoiceCallResponseMsg, WindowsSessions, WireMessage, decode_file_chunk, decode_msg,
    encode_file_chunk, encode_msg, encode_video_payload,
};
use restdesk_protocol::netaddr::is_lan_ip;
use restdesk_recording::{RecorderSwitch, RecordingDirection};
use restdesk_transport::{Conn, write_clipboard_payload};

use crate::audio::{apply_audio_control, audio_loop};
use crate::encode::{downscale_rgb, encode_jpeg};
use crate::file_rx::FileReceiver;
use crate::service::{ActiveClient, HostBackend, HostState};
use crate::switch::SwitchOutboundRequest;
use crate::video_qos::VideoQoS;

/// 等待被控端操作者点击同意的超时时间。
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);

/// 握手阶段读超时（防止连上不发数据的空连接长期占用线程）。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
/// 会话中无任何数据的最长容忍时间（主控端每 2 秒发送一次 Ping）。
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// 写超时：主控端长时间不读取导致发送阻塞时用于唤醒退出。
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
/// 剪贴板轮询间隔。
const CLIPBOARD_POLL: Duration = Duration::from_millis(300);
/// 隐私屏状态监视线程的轮询间隔。
const PRIVACY_POLL: Duration = Duration::from_millis(200);
/// 会话权限变更监视线程的轮询间隔（参照 RustDesk 的 PermissionInfo 实时下发）。
const PERMISSION_POLL: Duration = Duration::from_millis(100);
/// 粘键超时检查间隔（参照 RustDesk `fix_key_down_timeout_loop` 每 10 秒检查一次）。
const STUCK_KEY_CHECK_INTERVAL: Duration = Duration::from_secs(10);
/// 按键最长保持按下时间（参照 RustDesk `fix_key_down_timeout` 的 360 秒）。
const STUCK_KEY_TIMEOUT: Duration = Duration::from_secs(360);
/// 画面无变化时的最小休眠切片。
const IDLE_SLICE: Duration = Duration::from_millis(20);
/// 下载时单块最大字节数（与协议文件块上限一致）。
const DOWNLOAD_CHUNK: usize = restdesk_protocol::FILE_CHUNK_SIZE;
/// 被控端剪贴板最多广播的文件条目数（防止超大目录拖垮界面）。
const MAX_REMOTE_FILES: usize = 2000;
/// 保留的远端剪贴板文件批次数。
const MAX_REMOTE_BATCHES: usize = 8;
/// 独立文件传输会话的占位采集源：不访问桌面也不分配屏幕资源，仅满足会话结构初始化。
struct FileTransferStubScreen;

impl ScreenSource for FileTransferStubScreen {
    fn dimensions(&self) -> (u32, u32) {
        (1, 1)
    }

    fn capture(&mut self, _out: &mut ScreenFrame) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("文件传输会话不采集屏幕"))
    }
}

/// 视频 QoS 的观看者编号（本服务单会话单观看者）。
const QOS_VIEWER_ID: i32 = 1;
/// 视频 QoS 的显示源名称。
const QOS_DISPLAY: &str = "main";
/// 视频 QoS 的探针与统计节拍（与 RustDesk 的 `TEST_DELAY_TIMEOUT` 一致）。
const QOS_TICK: Duration = Duration::from_secs(1);

/// 视频 QoS 运行时状态：读线程收到 TestDelay 回显后更新延迟，推流线程发送探针并取用帧率/质量。
struct QosRuntime {
    qos: VideoQoS,
    last_test_delay: Option<Instant>,
    network_delay: u32,
}

impl QosRuntime {
    /// 构造会话级 QoS：默认档位取配置的帧率上限与基准 JPEG 质量。
    fn new(adaptive_bitrate: bool, fps: u8, quality: u8) -> Self {
        let mut qos = VideoQoS::default();
        qos.set_abr(adaptive_bitrate);
        qos.on_connection_open(QOS_VIEWER_ID);
        qos.user_custom_fps(QOS_VIEWER_ID, u32::from(fps.max(1)));
        qos.user_custom_quality(QOS_VIEWER_ID, quality);
        qos.new_display(QOS_DISPLAY.to_string());
        qos.set_support_changing_quality(QOS_DISPLAY, true);
        // 触发一次帧率收敛：新会话首秒保持 INIT_FPS。
        qos.update_display_data(QOS_DISPLAY, 0);
        Self {
            qos,
            last_test_delay: None,
            network_delay: 0,
        }
    }
}

/// 会话内可动态调整的推流参数（由主控端 Quality 消息更新）。
#[derive(Debug)]
struct StreamControl {
    fps: AtomicU8,
    quality: AtomicU8,
    scale: AtomicU8,
    /// 主控端视频解码失败后置位，推流线程立即永久回退 JPEG（收到新的编码偏好请求时清除）
    force_jpeg: AtomicBool,
    /// 主控端当前请求的视频编码候选顺序（按优先级排列，空列表表示 JPEG）
    requested_codecs: Mutex<Vec<VideoCodecKind>>,
    /// 主控端是否请求 4:4:4 真彩色（仅 VP9/AV1 生效）
    prefer_i444: AtomicBool,
    /// 候选列表更新代数，推流线程据此清除编码失败回退记录并重试新请求
    codec_generation: AtomicU64,
}

impl StreamControl {
    fn new(fps: u8, quality: u8, requested_codecs: Vec<VideoCodecKind>, prefer_i444: bool) -> Self {
        Self {
            fps: AtomicU8::new(fps.clamp(1, 60)),
            quality: AtomicU8::new(quality.clamp(10, 95)),
            scale: AtomicU8::new(100),
            force_jpeg: AtomicBool::new(false),
            requested_codecs: Mutex::new(requested_codecs),
            prefer_i444: AtomicBool::new(prefer_i444),
            codec_generation: AtomicU64::new(0),
        }
    }

    /// 应用规范化的画质参数。
    fn apply(&self, q: &QualityMsg) {
        let q = q.sanitized();
        self.fps.store(q.fps, Ordering::Relaxed);
        self.quality.store(q.quality, Ordering::Relaxed);
        self.scale.store(q.scale, Ordering::Relaxed);
    }

    /// 应用主控端会话内发来的视频编码候选顺序（参照 RustDesk 的 `codec-preference` 实时切换）。
    fn apply_video_codecs(&self, codecs: Vec<VideoCodecKind>, prefer_i444: bool) {
        *lock_mutex(&self.requested_codecs) = codecs;
        self.prefer_i444.store(prefer_i444, Ordering::Relaxed);
        self.codec_generation.fetch_add(1, Ordering::Relaxed);
        // 用户主动重新选择编码后，允许重试此前失败回退过的新编码
        self.force_jpeg.store(false, Ordering::Relaxed);
    }

    /// 当前请求是否启用 4:4:4 真彩色。
    fn prefer_i444(&self) -> bool {
        self.prefer_i444.load(Ordering::Relaxed)
    }

    /// 按当前候选顺序与主控端回退请求计算应使用的编码。
    fn desired_codec(&self) -> VideoCodec {
        if self.force_jpeg.load(Ordering::Relaxed) {
            return VideoCodec::Jpeg;
        }
        let codecs = lock_mutex(&self.requested_codecs);
        negotiate_video_codec(&codecs)
    }
}

/// 当前显示器采集源插槽（支持会话中切换显示器，代数用于通知推流线程重置去重状态）。
struct ScreenSlot {
    screen: Box<dyn ScreenSource>,
    generation: u64,
    /// 当前采集源对应的显示器编号（全部显示器合并视图为 [`ALL_DISPLAYS_INDEX`]）
    display_index: u32,
    /// 当前采集源左上角在虚拟桌面中的坐标（用于把主控端本机光标换算到画面坐标）
    origin_x: i32,
    origin_y: i32,
    /// 当前采集源是否以隐私屏放大镜兼容模式创建
    magnifier: bool,
}

/// 远端剪贴板批次中的单个条目（保留相对路径与目录标记，用于主控端还原目录结构）。
#[derive(Debug, Clone)]
struct RemoteBatchEntry {
    path: PathBuf,
    relative_name: String,
    is_dir: bool,
}

/// 远端剪贴板文件批次表（按批次号保存可供下载的本地绝对路径）。
#[derive(Default)]
struct RemoteBatches {
    next_batch: u32,
    batches: HashMap<u32, Vec<RemoteBatchEntry>>,
}

impl RemoteBatches {
    /// 登记一批远端剪贴板文件，返回新批次号。
    fn register(&mut self, entries: Vec<RemoteBatchEntry>) -> u32 {
        self.next_batch = self.next_batch.wrapping_add(1);
        if self.next_batch == 0 {
            self.next_batch = 1;
        }
        let batch = self.next_batch;
        self.batches.insert(batch, entries);
        while self.batches.len() > MAX_REMOTE_BATCHES {
            if let Some(oldest) = self.batches.keys().min().copied() {
                self.batches.remove(&oldest);
            }
        }
        batch
    }

    /// 清空所有批次（剪贴板不再是文件列表时调用）。
    fn clear(&mut self) {
        self.batches.clear();
    }
}

/// 传入桌面会话结束时恢复被移除的桌面壁纸（参照 RustDesk `WallPaperRemover::drop`）。
struct WallpaperRestoreGuard {
    backend: Arc<dyn HostBackend>,
}

impl Drop for WallpaperRestoreGuard {
    fn drop(&mut self) {
        if let Err(e) = self.backend.restore_wallpaper() {
            log::warn!("恢复桌面壁纸失败: {e}");
        }
    }
}

/// 处理一条新接入的 TCP 连接（在独立线程中执行）。
pub fn handle_connection(
    mut conn: Conn,
    peer: SocketAddr,
    state: Arc<HostState>,
    backend: Arc<dyn HostBackend>,
) {
    let ip = peer.ip();

    // ---- 1. 仅允许局域网（私有/回环/链路本地）地址 ----
    if !is_lan_ip(ip) {
        log::warn!("拒绝非局域网地址的连接: {peer}");
        reject(&mut conn, AuthFail::NotLan);
        return;
    }

    // ---- 1.5 IP 白名单/黑名单过滤（参照 RustDesk 的 IP whitelist/blacklist） ----
    if !state.is_ip_allowed(ip) {
        log::warn!("拒绝被 IP 规则拦截的连接: {peer}");
        reject(&mut conn, AuthFail::NotAllowed);
        return;
    }

    // ---- 1.6 仅当主窗口打开时允许连接（参照 RustDesk `allow-only-conn-window-open`） ----
    // RustDesk 仅在后台服务模式检查当前用户会话中主界面进程是否存在；本地直连模式不限制。
    if state.only_allow_conn_window_open()
        && backend.is_service_process()
        && !backend.main_window_open()
    {
        log::warn!("仅当 RustDeskLocal 主窗口打开时允许连接，当前主窗口未打开，拒绝 {peer}");
        reject(&mut conn, AuthFail::NotAllowed);
        return;
    }

    // ---- 2. 握手：下发挑战（携带被控端加密设置与审批方式），等待认证请求 ----
    if let Err(e) = conn.set_read_timeout(Some(HANDSHAKE_TIMEOUT)) {
        log::warn!("设置握手读超时失败: {e}");
        conn.shutdown();
        return;
    }
    let host_encryption = state.encryption();
    let approval_mode = state.approval_mode();
    let nonce = random_hex(NONCE_BYTES);
    // 每次连接临时生成 X25519 密钥对（前向保密）；长期身份只在内存/配置中持久化私钥。
    let host_ephemeral = EphemeralKeypair::generate();
    let host_identity = state.host_identity();
    let challenge = Challenge {
        protocol: PROTOCOL_VERSION,
        device_id: state.device_id.clone(),
        hostname: state.hostname.clone(),
        nonce: nonce.clone(),
        encryption: host_encryption,
        approval_mode,
        host_ephemeral_pub: host_ephemeral.public_hex(),
        host_identity_pub: host_identity.public_hex(),
    };
    if write_msg(&mut conn, FrameKind::Challenge, &challenge).is_err() {
        conn.shutdown();
        return;
    }
    let req: AuthRequest = match read_msg(&mut conn, FrameKind::Auth) {
        Ok(v) => v,
        Err(e) => {
            log::debug!("来自 {peer} 的握手失败: {e}");
            conn.shutdown();
            return;
        }
    };
    // 发起方设备码：切换控制端回连时用于与一次性 UUID 绑定校验
    let controller_device_id = req.client_device_id.trim().to_string();
    let switch_uuid = req.switch_uuid.trim().to_string();
    let is_switch = !switch_uuid.is_empty();
    // 主控端临时 X25519 公钥必须合法，否则无法建立前向保密会话。
    let client_ephemeral_pub = match decode_hex32(req.client_ephemeral_pub.trim()) {
        Ok(key) => key,
        Err(e) => {
            log::warn!("来自 {peer} 的握手缺少合法临时公钥: {e}");
            reject(&mut conn, AuthFail::HandshakeFailed);
            return;
        }
    };

    // ---- 3. 切换控制端免密认证（一次性 UUID）或常规限速/暂停/密码/2FA 校验 ----
    // 参照 RustDesk：切换回连仅凭本机发出切换请求时登记的一次性 UUID 授权，
    // 跳过密码、2FA 与点击审批，但仍保留局域网、IP 规则、占用与加密协商检查。
    let switch_verified = if is_switch {
        if controller_device_id.is_empty()
            || !state.consume_switch_expect(&controller_device_id, &switch_uuid)
        {
            log::warn!("来自 {peer} 的切换控制端授权无效、已使用或已过期");
            reject(&mut conn, AuthFail::SwitchRejected);
            return;
        }
        // 参照 RustDesk：切换控制端响应只允许桌面远控会话，非远程桌面连接（摄像头/文件/终端/端口转发）
        // 即使携带一次性 UUID 也拒绝，避免免密授权被挪作其他连接类型
        if req.conn_type != ConnType::Desktop {
            log::warn!(
                "拒绝非桌面会话使用切换控制端授权（连接类型 {:?}）",
                req.conn_type
            );
            reject(&mut conn, AuthFail::SwitchRejected);
            return;
        }
        true
    } else {
        false
    };
    // ---- 3.1 ID 白名单（参照 RustDesk `check_id_whitelist`） ----
    // 白名单为空时不限制；切换控制端免密回连同样必须通过，不能绕过白名单。
    // 在密码/2FA/审批之前检查，且独立记录失败次数，避免通过枚举设备码绕过限制。
    if let Err(fail) = state.verify_id_whitelist(&controller_device_id, ip, Instant::now()) {
        log::warn!("来自 {peer} 的主控端设备码未通过 ID 白名单校验: {fail:?}");
        reject(&mut conn, fail);
        return;
    }
    let auth_guard = state.auth_guard();
    let mut trust_grant: Option<restdesk_protocol::TrustGrant> = None;
    if !switch_verified {
        if auth_guard.is_locked(ip, Instant::now()) {
            log::warn!("{ip} 处于认证锁定期，拒绝连接");
            reject(&mut conn, AuthFail::BadPassword);
            return;
        }
        if state.is_paused() {
            log::info!("本机已暂停接受远程控制，拒绝 {peer}");
            reject(&mut conn, AuthFail::Paused);
            return;
        }
        // 密码验证：点击同意模式无需密码；其余模式按验证方式校验一次性/永久密码。
        // 参照 RustDesk：临时密码在手动刷新或重启前保持有效，不因成功登录而轮换，
        // 从而允许端口转发多映射等场景建立多条独立登录会话。
        if approval_mode.requires_password()
            && state.verify_password_hmac(&req.hmac, &nonce).is_none()
        {
            auth_guard.record_failure(ip, Instant::now());
            log::warn!("来自 {peer} 的访问密码错误");
            reject(&mut conn, AuthFail::BadPassword);
            return;
        }

        // ---- 3.4 双重认证（2FA）：启用后要求 TOTP 动态验证码，受信任设备可跳过 ----
        let totp_secret = state.totp_secret();
        if !totp_secret.is_empty() {
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let trusted =
                state.is_trusted_client(&controller_device_id, req.trust_token.trim(), now_secs);
            if trusted {
                log::info!("来自 {peer} 的主控端为受信任设备，跳过双重认证");
            } else {
                if req.totp_code.trim().is_empty() {
                    log::info!("来自 {peer} 的连接需要双重认证验证码");
                    reject(&mut conn, AuthFail::TotpRequired);
                    return;
                }
                if !restdesk_protocol::totp::verify_totp_code(
                    &totp_secret,
                    &req.totp_code,
                    now_secs,
                ) {
                    auth_guard.record_failure(ip, Instant::now());
                    log::warn!("来自 {peer} 的双重认证验证码错误");
                    reject(&mut conn, AuthFail::BadTotp);
                    return;
                }
                // 通过双重认证且主控端请求记住设备时，签发 30 天有效的受信任设备令牌
                if req.remember_device
                    && !controller_device_id.is_empty()
                    && state.enable_trusted_devices()
                {
                    let token = random_hex(32);
                    let expires_at = now_secs + 30 * 24 * 3600;
                    let record = restdesk_protocol::TrustedClient {
                        device_id: controller_device_id.clone(),
                        name: req.client_name.clone(),
                        token_hash: sha256_hex(&token),
                        expires_at,
                    };
                    state.add_trusted_client(record);
                    trust_grant = Some(restdesk_protocol::TrustGrant { token, expires_at });
                    log::info!(
                        "已记住受信任设备 {}（{}）",
                        req.client_name,
                        controller_device_id
                    );
                }
            }
        }
    }

    // ---- 3.5 传输加密协商（切换回连与普通连接共用） ----
    let encrypted = match negotiate_encryption(host_encryption, req.encryption) {
        Ok(v) => v,
        Err(_) => {
            log::warn!("来自 {peer} 的加密要求冲突，拒绝连接");
            reject(&mut conn, AuthFail::EncryptionMismatch);
            return;
        }
    };
    if encrypted && req.client_nonce.trim().is_empty() {
        log::warn!("来自 {peer} 请求加密但缺少 client_nonce，拒绝连接");
        reject(&mut conn, AuthFail::EncryptionMismatch);
        return;
    }

    // ---- 3.6 占用检查与点击同意审批（切换回连跳过点击审批） ----
    // 参照 RustDesk 端口转发多映射：每条映射建立独立隧道路由会话，
    // 允许在已有活跃会话（桌面或隧道）期间附加端口转发/RDP 登录。
    let tunnel_request = matches!(req.conn_type, ConnType::PortForward | ConnType::Rdp);
    let attaching_tunnel = tunnel_request && state.is_busy();
    if state.is_busy() && !tunnel_request {
        log::info!("已有其他主控端在控制中，拒绝 {peer}");
        reject(&mut conn, AuthFail::Busy);
        return;
    }
    let client_name = sanitize_client_name(&req.client_name, peer);
    if !switch_verified && approval_mode.requires_click() && !attaching_tunnel {
        let wait = match state.begin_approval(client_name.clone(), peer) {
            Ok(w) => w,
            Err(reason) => {
                reject(&mut conn, reason);
                return;
            }
        };
        log::info!("等待本机操作者点击同意主控端 {}（{peer}）", client_name);
        match wait.wait_timeout(APPROVAL_TIMEOUT) {
            Some(true) => log::info!("本机操作者已接受 {peer} 的连接请求"),
            Some(false) => {
                log::info!("本机操作者拒绝了 {peer} 的连接请求");
                reject(&mut conn, AuthFail::ApprovalDenied);
                return;
            }
            None => {
                log::info!("等待本机操作者审批超时: {peer}");
                reject(&mut conn, AuthFail::ApprovalTimeout);
                return;
            }
        }
    }
    auth_guard.record_success(ip);
    state.clear_id_whitelist_failures(ip);

    // ---- 4. 占位控制会话（同时只允许一个普通/控制会话；隧道会话可附加） ----
    let session_guard = if tunnel_request && state.is_busy() {
        state.try_begin_tunnel_session(client_name, peer)
    } else {
        state.try_begin_session(client_name, peer)
    };
    let Some(session_guard) = session_guard else {
        log::info!("已有其他主控端在控制中，拒绝 {peer}");
        reject(&mut conn, AuthFail::Busy);
        return;
    };
    if switch_verified {
        session_guard.client().set_from_switch(true);
    }
    let view_camera = req.conn_type == ConnType::ViewCamera;
    let file_transfer = req.conn_type == ConnType::FileTransfer;
    let terminal = req.conn_type == ConnType::Terminal;
    // 参照 RustDesk：RDP 与端口转发共用隧道通道与登录目标校验，RDP 仅约定转发到被控端 RDP 端口
    let rdp = req.conn_type == ConnType::Rdp;
    let port_forward = req.conn_type == ConnType::PortForward || rdp;
    let terminal_requested_service_id = req.terminal_service_id.clone();
    let terminal_requested_persistent = req.terminal_persistent;
    let client_info = session_guard.client();
    let permissions_handle = client_info.permissions_handle();
    // 参照 RustDesk `on_remote_authorized`：桌面远控会话授权后、且开启
    // `allow-remove-wallpaper` 时移除桌面壁纸，会话结束时恢复。摄像头/文件/终端/端口转发不处理。
    let _wallpaper_guard = if !(view_camera || file_transfer || terminal || port_forward)
        && state.remove_wallpaper_incoming()
        && backend.supports_remove_wallpaper()
    {
        match backend.remove_wallpaper() {
            Ok(()) => {
                log::info!("传入桌面会话已移除桌面壁纸");
                Some(WallpaperRestoreGuard {
                    backend: Arc::clone(&backend),
                })
            }
            Err(e) => {
                log::warn!("移除桌面壁纸失败: {e}");
                None
            }
        }
    } else {
        None
    };
    let mut port_forward_login_target: Option<String> = None;
    if port_forward {
        // 参照 RustDesk Port Forward 独立连接：仅需端口转发权限，登录时绑定唯一远端目标，
        // 其余交互权限固定关闭
        let current_permissions = client_info.permissions();
        if !current_permissions.tunnel {
            log::info!("被控端未允许端口转发，拒绝 {peer}");
            reject(&mut conn, AuthFail::TunnelNotAllowed);
            return;
        }
        match restdesk_protocol::port_forward::normalize_target(
            &req.port_forward_host,
            req.port_forward_port,
        ) {
            Ok((_, _, target)) => port_forward_login_target = Some(target),
            Err(err) => {
                log::info!(
                    "端口转发登录目标无效（{}:{}）：{err}",
                    req.port_forward_host,
                    req.port_forward_port
                );
                reject(&mut conn, AuthFail::InvalidPortForwardTarget);
                return;
            }
        }
        client_info.mark_port_forward();
        if rdp {
            log::info!(
                "已接受 RDP 转发会话，目标 {}",
                port_forward_login_target.as_deref().unwrap_or("")
            );
        }
        let restricted = Permissions {
            keyboard_mouse: false,
            clipboard: false,
            file_transfer: false,
            privacy_mode: false,
            audio: false,
            recording: false,
            camera: false,
            terminal: false,
            tunnel: true,
            block_input: false,
        };
        *permissions_handle
            .write()
            .unwrap_or_else(|e| e.into_inner()) = restricted;
    }
    if terminal {
        // 参照 RustDesk Terminal 独立连接：仅需远程终端权限，其余交互权限固定关闭
        let current_permissions = client_info.permissions();
        if !current_permissions.terminal {
            log::info!("被控端未允许远程终端，拒绝 {peer}");
            reject(&mut conn, AuthFail::TerminalNotAllowed);
            return;
        }
        client_info.mark_terminal();
        let restricted = Permissions {
            keyboard_mouse: false,
            clipboard: false,
            file_transfer: false,
            privacy_mode: false,
            audio: false,
            recording: false,
            camera: false,
            terminal: true,
            tunnel: false,
            block_input: false,
        };
        *permissions_handle
            .write()
            .unwrap_or_else(|e| e.into_inner()) = restricted;
    }
    if file_transfer {
        // 参照 RustDesk File Transfer 独立连接：仅需文件传输权限，其余交互权限固定关闭
        let current_permissions = client_info.permissions();
        if !current_permissions.file_transfer {
            log::info!("被控端未允许文件传输，拒绝 {peer}");
            reject(&mut conn, AuthFail::FileTransferNotAllowed);
            return;
        }
        client_info.mark_file_transfer();
        let restricted = Permissions {
            keyboard_mouse: false,
            clipboard: false,
            file_transfer: true,
            privacy_mode: false,
            audio: false,
            recording: false,
            camera: false,
            terminal: false,
            tunnel: false,
            block_input: false,
        };
        *permissions_handle
            .write()
            .unwrap_or_else(|e| e.into_inner()) = restricted;
    }
    if view_camera {
        // 参照 RustDesk View Camera：仅需摄像头查看权限，其余交互权限固定关闭
        let current_permissions = client_info.permissions();
        if !current_permissions.camera {
            log::info!("被控端未允许查看摄像头，拒绝 {peer}");
            reject(&mut conn, AuthFail::CameraNotAllowed);
            return;
        }
        client_info.mark_view_camera();
        let mut restricted = Permissions {
            keyboard_mouse: false,
            clipboard: false,
            file_transfer: false,
            privacy_mode: false,
            audio: false,
            recording: current_permissions.recording,
            camera: true,
            terminal: false,
            tunnel: false,
            block_input: false,
        };
        restricted.set(PermissionKind::Recording, current_permissions.recording);
        *permissions_handle
            .write()
            .unwrap_or_else(|e| e.into_inner()) = restricted;
    }
    // ---- 5. 枚举显示器或摄像头并创建当前采集源 ----
    let capture_options = state.screen_capture_options();
    let mut displays;
    let cur_display_raw: DisplayInfo;
    let screen: Box<dyn ScreenSource>;
    if file_transfer || terminal || port_forward {
        // 独立文件传输/远程终端/端口转发会话不枚举显示器、不创建采集源
        displays = Vec::new();
        cur_display_raw = DisplayInfo {
            index: 0,
            name: if terminal {
                "远程终端".to_string()
            } else if port_forward {
                "端口转发".to_string()
            } else {
                "文件传输".to_string()
            },
            width: 1,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            primary: true,
        };
        screen = Box::new(FileTransferStubScreen);
    } else if view_camera {
        displays = backend.list_cameras();
        if displays.is_empty() {
            log::info!("被控端没有可用摄像头，拒绝 {peer}");
            reject(&mut conn, AuthFail::CameraUnavailable);
            return;
        }
        displays.sort_by_key(|d| d.index);
        let Some(first) = displays.first().cloned() else {
            log::info!("被控端没有可用摄像头，拒绝 {peer}");
            reject(&mut conn, AuthFail::CameraUnavailable);
            return;
        };
        let camera = match backend.create_camera(first.index) {
            Ok(s) => s,
            Err(e) => {
                log::error!("创建摄像头采集源失败: {e}");
                reject(&mut conn, AuthFail::CameraUnavailable);
                return;
            }
        };
        let (w, h) = camera.dimensions();
        if w == 0 || h == 0 {
            log::error!("摄像头分辨率无效: {w}x{h}");
            reject(&mut conn, AuthFail::CameraUnavailable);
            return;
        }
        cur_display_raw = DisplayInfo {
            width: w,
            height: h,
            ..first
        };
        screen = camera;
    } else {
        displays = backend.list_displays();
        if displays.is_empty() {
            // 后端未实现多显示器枚举时回退为单显示器
            match backend.create_screen_with_options(capture_options) {
                Ok(s) => {
                    let (w, h) = s.dimensions();
                    displays.push(DisplayInfo {
                        index: 0,
                        name: "显示器 1".to_string(),
                        width: w,
                        height: h,
                        origin_x: 0,
                        origin_y: 0,
                        primary: true,
                    });
                }
                Err(e) => {
                    log::error!("创建屏幕采集源失败: {e}");
                    reject(&mut conn, AuthFail::Internal);
                    return;
                }
            }
        }
        displays.sort_by_key(|d| (d.origin_x, d.origin_y, d.index));
        let Some(cur) = displays
            .iter()
            .find(|d| d.primary)
            .or_else(|| displays.first())
            .cloned()
        else {
            log::error!("没有可用的显示器");
            reject(&mut conn, AuthFail::Internal);
            return;
        };
        screen = match backend.create_screen_for_with_options(cur.index, capture_options) {
            Ok(s) => s,
            Err(e) => {
                log::error!("创建显示器采集源失败: {e}");
                reject(&mut conn, AuthFail::Internal);
                return;
            }
        };
        let (w, h) = screen.dimensions();
        if w == 0 || h == 0 || cur.width == 0 || cur.height == 0 {
            log::error!("屏幕尺寸无效: {w}x{h}");
            reject(&mut conn, AuthFail::Internal);
            return;
        }
        cur_display_raw = cur;
    }
    let display_index = cur_display_raw.index;
    let (sw, sh) = screen.dimensions();
    if sw == 0 || sh == 0 {
        log::error!("采集源尺寸无效: {sw}x{sh}");
        reject(&mut conn, AuthFail::Internal);
        return;
    }
    // 以实际采集源尺寸修正显示器/摄像头信息，保证主控端坐标与显示一致
    let cur_display = DisplayInfo {
        width: sw,
        height: sh,
        ..cur_display_raw
    };
    if view_camera && let Some(item) = displays.iter_mut().find(|d| d.index == display_index) {
        item.width = sw;
        item.height = sh;
    }
    let cur_display = DisplayInfo {
        width: sw,
        height: sh,
        ..cur_display
    };
    let ctl = Arc::new(StreamControl::new(
        state.fps(),
        state.quality(),
        req.video_codecs.clone(),
        req.video_i444,
    ));
    let qos = Arc::new(Mutex::new(QosRuntime::new(
        state.adaptive_bitrate(),
        state.fps(),
        state.quality(),
    )));
    // 参照 RustDesk `handle_windows_specific_session`：RDP 会话共享开启且存在多个登录会话时，
    // 在认证结果中下发会话列表并等待主控端选择（仅主屏幕会话，不含文件传输/终端/端口转发/摄像头）。
    let windows_sessions =
        if !view_camera && !file_transfer && !terminal && !port_forward && state.share_rdp() {
            let sessions = backend.list_windows_sessions();
            let current_sid = backend.current_windows_session_id();
            if sessions.len() > 1 && sessions.iter().any(|s| s.sid == current_sid) {
                Some(WindowsSessions {
                    sessions,
                    current_sid,
                })
            } else {
                None
            }
        } else {
            None
        };
    let windows_sessions_wait = windows_sessions.clone();
    let info = SessionInfo {
        windows_sessions,
        device_id: state.device_id.clone(),
        hostname: state.hostname.clone(),
        screen_width: sw,
        screen_height: sh,
        fps: ctl.fps.load(Ordering::Relaxed),
        quality: ctl.quality.load(Ordering::Relaxed),
        display_index,
        displays: displays.clone(),
        conn_type: req.conn_type,
    };
    // 会话期间显示器/摄像头列表可被热插拔线程更新，读循环与热插拔线程共享
    let displays = Arc::new(Mutex::new(displays));

    // 在回复认证成功之前获取剪贴板基准，避免主控端收到成功响应后立即复制的内容被误当成“旧内容”而漏同步
    let clipboard: Arc<Mutex<Box<dyn ClipboardAccess>>> =
        Arc::new(Mutex::new(backend.create_clipboard()));
    let (initial_seq, initial_files) = {
        let mut cb = lock_clip(&clipboard);
        (cb.sequence_number(), cb.get_files())
    };

    // ---- 5.5 计算前向保密密钥、签名握手 transcript，回复认证成功（明文帧）后再启用双向帧级加密 ----
    let shared_secret = match host_ephemeral.shared_secret(&client_ephemeral_pub) {
        Ok(secret) => secret,
        Err(e) => {
            log::warn!("来自 {peer} 的临时公钥无效: {e}");
            reject(&mut conn, AuthFail::HandshakeFailed);
            return;
        }
    };
    let transcript = handshake_transcript(&HandshakeTranscript {
        protocol: PROTOCOL_VERSION,
        device_id: &state.device_id,
        hostname: &state.hostname,
        host_nonce: &nonce,
        client_nonce: req.client_nonce.trim(),
        hmac: &req.hmac,
        client_name: &req.client_name,
        client_device_id: &controller_device_id,
        switch_uuid: &switch_uuid,
        conn_type: req.conn_type.code(),
        terminal_service_id: req.terminal_service_id.trim(),
        terminal_persistent: req.terminal_persistent,
        port_forward_host: req.port_forward_host.trim(),
        port_forward_port: req.port_forward_port,
        challenge_encryption: host_encryption.code(),
        client_encryption: req.encryption.code(),
        approval_mode: approval_mode.code(),
        host_ephemeral_pub: host_ephemeral.public_bytes(),
        client_ephemeral_pub,
        encryption: encrypted,
    });
    let host_signature = to_hex(&host_identity.sign(&transcript));
    // 与主控端协商视频编码（硬件 H.264/H.265 优先，其次软件 AV1/VP9/VP8）；双方无共同格式时回退 JPEG
    let negotiated_codec = negotiate_video_codec(&req.video_codecs);
    let negotiated_kind = video_codec_kind(negotiated_codec);
    // 先更新活跃会话状态再发回复，避免主控端连上后立即读取状态时出现竞态
    client_info.set_encrypted(encrypted);
    // 记录本次登录回复中实际下发给主控端的权限快照；权限监视线程以此为基线，
    // 避免登录完成到监视线程启动之间发生的权限变更被漏发。
    let sent_permissions = client_info.permissions();
    // 参照 RustDesk `get_platform_additions`：仅后台服务模式上报虚拟显示器能力与当前数量
    let virtual_display_supported = !view_camera
        && !file_transfer
        && !terminal
        && !port_forward
        && backend.supports_virtual_display();
    let virtual_display_initial_count = if virtual_display_supported {
        backend.virtual_display_count()
    } else {
        0
    };
    if write_msg(
        &mut conn,
        FrameKind::AuthResult,
        &AuthResult::success_with(info, encrypted, sent_permissions)
            .with_trust_grant(trust_grant)
            .with_host_signature(host_signature)
            .with_video_codec(negotiated_kind)
            .with_virtual_display(virtual_display_supported, virtual_display_initial_count),
    )
    .is_err()
    {
        conn.shutdown();
        return;
    }
    log::info!(
        "主控端 {}（{peer}）认证通过，{} {sw}x{sh}（{} 个），加密={}，权限={:?}，开始会话",
        client_info.name,
        if view_camera {
            "摄像头"
        } else if file_transfer {
            "文件传输"
        } else if terminal {
            "远程终端"
        } else if port_forward {
            "端口转发"
        } else {
            "屏幕"
        },
        lock_mutex(&displays).len(),
        if encrypted { "开启" } else { "关闭" },
        client_info.permissions()
    );

    // ---- 6. 准备写端与共享状态 ----
    let mut writer_conn = match conn.try_clone() {
        Ok(c) => c,
        Err(e) => {
            log::error!("克隆连接句柄失败: {e}");
            return;
        }
    };
    let _ = writer_conn.set_write_timeout(Some(WRITE_TIMEOUT));
    if encrypted {
        let (c2h, h2c) = derive_session_keys(&shared_secret, &transcript);
        conn.set_recv_cipher(&c2h);
        writer_conn.set_send_cipher(&h2c);
    }
    let writer = Arc::new(Mutex::new(writer_conn));
    // 会话期间读超时放宽到空闲超时；主控端每 2 秒一次的 Ping 会持续刷新
    let _ = conn.set_read_timeout(Some(SESSION_IDLE_TIMEOUT));

    // 参照 RustDesk：多 Windows 会话且未确认前先等待主控端下发 SelectedSid，
    // 选择当前会话则继续推流，选择其它会话则请求服务切换 worker 并结束本连接。
    if let Some(ws) = windows_sessions_wait.as_ref() {
        loop {
            match conn.read_frame() {
                Ok((FrameKind::SelectedSid, payload)) => {
                    let Ok(msg) = decode_msg::<SelectedSidMsg>(&payload) else {
                        continue;
                    };
                    if msg.sid == ws.current_sid {
                        log::info!("主控端选择当前 Windows 会话 {}", msg.sid);
                        break;
                    }
                    log::info!(
                        "主控端请求切换到 Windows 会话 {}，通知服务重启 worker",
                        msg.sid
                    );
                    if let Err(e) = backend.switch_windows_session(msg.sid) {
                        log::warn!("切换到 Windows 会话 {} 失败: {e}", msg.sid);
                        continue;
                    }
                    let _ = write_locked(
                        &writer,
                        FrameKind::Bye,
                        &encode_msg(&ByeMsg {
                            reason: "正在切换到所选 Windows 会话，请稍后重新连接".to_string(),
                        })
                        .unwrap_or_default(),
                    );
                    conn.shutdown();
                    return;
                }
                Ok((FrameKind::Ping, payload)) => {
                    if let Ok(ping) = decode_msg::<PingMsg>(&payload) {
                        let pong = PongMsg {
                            ts_ms: ping.ts_ms,
                            host_ts_ms: now_ms(),
                        };
                        if let Ok(bytes) = encode_msg(&pong) {
                            let _ = write_locked(&writer, FrameKind::Pong, &bytes);
                        }
                    }
                }
                Ok((FrameKind::Bye, _)) | Err(_) => {
                    conn.shutdown();
                    return;
                }
                Ok(_) => {
                    // 等待会话选择期间忽略其它帧
                }
            }
        }
    }

    let last_files_sig: Arc<Mutex<Option<u64>>> =
        Arc::new(Mutex::new(if initial_files.is_empty() {
            None
        } else {
            Some(files_signature(&initial_files))
        }));
    let last_multi: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let remote_batches: Arc<Mutex<RemoteBatches>> = Arc::new(Mutex::new(RemoteBatches::default()));
    let stop = Arc::new(AtomicBool::new(false));

    // ---- 7. 启动推流线程、剪贴板线程与隐私屏监视线程 ----
    // 被控端自动录制传入会话（对应 RustDesk 的 allow-auto-record-incoming）：
    // 由被控端本机设置决定，不依赖主控端录制权限，录像写入被控端录像目录。
    let incoming_recorder: Option<Arc<RecorderSwitch>> =
        if !file_transfer && !terminal && !port_forward && state.auto_record_incoming() {
            let switch = Arc::new(RecorderSwitch::new());
            let dir = state.recording_dir();
            match switch.start(
                dir.clone(),
                state.device_id.clone(),
                RecordingDirection::Incoming,
            ) {
                Ok(()) => {
                    log::info!("自动录制传入会话到 {}", dir.display());
                    Some(switch)
                }
                Err(e) => {
                    log::warn!("启动传入会话录制失败（{}）: {e}", dir.display());
                    None
                }
            }
        } else {
            None
        };
    let privacy: Arc<Mutex<Box<dyn PrivacyShield>>> =
        Arc::new(Mutex::new(backend.create_privacy()));
    let screen_slot = Arc::new(Mutex::new(ScreenSlot {
        screen,
        generation: 0,
        display_index,
        origin_x: cur_display.origin_x,
        origin_y: cur_display.origin_y,
        magnifier: false,
    }));
    // 主控端开启「显示我的光标」后在被控端本机屏幕显示白板覆盖层（照搬 RustDesk show_my_cursor）
    let cursor_text = client_info.name.clone();
    let cursor_color_source = if controller_device_id.trim().is_empty() {
        cursor_text.clone()
    } else {
        format!("{}{}", controller_device_id.trim(), std::env::consts::OS)
    };
    let cursor_argb = str2color(&cursor_color_source, 0xff);
    let mut whiteboard: Option<restdesk_platform::WhiteboardHandle> = None;
    // 跟随远端光标/窗口焦点（参照 RustDesk follow-remote-cursor / follow-remote-window）：
    // 主控端通过 SessionOption 实时开关，光标线程按开关检测显示器变化并下发 FollowCurrentDisplay。
    let follow_remote_cursor = Arc::new(AtomicBool::new(false));
    let follow_remote_window = Arc::new(AtomicBool::new(false));
    let producer: Option<thread::JoinHandle<()>> = if file_transfer || terminal || port_forward {
        None
    } else {
        let writer = Arc::clone(&writer);
        let ctl = Arc::clone(&ctl);
        let stop = Arc::clone(&stop);
        let screen_slot = Arc::clone(&screen_slot);
        let client_info = client_info.clone();
        let qos = Arc::clone(&qos);
        let recorder = incoming_recorder.clone();
        let backend = Arc::clone(&backend);
        let state = Arc::clone(&state);
        let privacy = Arc::clone(&privacy);
        thread::Builder::new()
            .name("restdesk-host-stream".to_string())
            .spawn(move || {
                stream_loop(
                    &screen_slot,
                    &writer,
                    &ctl,
                    &qos,
                    &stop,
                    &client_info,
                    recorder.as_deref(),
                    &backend,
                    &state,
                    &privacy,
                    view_camera,
                    negotiated_codec,
                );
            })
            .map_err(|e| log::warn!("启动被控端推流线程失败: {e}"))
            .ok()
    };
    let clip_thread: Option<thread::JoinHandle<()>> = if file_transfer || terminal || port_forward {
        None
    } else {
        let writer = Arc::clone(&writer);
        let stop = Arc::clone(&stop);
        let clipboard = Arc::clone(&clipboard);
        let last_files_sig = Arc::clone(&last_files_sig);
        let last_multi = Arc::clone(&last_multi);
        let remote_batches = Arc::clone(&remote_batches);
        let permissions = Arc::clone(&permissions_handle);
        thread::Builder::new()
            .name("restdesk-host-clip".to_string())
            .spawn(move || {
                clipboard_loop(
                    &clipboard,
                    &writer,
                    initial_seq,
                    &last_files_sig,
                    &last_multi,
                    &remote_batches,
                    &permissions,
                    &stop,
                );
            })
            .map_err(|e| log::warn!("启动被控端剪贴板线程失败: {e}"))
            .ok()
    };

    // 主控端下发的音频开关（默认开启，与 RustDesk 一致）
    let controller_audio_on = Arc::new(AtomicBool::new(true));
    let audio_thread = if !file_transfer && !terminal && !port_forward && backend.supports_audio() {
        let backend = Arc::clone(&backend);
        let writer = Arc::clone(&writer);
        let stop = Arc::clone(&stop);
        let permissions = Arc::clone(&permissions_handle);
        let controller_audio_on = Arc::clone(&controller_audio_on);
        let audio_state = Arc::clone(&state);
        match thread::Builder::new()
            .name("restdesk-host-audio".to_string())
            .spawn(move || {
                audio_loop(
                    backend,
                    writer,
                    stop,
                    permissions,
                    controller_audio_on,
                    audio_state,
                );
            }) {
            Ok(handle) => Some(handle),
            Err(e) => {
                log::warn!("启动被控端音频线程失败: {e}");
                None
            }
        }
    } else {
        None
    };

    // ---- 8. 读循环（当前线程）----
    // 输入执行器由读循环和权限监视线程共享：收回键鼠权限或会话结束时立即补发抬起。
    let input_sink: Arc<Mutex<Box<dyn InputSink>>> = Arc::new(Mutex::new(backend.create_input()));
    // 当前是否通过 Win32 BlockInput 阻止了被控端本机用户输入（读循环与权限监视线程共享）
    let block_input_active: Arc<Mutex<bool>> = Arc::new(Mutex::new(false));
    lock_input(&input_sink).set_viewport(
        cur_display.origin_x,
        cur_display.origin_y,
        cur_display.width,
        cur_display.height,
    );
    let privacy_monitor: Option<thread::JoinHandle<()>> =
        if file_transfer || terminal || port_forward {
            None
        } else {
            let privacy = Arc::clone(&privacy);
            let writer = Arc::clone(&writer);
            let stop = Arc::clone(&stop);
            let client_info = client_info.clone();
            thread::Builder::new()
                .name("restdesk-host-privacy".to_string())
                .spawn(move || {
                    privacy_monitor_loop(&privacy, &writer, &stop, &client_info);
                })
                .map_err(|e| log::warn!("启动被控端隐私屏监视线程失败: {e}"))
                .ok()
        };
    let mut file_rx = FileReceiver::new(state.receive_dir().to_path_buf());
    // 本机 -> 主控端的文字聊天发送线程（参照 RustDesk 会话内文字聊天）
    let (host_chat_tx, host_chat_rx) = mpsc::channel::<String>();
    if !file_transfer && !terminal && !port_forward {
        state.set_chat_sender(Some(host_chat_tx));
    }
    let chat_thread: Option<thread::JoinHandle<()>> = if file_transfer || terminal || port_forward {
        None
    } else {
        let writer = Arc::clone(&writer);
        let stop = Arc::clone(&stop);
        let state = Arc::clone(&state);
        thread::Builder::new()
            .name("restdesk-host-chat".to_string())
            .spawn(move || {
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match host_chat_rx.recv_timeout(Duration::from_millis(200)) {
                        Ok(text) => {
                            let Ok(payload) = encode_msg(&ChatMsg { text: text.clone() }) else {
                                continue;
                            };
                            match write_locked(&writer, FrameKind::Chat, &payload) {
                                Ok(()) => state.record_chat_from_host(text),
                                Err(e) => {
                                    log::debug!("发送聊天消息失败（连接已断开）: {e}");
                                    break;
                                }
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .map_err(|e| log::warn!("启动被控端聊天线程失败: {e}"))
            .ok()
    };
    // 会话权限变更监视线程：被控端本机切换任意权限开关后立即向主控端推送完整权限快照
    let permission_thread: Option<thread::JoinHandle<()>> = {
        let writer = Arc::clone(&writer);
        let stop = Arc::clone(&stop);
        let permissions = Arc::clone(&permissions_handle);
        let backend = Arc::clone(&backend);
        let block_input_active = Arc::clone(&block_input_active);
        // 仅桌面/摄像头会话持有输入执行器；其它连接类型没有键鼠注入
        let permission_input_sink = if file_transfer || terminal || port_forward || view_camera {
            None
        } else {
            Some(Arc::clone(&input_sink))
        };
        thread::Builder::new()
            .name("restdesk-host-permission".to_string())
            .spawn(move || {
                permission_monitor_loop(
                    &permissions,
                    &writer,
                    &stop,
                    sent_permissions,
                    permission_input_sink.as_ref(),
                    &backend,
                    &block_input_active,
                );
            })
            .map_err(|e| log::warn!("启动被控端权限监视线程失败: {e}"))
            .ok()
    };
    // 粘键超时释放线程：参照 RustDesk `fix_key_down_timeout_loop`，定时补发超时的抬起事件。
    let stuck_key_thread: Option<thread::JoinHandle<()>> =
        if file_transfer || terminal || port_forward || view_camera {
            None
        } else {
            let input_sink = Arc::clone(&input_sink);
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("restdesk-host-stuck-keys".to_string())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        sleep_interruptible(STUCK_KEY_CHECK_INTERVAL, &stop);
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let released = lock_input(&input_sink).release_stale(STUCK_KEY_TIMEOUT);
                        if released > 0 {
                            log::info!("超时释放 {released} 个仍按下的按键，避免远端粘键");
                        }
                    }
                })
                .map_err(|e| log::warn!("启动被控端粘键释放线程失败: {e}"))
                .ok()
        };
    let cancelled_downloads: Arc<Mutex<HashSet<u32>>> = Arc::new(Mutex::new(HashSet::new()));
    // 本机 -> 新控制端的切回控制端请求（仅通过切换回连建立的会话允许发送）
    let (switch_back_tx, switch_back_rx) = mpsc::channel::<()>();
    if !file_transfer && !terminal && !port_forward {
        state.set_switch_back_sender(Some(switch_back_tx));
    }
    let switch_back_thread: Option<thread::JoinHandle<()>> =
        if file_transfer || terminal || port_forward {
            None
        } else {
            let writer = Arc::clone(&writer);
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("restdesk-host-switch-back".to_string())
                .spawn(move || {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        match switch_back_rx.recv_timeout(Duration::from_millis(200)) {
                            Ok(()) => {
                                if write_locked(&writer, FrameKind::SwitchBack, b"").is_err() {
                                    log::debug!("发送切回控制端请求失败（连接已断开）");
                                    break;
                                }
                                log::info!("已向主控端发送切回控制端请求");
                            }
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                })
                .map_err(|e| log::warn!("启动被控端切回线程失败: {e}"))
                .ok()
        };
    // 远端鼠标光标同步线程：独立于推流循环，屏幕静止时也能持续发送位置与形状变化
    let cursor_thread: Option<thread::JoinHandle<()>> =
        if file_transfer || view_camera || terminal || port_forward {
            None
        } else {
            let backend = Arc::clone(&backend);
            let writer = Arc::clone(&writer);
            let stop = Arc::clone(&stop);
            let displays = Arc::clone(&displays);
            let follow_cursor_flag = Arc::clone(&follow_remote_cursor);
            let follow_window_flag = Arc::clone(&follow_remote_window);
            thread::Builder::new()
                .name("restdesk-host-cursor".to_string())
                .spawn(move || {
                    cursor_loop(
                        &backend,
                        &writer,
                        &stop,
                        &displays,
                        &follow_cursor_flag,
                        &follow_window_flag,
                    );
                })
                .map_err(|e| log::warn!("启动被控端光标线程失败: {e}"))
                .ok()
        };
    let mut current_display = cur_display.clone();
    // 显示器/摄像头热插拔监视线程：列表变化时更新共享列表并推送 DisplayList
    let display_list_thread: Option<thread::JoinHandle<()>> =
        if file_transfer || terminal || port_forward {
            None
        } else {
            let backend = Arc::clone(&backend);
            let writer = Arc::clone(&writer);
            let stop = Arc::clone(&stop);
            let displays = Arc::clone(&displays);
            thread::Builder::new()
                .name("restdesk-host-displaylist".to_string())
                .spawn(move || {
                    display_list_loop(&backend, &writer, &stop, &displays, view_camera);
                })
                .map_err(|e| log::warn!("启动被控端显示器热插拔监视线程失败: {e}"))
                .ok()
        };
    // 语音通话应答线程：轮询本机界面的接听/拒绝决定并回发 VoiceCallResponse
    let voice_thread: Option<thread::JoinHandle<()>> = if file_transfer || terminal || port_forward
    {
        None
    } else {
        let writer = Arc::clone(&writer);
        let stop = Arc::clone(&stop);
        let state = Arc::clone(&state);
        thread::Builder::new()
            .name("restdesk-host-voice".to_string())
            .spawn(move || {
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some((req_timestamp, accepted)) = state.take_voice_call_decision() {
                        let resp = VoiceCallResponseMsg {
                            accepted,
                            req_timestamp,
                            ack_timestamp: now_ms() as i64,
                        };
                        let Ok(bytes) = encode_msg(&resp) else {
                            continue;
                        };
                        if let Err(e) = write_locked(&writer, FrameKind::VoiceCallResponse, &bytes)
                        {
                            log::debug!("发送语音通话应答失败（连接已断开）: {e}");
                            break;
                        }
                        if accepted {
                            log::info!("已接受主控端语音通话请求（请求时间戳 {req_timestamp}）");
                        } else {
                            state.stop_voice_call();
                            log::info!("已拒绝主控端语音通话请求（请求时间戳 {req_timestamp}）");
                        }
                    }
                    thread::sleep(Duration::from_millis(30));
                }
            })
            .map_err(|e| log::warn!("启动被控端语音通话线程失败: {e}"))
            .ok()
    };
    // 远程终端会话：本机 PTY 管理器与输出泵线程（参照 RustDesk terminal_service）
    let terminal_manager: Option<Arc<Mutex<TerminalManager>>> = if terminal {
        let fallback_id = format!("ts_{}", random_hex(16));
        match acquire_terminal_service(
            &terminal_requested_service_id,
            fallback_id,
            terminal_requested_persistent,
        ) {
            Ok(manager) => Some(manager),
            Err(e) => {
                // 异常编号（过长/服务数量达到上限）时回退到本连接独立的临时服务，保证终端仍可用
                log::warn!("获取持久终端服务失败，改用临时服务: {e}");
                let manager = Arc::new(Mutex::new(TerminalManager::new(format!(
                    "ts_{}",
                    random_hex(16)
                ))));
                manager
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_persistent(false);
                Some(manager)
            }
        }
    } else {
        None
    };
    let terminal_service_id: Option<String> = terminal_manager.as_ref().map(|manager| {
        manager
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .service_id()
            .to_string()
    });
    let terminal_thread: Option<thread::JoinHandle<()>> = match terminal_manager.as_ref() {
        Some(manager) => {
            let manager = Arc::clone(manager);
            let writer = Arc::clone(&writer);
            let stop = Arc::clone(&stop);
            let permissions = Arc::clone(&permissions_handle);
            let service_id = terminal_service_id.clone();
            thread::Builder::new()
                .name("restdesk-host-terminal".to_string())
                .spawn(move || {
                    loop {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        // 被控端在会话中关闭“远程终端”权限时立即通知主控端并销毁终端服务，
                        // 无需等待主控端下一次发送终端操作（参照 RustDesk 权限实时生效）
                        if !permissions
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .terminal
                        {
                            let mut ids = lock_mutex(&manager).terminal_ids();
                            if ids.is_empty() {
                                ids.push(0);
                            }
                            for terminal_id in ids {
                                let response = TerminalResponseMsg::Error(TerminalError {
                                    terminal_id,
                                    message: "远程终端权限已被被控端收回".to_string(),
                                });
                                let _ = send_terminal_response(&writer, &response);
                            }
                            if let Some(service_id) = service_id.as_deref() {
                                release_terminal_service(service_id, &manager);
                            } else {
                                lock_mutex(&manager).shutdown_all();
                            }
                            break;
                        }
                        let outputs = lock_mutex(&manager).poll_outputs();
                        let mut disconnected = false;
                        for response in outputs {
                            if send_terminal_response(&writer, &response).is_err() {
                                disconnected = true;
                                break;
                            }
                        }
                        if disconnected {
                            break;
                        }
                        sleep_interruptible(Duration::from_millis(10), &stop);
                    }
                })
                .map_err(|e| log::warn!("启动被控端终端输出线程失败: {e}"))
                .ok()
        }
        None => None,
    };
    // 语音通话期间播放主控端发来的麦克风音频（收到 AudioFormat 时惰性创建）
    let mut voice_player: Option<AudioPlayer> = None;
    let mut current_index = display_index;
    let mut bye_reason = String::new();
    // 本会话是否成功切换过虚拟显示器；会话结束时参照 RustDesk `reset_all()` 全部拔出
    let mut virtual_display_touched = false;
    // 当前会话端口转发多路复用状态（仅独立端口转发连接创建，每条通道使用独立工作线程）
    let port_forward_mux = port_forward_login_target.map(|target| {
        crate::port_forward::PortForwardMux::new(Arc::clone(&writer), Arc::clone(&stop), target)
    });
    // 主控端下发的“会话结束后锁定”选项（参照 RustDesk lock-after-session-end）
    let mut lock_after_session_end = false;
    // 主控端分块发送的大剪贴板文本/富文本重组状态
    let mut clipboard_chunks = ClipboardChunkReassembler::new();
    // 自动关闭不活跃会话（参照 RustDesk `allow-auto-disconnect` / `auto-disconnect-timeout`）：
    // 仅远程桌面会话启用；主控端键鼠输入、聊天、会话选项或切换显示器会刷新活动时间。
    let auto_disconnect_enabled =
        !(file_transfer || terminal || port_forward || view_camera) && state.auto_disconnect();
    let auto_disconnect_timeout =
        Duration::from_secs(state.auto_disconnect_timeout_minutes().saturating_mul(60));
    let mut last_remote_activity = Instant::now();

    loop {
        if auto_disconnect_enabled && last_remote_activity.elapsed() >= auto_disconnect_timeout {
            let reason = "由于长时间无操作, 连接被自动断开";
            if let Ok(bytes) = encode_msg(&ByeMsg {
                reason: reason.to_string(),
            }) {
                let _ = write_locked(&writer, FrameKind::Bye, &bytes);
            }
            bye_reason = reason.to_string();
            log::info!("会话因长时间无操作自动断开 {peer}");
            break;
        }
        match conn.read_frame() {
            Ok((kind, payload)) => match kind {
                // 参照 RustDesk：File Transfer 独立会话只允许文件传输相关帧，忽略输入/剪贴板/语音/隐私屏等
                _ if file_transfer
                    && !matches!(
                        kind,
                        FrameKind::Ping
                            | FrameKind::Bye
                            | FrameKind::DirRequest
                            | FrameKind::FileOffer
                            | FrameKind::FileChunk
                            | FrameKind::FileDone
                            | FrameKind::FileCancel
                            | FrameKind::FilePull
                    ) =>
                {
                    log::debug!("文件传输会话忽略非文件传输消息: {kind:?}");
                }
                // 参照 RustDesk：View Camera 会话只允许摄像头查看相关消息，忽略输入/文件/剪贴板等
                _ if view_camera
                    && !matches!(
                        kind,
                        FrameKind::Ping
                            | FrameKind::TestDelay
                            | FrameKind::Quality
                            | FrameKind::Display
                            | FrameKind::VideoCodecUpdate
                            | FrameKind::Bye
                    ) =>
                {
                    log::debug!("查看摄像头会话忽略非摄像头消息: {kind:?}");
                }
                // 参照 RustDesk：Terminal 独立会话只允许终端操作与心跳/断开帧
                _ if terminal
                    && !matches!(
                        kind,
                        FrameKind::Ping | FrameKind::Bye | FrameKind::TerminalAction
                    ) =>
                {
                    log::debug!("远程终端会话忽略非终端消息: {kind:?}");
                }
                // 参照 RustDesk：Port Forward 独立会话只允许端口转发通道与心跳/断开帧
                _ if port_forward
                    && !matches!(
                        kind,
                        FrameKind::Ping | FrameKind::Bye | FrameKind::PortForwardChannel
                    ) =>
                {
                    log::debug!("端口转发会话忽略非端口转发的消息: {kind:?}");
                }
                FrameKind::Input => match decode_msg::<InputEvent>(&payload) {
                    Ok(ev) => {
                        last_remote_activity = Instant::now();
                        // 参照 RustDesk show_my_cursor：即使没有键鼠权限，也继续更新白板覆盖层
                        if let Some(wb) = whiteboard.as_ref() {
                            let origin_x = current_display.origin_x;
                            let origin_y = current_display.origin_y;
                            match &ev {
                                InputEvent::MouseMove { x, y } => {
                                    wb.update(restdesk_platform::WhiteboardEvent::Cursor(
                                        restdesk_platform::WhiteboardCursor {
                                            x: (origin_x + *x) as f32,
                                            y: (origin_y + *y) as f32,
                                            argb: cursor_argb,
                                            btns: 0,
                                            text: cursor_text.clone(),
                                        },
                                    ));
                                }
                                InputEvent::MouseButton {
                                    button: MouseButton::Left,
                                    pressed: false,
                                    x,
                                    y,
                                } => {
                                    wb.update(restdesk_platform::WhiteboardEvent::Cursor(
                                        restdesk_platform::WhiteboardCursor {
                                            x: (origin_x + *x) as f32,
                                            y: (origin_y + *y) as f32,
                                            argb: cursor_argb,
                                            btns: 1,
                                            text: cursor_text.clone(),
                                        },
                                    ));
                                }
                                _ => {}
                            }
                        }
                        if permission_enabled(&permissions_handle, PermissionKind::KeyboardMouse) {
                            lock_input(&input_sink).dispatch(&ev);
                        } else {
                            log::debug!("键盘/鼠标权限未开启，忽略输入事件");
                        }
                    }
                    Err(e) => log::debug!("收到非法的输入事件: {e}"),
                },
                FrameKind::Ping => {
                    if let Ok(ping) = decode_msg::<PingMsg>(&payload) {
                        let pong = PongMsg {
                            ts_ms: ping.ts_ms,
                            host_ts_ms: now_ms(),
                        };
                        if let Ok(bytes) = encode_msg(&pong) {
                            let _ = write_locked(&writer, FrameKind::Pong, &bytes);
                        }
                    }
                }
                FrameKind::TestDelay => {
                    if let Ok(probe) = decode_msg::<TestDelayMsg>(&payload) {
                        if probe.from_client {
                            // 主控端发起的探针原样回显，与 RustDesk 保持一致。
                            if let Ok(bytes) = encode_msg(&probe) {
                                let _ = write_locked(&writer, FrameKind::TestDelay, &bytes);
                            }
                        } else {
                            // 被控端自己发出的探针被回显：计算含视频排队在内的往返延迟并交给 QoS。
                            let mut runtime = lock_mutex(&qos);
                            if let Some(sent) = runtime.last_test_delay.take() {
                                let delay =
                                    sent.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                                runtime.network_delay = delay;
                                runtime.qos.user_network_delay(QOS_VIEWER_ID, delay);
                            }
                        }
                    }
                }
                FrameKind::MultiClipboards => {
                    if !permission_enabled(&permissions_handle, PermissionKind::Clipboard) {
                        log::debug!("剪贴板权限未开启，忽略多格式剪贴板同步");
                        clipboard_chunks.reset();
                    } else if let Ok(msg) = decode_msg::<MultiClipboardsMsg>(&payload) {
                        apply_remote_clipboard_multi(
                            &clipboard,
                            msg,
                            &last_files_sig,
                            &last_multi,
                            &remote_batches,
                        );
                    }
                }
                FrameKind::ClipboardChunk => {
                    if !permission_enabled(&permissions_handle, PermissionKind::Clipboard) {
                        log::debug!("剪贴板权限未开启，忽略分块剪贴板同步");
                        clipboard_chunks.reset();
                    } else {
                        match clipboard_chunks.accept(&payload) {
                            Ok(Some(data)) => {
                                if let Ok(msg) = decode_msg::<MultiClipboardsMsg>(&data) {
                                    apply_remote_clipboard_multi(
                                        &clipboard,
                                        msg,
                                        &last_files_sig,
                                        &last_multi,
                                        &remote_batches,
                                    );
                                }
                            }
                            Ok(None) => {}
                            Err(e) => log::debug!("丢弃非法剪贴板分块: {e}"),
                        }
                    }
                }
                FrameKind::Chat => {
                    if let Ok(msg) = decode_msg::<ChatMsg>(&payload) {
                        match ChatMsg::sanitize(&msg.text) {
                            Ok(text) => {
                                last_remote_activity = Instant::now();
                                log::info!("收到主控端聊天消息（{} 字符）", text.chars().count());
                                state.record_chat_from_controller(text);
                            }
                            Err(e) => log::debug!("忽略非法的聊天消息: {e}"),
                        }
                    }
                }
                FrameKind::PortForwardChannel => {
                    if let Some(port_forward) = port_forward_mux.as_ref() {
                        if let Ok(msg) = decode_msg::<PortForwardChannel>(&payload) {
                            // 参照 RustDesk：隧道权限仅在 open 时实时求值
                            port_forward.handle(msg, || {
                                // 附加隧道会话与主活跃会话共用被控端实时权限开关：
                                // 任一侧收回「端口转发」后拒绝新通道
                                permission_enabled(&permissions_handle, PermissionKind::Tunnel)
                                    && state
                                        .active()
                                        .map(|client| client.permissions().tunnel)
                                        .unwrap_or(true)
                            });
                        }
                    } else {
                        log::debug!("非端口转发会话收到端口转发通道帧，忽略");
                    }
                }
                FrameKind::DirRequest => {
                    if let Ok(req) = decode_msg::<DirRequest>(&payload) {
                        let resp = if permission_enabled(
                            &permissions_handle,
                            PermissionKind::FileTransfer,
                        ) {
                            crate::dir_ops::handle_request(&req)
                        } else {
                            log::debug!("文件传输权限未开启，拒绝文件管理器请求");
                            crate::dir_ops::denied_response(req.id)
                        };
                        if let Ok(bytes) = encode_msg(&resp) {
                            let _ = write_locked(&writer, FrameKind::DirResponse, &bytes);
                        }
                    }
                }
                FrameKind::Quality => {
                    if let Ok(q) = decode_msg::<QualityMsg>(&payload) {
                        ctl.apply(&q);
                    }
                }
                FrameKind::VideoCodecRequest => {
                    // 主控端视频解码失败，后续帧统一回退 JPEG（只升不降，避免反复抖动）
                    if !ctl.force_jpeg.swap(true, Ordering::Relaxed) {
                        log::warn!("主控端请求回退 JPEG 视频编码");
                    }
                }
                FrameKind::VideoCodecUpdate => match decode_msg::<VideoCodecUpdateMsg>(&payload) {
                    Ok(msg) => {
                        let codecs = msg.codecs;
                        let chosen = negotiate_video_codec(&codecs);
                        log::info!(
                            "主控端请求会话内切换视频编码：候选 {:?}，选择 {:?}{}",
                            codecs,
                            chosen,
                            if msg.prefer_i444 {
                                "（4:4:4 真彩色）"
                            } else {
                                ""
                            }
                        );
                        ctl.apply_video_codecs(codecs, msg.prefer_i444);
                    }
                    Err(e) => log::debug!("收到非法的视频编码更新请求: {e}"),
                },
                FrameKind::Privacy => {
                    if let Ok(msg) = decode_msg::<PrivacyMsg>(&payload) {
                        let options = PrivacyOptions {
                            lock_input: msg.lock_input,
                            mode: msg.mode,
                        };
                        let (enabled, locked, message) = if msg.enabled
                            && !permission_enabled(&permissions_handle, PermissionKind::PrivacyMode)
                        {
                            log::info!("隐私屏权限未开启，拒绝主控端开启请求");
                            (false, false, "被控端未授予隐私屏权限".to_string())
                        } else {
                            // 预先切换到放大镜采集（RustDesk 在抓屏排除不可用时使用），
                            // 避免遮罩已出现但采集源尚未切换时把遮罩画面推给主控端
                            let mut pre_error: Option<String> = None;
                            if msg.enabled
                                && lock_privacy(&privacy).planned_magnifier_capture(msg.mode)
                            {
                                if let Err(e) =
                                    switch_capture_for_privacy(&backend, &state, &screen_slot, true)
                                {
                                    log::warn!("切换放大镜采集失败: {e}");
                                    pre_error = Some(e.to_string());
                                }
                            }
                            if let Some(e) = pre_error {
                                (false, false, format!("开启隐私屏失败：{e}"))
                            } else {
                                match lock_privacy(&privacy).set_options(msg.enabled, &options) {
                                    Ok(report) => {
                                        (report.enabled, report.input_locked, report.message)
                                    }
                                    Err(e) => {
                                        log::warn!("切换隐私屏失败: {e}");
                                        // 开启失败时确保遮罩处于关闭状态
                                        let _ = lock_privacy(&privacy).set_enabled(false);
                                        (false, false, format!("开启隐私屏失败: {e}"))
                                    }
                                }
                            }
                        };
                        // 让采集源与隐私屏实际生效方式一致（含降级成功或开启失败回滚）
                        reconcile_privacy_capture(&backend, &state, &screen_slot, &privacy);
                        client_info.set_privacy(enabled);
                        client_info.set_privacy_locked(locked);
                        log::info!(
                            "隐私屏{}（锁定键鼠={}）：{}",
                            if enabled { "已开启" } else { "已关闭" },
                            locked,
                            message
                        );
                        let resp = PrivacyMsg {
                            enabled,
                            lock_input: locked,
                            mode: msg.mode,
                            input_locked: locked,
                            message,
                        };
                        if let Ok(bytes) = encode_msg(&resp) {
                            let _ = write_locked(&writer, FrameKind::Privacy, &bytes);
                        }
                    }
                }
                FrameKind::SessionOption => {
                    last_remote_activity = Instant::now();
                    if let Ok(msg) = decode_msg::<SessionOptionMsg>(&payload) {
                        if let Some(enabled) = msg.lock_after_session_end {
                            lock_after_session_end = enabled;
                            log::info!("主控端设置会话结束后锁定：{enabled}");
                        }
                        if let Some(enabled) = msg.show_my_cursor {
                            // 参照 RustDesk：show_my_cursor 切换被控端本机屏幕上的白板覆盖层
                            if enabled
                                && !file_transfer
                                && !view_camera
                                && !terminal
                                && !port_forward
                            {
                                if whiteboard.is_none() {
                                    match backend.create_whiteboard() {
                                        Ok(handle) => {
                                            whiteboard = Some(handle);
                                            log::info!("主控端开启显示我的光标");
                                        }
                                        Err(e) => {
                                            log::warn!("创建显示我的光标白板覆盖层失败: {e}");
                                        }
                                    }
                                }
                            } else if !enabled {
                                if let Some(handle) = whiteboard.take() {
                                    handle.clear();
                                }
                                log::info!("主控端关闭显示我的光标");
                            }
                        }
                        if let Some(enabled) = msg.block_input {
                            // 参照 RustDesk `update_options`：需要同时具备键鼠控制与阻止用户输入权限；
                            // 执行结果通过 BackNotification 回执给主控端。
                            let allowed = permission_enabled(
                                &permissions_handle,
                                PermissionKind::KeyboardMouse,
                            ) && permission_enabled(
                                &permissions_handle,
                                PermissionKind::BlockInput,
                            );
                            if !allowed {
                                log::info!(
                                    "缺少键鼠控制或阻止用户输入权限，拒绝阻止输入请求: {enabled}"
                                );
                                let state = if enabled {
                                    BlockInputState::OnFailed
                                } else {
                                    BlockInputState::OffFailed
                                };
                                send_block_input_notification(
                                    &writer,
                                    state,
                                    "无权限（需要键鼠控制与阻止用户输入权限）",
                                );
                            } else {
                                match set_host_block_input(&backend, &block_input_active, enabled) {
                                    Ok(()) => {
                                        log::info!(
                                            "已{}被控端本机用户输入",
                                            if enabled { "阻止" } else { "恢复" }
                                        );
                                        send_block_input_notification(
                                            &writer,
                                            if enabled {
                                                BlockInputState::OnSucceeded
                                            } else {
                                                BlockInputState::OffSucceeded
                                            },
                                            "",
                                        );
                                    }
                                    Err(e) => {
                                        log::warn!(
                                            "{}被控端本机用户输入失败: {e}",
                                            if enabled { "阻止" } else { "恢复" }
                                        );
                                        send_block_input_notification(
                                            &writer,
                                            if enabled {
                                                BlockInputState::OnFailed
                                            } else {
                                                BlockInputState::OffFailed
                                            },
                                            &e,
                                        );
                                    }
                                }
                            }
                        }
                        if let Some(enabled) = msg.follow_remote_cursor {
                            follow_remote_cursor.store(enabled, Ordering::Relaxed);
                            log::info!("主控端设置跟随远端光标：{enabled}");
                        }
                        if let Some(enabled) = msg.follow_remote_window {
                            follow_remote_window.store(enabled, Ordering::Relaxed);
                            log::info!("主控端设置跟随远端窗口焦点：{enabled}");
                        }
                    }
                }
                FrameKind::VirtualDisplay => {
                    if let Ok(msg) = decode_msg::<VirtualDisplayMsg>(&payload) {
                        // 参照 RustDesk `toggle_virtual_display`：未授予键鼠权限时拒绝；
                        // 不支持的平台返回错误说明；失败与成功都回执给主控端。
                        let result: Result<u32, String> = if view_camera
                            || file_transfer
                            || terminal
                            || port_forward
                        {
                            Err("当前会话类型不支持虚拟显示器".to_string())
                        } else if !permission_enabled(
                            &permissions_handle,
                            PermissionKind::KeyboardMouse,
                        ) {
                            log::info!(
                                "键鼠权限未开启，拒绝虚拟显示器请求: display={} on={}",
                                msg.display,
                                msg.on
                            );
                            Err("对端拒绝（键鼠权限未开启）".to_string())
                        } else if !backend.supports_virtual_display() {
                            Err("被控端不支持虚拟显示器（需要 Windows 10 2004 及以上并在后台服务模式下运行）".to_string())
                        } else {
                            match backend.toggle_virtual_display(msg.display, msg.on) {
                                Ok(count) => {
                                    virtual_display_touched = true;
                                    log::info!(
                                        "虚拟显示器操作成功：display={} on={} 当前数量={count}",
                                        msg.display,
                                        msg.on
                                    );
                                    Ok(count)
                                }
                                Err(e) => {
                                    log::warn!(
                                        "虚拟显示器操作失败：display={} on={} 错误={e}",
                                        msg.display,
                                        msg.on
                                    );
                                    Err(e)
                                }
                            }
                        };
                        let resp = match result {
                            Ok(count) => VirtualDisplayMsg {
                                display: msg.display,
                                on: msg.on,
                                ok: true,
                                count,
                                error: String::new(),
                            },
                            Err(error) => VirtualDisplayMsg {
                                display: msg.display,
                                on: msg.on,
                                ok: false,
                                count: backend.virtual_display_count(),
                                error,
                            },
                        };
                        if let Ok(bytes) = encode_msg(&resp) {
                            let _ = write_locked(&writer, FrameKind::VirtualDisplay, &bytes);
                        }
                    }
                }
                FrameKind::SystemAction => {
                    if let Ok(msg) = decode_msg::<SystemActionMsg>(&payload) {
                        let result = if permission_enabled(
                            &permissions_handle,
                            PermissionKind::KeyboardMouse,
                        ) {
                            log::info!("收到主控端系统快捷动作：{}", msg.action.label());
                            backend.perform_system_action(msg.action)
                        } else {
                            Err("键盘/鼠标权限未开启，拒绝系统快捷动作".to_string())
                        };
                        let resp = SystemActionMsg::result(msg.action, result);
                        if let Ok(bytes) = encode_msg(&resp) {
                            let _ = write_locked(&writer, FrameKind::SystemAction, &bytes);
                        }
                    }
                }
                FrameKind::Display => {
                    last_remote_activity = Instant::now();
                    if view_camera {
                        if let Ok(req) = decode_msg::<DisplayMsg>(&payload) {
                            // 先取出列表副本，避免 if let 临时锁守卫在分支内再次加锁导致自锁
                            let camera_target = lock_mutex(&displays)
                                .iter()
                                .find(|d| d.index == req.index)
                                .cloned();
                            let reply_info = if req.index == current_index
                                || req.index == ALL_DISPLAYS_INDEX
                            {
                                DisplayMsg::from_info(&current_display)
                            } else if let Some(info) = camera_target {
                                match backend.create_camera(info.index) {
                                    Ok(new_screen) => {
                                        let (w, h) = new_screen.dimensions();
                                        if w == 0 || h == 0 {
                                            log::warn!("摄像头 {} 尺寸无效", info.index);
                                            DisplayMsg::from_info(&current_display)
                                        } else {
                                            {
                                                let mut slot = lock_mutex(&screen_slot);
                                                slot.screen = new_screen;
                                                slot.generation = slot.generation.wrapping_add(1);
                                                slot.display_index = info.index;
                                                slot.origin_x = info.origin_x;
                                                slot.origin_y = info.origin_y;
                                                slot.magnifier = false;
                                            }
                                            let info = DisplayInfo {
                                                width: w,
                                                height: h,
                                                ..info
                                            };
                                            if let Some(item) = lock_mutex(&displays)
                                                .iter_mut()
                                                .find(|d| d.index == info.index)
                                            {
                                                *item = info.clone();
                                            }
                                            lock_input(&input_sink).set_viewport(
                                                info.origin_x,
                                                info.origin_y,
                                                info.width,
                                                info.height,
                                            );
                                            log::info!(
                                                "切换摄像头到 {}（{}x{}）",
                                                info.name,
                                                info.width,
                                                info.height
                                            );
                                            current_index = info.index;
                                            current_display = info.clone();
                                            DisplayMsg::from_info(&info)
                                        }
                                    }
                                    Err(e) => {
                                        log::warn!("切换摄像头失败: {e}");
                                        DisplayMsg::from_info(&current_display)
                                    }
                                }
                            } else {
                                DisplayMsg::from_info(&current_display)
                            };
                            if let Ok(bytes) = encode_msg(&reply_info) {
                                let _ = write_locked(&writer, FrameKind::Display, &bytes);
                            }
                        }
                        continue;
                    }
                    if let Ok(req) = decode_msg::<DisplayMsg>(&payload) {
                        // 全部显示器合并视图：按虚拟桌面坐标拼接各显示器采集源
                        // 相同索引也需在显示器几何变化（热插拔/分辨率调整）后重建
                        if req.index == ALL_DISPLAYS_INDEX {
                            let magnifier = lock_privacy(&privacy).uses_magnifier_capture();
                            let options = state
                                .screen_capture_options()
                                .with_magnifier_privacy(magnifier);
                            let reply_info = match backend.create_all_screens_with_options(options)
                            {
                                Ok(merged) => {
                                    let info = merged.info().clone();
                                    {
                                        let mut slot = lock_mutex(&screen_slot);
                                        slot.screen = Box::new(merged);
                                        slot.generation = slot.generation.wrapping_add(1);
                                        slot.display_index = ALL_DISPLAYS_INDEX;
                                        slot.origin_x = info.origin_x;
                                        slot.origin_y = info.origin_y;
                                        slot.magnifier = magnifier;
                                    }
                                    lock_input(&input_sink).set_viewport(
                                        info.origin_x,
                                        info.origin_y,
                                        info.width,
                                        info.height,
                                    );
                                    log::info!(
                                        "切换到全部显示器合并视图（{}x{}，起点 {},{}）",
                                        info.width,
                                        info.height,
                                        info.origin_x,
                                        info.origin_y
                                    );
                                    current_index = ALL_DISPLAYS_INDEX;
                                    current_display = info.clone();
                                    DisplayMsg::from_info(&info)
                                }
                                Err(e) => {
                                    log::warn!("创建全部显示器合并采集源失败: {e}");
                                    DisplayMsg::from_info(&current_display)
                                }
                            };
                            if let Ok(bytes) = encode_msg(&reply_info) {
                                let _ = write_locked(&writer, FrameKind::Display, &bytes);
                            }
                            continue;
                        }
                        let target = lock_mutex(&displays)
                            .iter()
                            .find(|d| d.index == req.index)
                            .cloned();
                        let reply_info = match target {
                            // 同一索引但几何/名称发生变化时也重建采集源
                            Some(info)
                                if info.index != current_index
                                    || info.width != current_display.width
                                    || info.height != current_display.height
                                    || info.origin_x != current_display.origin_x
                                    || info.origin_y != current_display.origin_y
                                    || info.name != current_display.name =>
                            {
                                let magnifier = lock_privacy(&privacy).uses_magnifier_capture();
                                let options = state
                                    .screen_capture_options()
                                    .with_magnifier_privacy(magnifier);
                                match backend.create_screen_for_with_options(info.index, options) {
                                    Ok(new_screen) => {
                                        let (w, h) = new_screen.dimensions();
                                        if w == 0 || h == 0 {
                                            log::warn!("显示器 {} 尺寸无效", info.index);
                                            DisplayMsg::from_info(&current_display)
                                        } else {
                                            {
                                                let mut slot = lock_mutex(&screen_slot);
                                                slot.screen = new_screen;
                                                slot.generation = slot.generation.wrapping_add(1);
                                                slot.display_index = info.index;
                                                slot.origin_x = info.origin_x;
                                                slot.origin_y = info.origin_y;
                                                slot.magnifier = magnifier;
                                            }
                                            let info = DisplayInfo {
                                                width: w,
                                                height: h,
                                                ..info
                                            };
                                            if let Some(item) = lock_mutex(&displays)
                                                .iter_mut()
                                                .find(|d| d.index == info.index)
                                            {
                                                *item = info.clone();
                                            }
                                            lock_input(&input_sink).set_viewport(
                                                info.origin_x,
                                                info.origin_y,
                                                info.width,
                                                info.height,
                                            );
                                            log::info!(
                                                "切换显示器到 {}（{}x{}）",
                                                info.index,
                                                info.width,
                                                info.height
                                            );
                                            current_index = info.index;
                                            current_display = info.clone();
                                            DisplayMsg::from_info(&info)
                                        }
                                    }
                                    Err(e) => {
                                        log::warn!("切换显示器失败: {e}");
                                        DisplayMsg::from_info(&current_display)
                                    }
                                }
                            }
                            _ => DisplayMsg::from_info(&current_display),
                        };
                        if let Ok(bytes) = encode_msg(&reply_info) {
                            let _ = write_locked(&writer, FrameKind::Display, &bytes);
                        }
                    }
                }
                FrameKind::FileOffer => {
                    if let Ok(offer) = decode_msg::<FileOffer>(&payload) {
                        if !permission_enabled(&permissions_handle, PermissionKind::FileTransfer) {
                            log::info!("文件传输权限未开启，拒绝文件 {}", offer.name);
                            let accept = FileAccept {
                                id: offer.id,
                                accepted: false,
                                reason: Some("被控端未授予文件传输权限".to_string()),
                                offset: 0,
                            };
                            if let Ok(bytes) = encode_msg(&accept) {
                                let _ = write_locked(&writer, FrameKind::FileAccept, &bytes);
                            }
                            continue;
                        }
                        let fp = if offer.fingerprint.is_empty() {
                            None
                        } else {
                            Some(offer.fingerprint.as_str())
                        };
                        let accept = match file_rx.offer_resumable_in(
                            if offer.dest_dir.trim().is_empty() {
                                None
                            } else {
                                Some(offer.dest_dir.as_str())
                            },
                            offer.id,
                            &offer.name,
                            offer.size,
                            offer.to_clipboard,
                            offer.effective_relative_path(),
                            offer.is_dir,
                            fp,
                            u64::MAX,
                        ) {
                            Ok(offset) => {
                                log::info!(
                                    "开始接收{}: {}（{} 字节，续传偏移 {offset}）",
                                    if offer.is_dir { "目录" } else { "文件" },
                                    offer.effective_relative_path(),
                                    offer.size
                                );
                                FileAccept {
                                    id: offer.id,
                                    accepted: true,
                                    reason: None,
                                    offset,
                                }
                            }
                            Err(reason) => {
                                log::warn!("拒绝文件 {}: {reason}", offer.name);
                                FileAccept {
                                    id: offer.id,
                                    accepted: false,
                                    reason: Some(reason),
                                    offset: 0,
                                }
                            }
                        };
                        if let Ok(bytes) = encode_msg(&accept) {
                            let _ = write_locked(&writer, FrameKind::FileAccept, &bytes);
                        }
                    }
                }
                FrameKind::FileChunk => match decode_file_chunk(&payload) {
                    Ok((id, data)) => {
                        if !permission_enabled(&permissions_handle, PermissionKind::FileTransfer) {
                            log::debug!("文件传输权限未开启，忽略文件块（id={id}）");
                            continue;
                        }
                        let was_receiving = file_rx.is_receiving();
                        if let Err(reason) = file_rx.write_chunk(id, &data) {
                            log::warn!("写入文件块失败（id={id}）: {reason}");
                            // 仅在确实处理过该文件时回复失败结果；已中止后的残余块直接忽略，避免刷屏
                            if was_receiving {
                                let result = FileResult {
                                    id,
                                    ok: false,
                                    path: None,
                                    reason: Some(reason),
                                };
                                if let Ok(bytes) = encode_msg(&result) {
                                    let _ = write_locked(&writer, FrameKind::FileResult, &bytes);
                                }
                            }
                        }
                    }
                    Err(e) => log::debug!("收到非法的文件块: {e}"),
                },
                FrameKind::FileDone => {
                    if let Ok(done) = decode_msg::<FileDone>(&payload) {
                        if !permission_enabled(&permissions_handle, PermissionKind::FileTransfer) {
                            let result = FileResult {
                                id: done.id,
                                ok: false,
                                path: None,
                                reason: Some("被控端未授予文件传输权限".to_string()),
                            };
                            if let Ok(bytes) = encode_msg(&result) {
                                let _ = write_locked(&writer, FrameKind::FileResult, &bytes);
                            }
                            continue;
                        }
                        let result = match file_rx.finish(done.id) {
                            Ok(path) => {
                                let path_str = path.to_string_lossy().to_string();
                                state.record_received_file(&path_str);
                                log::info!("文件接收完成，已保存到 {path_str}");
                                FileResult {
                                    id: done.id,
                                    ok: true,
                                    path: Some(path_str),
                                    reason: None,
                                }
                            }
                            Err(reason) => {
                                log::warn!("文件接收失败（id={}）: {reason}", done.id);
                                FileResult {
                                    id: done.id,
                                    ok: false,
                                    path: None,
                                    reason: Some(reason),
                                }
                            }
                        };
                        if let Ok(bytes) = encode_msg(&result) {
                            let _ = write_locked(&writer, FrameKind::FileResult, &bytes);
                        }
                    }
                }
                FrameKind::FileCancel => {
                    if let Ok(cancel) = decode_msg::<FileCancel>(&payload) {
                        if file_rx.cancel(cancel.id) {
                            log::info!("主控端取消了文件传输（id={}）", cancel.id);
                        }
                        // 同时尝试取消下载任务（若该编号正在下载）
                        lock_mutex(&cancelled_downloads).insert(cancel.id);
                    }
                }
                FrameKind::ClipboardFiles => {
                    // 把本轮接收完成且要求放入剪贴板的文件写入被控端剪贴板，供本地 Ctrl+V 粘贴
                    if !permission_enabled(&permissions_handle, PermissionKind::FileTransfer)
                        || !permission_enabled(&permissions_handle, PermissionKind::Clipboard)
                    {
                        log::debug!("文件传输或剪贴板权限未开启，忽略文件剪贴板写入");
                        continue;
                    }
                    let paths = file_rx.take_clipboard_files();
                    if !paths.is_empty() {
                        let ok = lock_clip(&clipboard).set_files(&paths);
                        if ok {
                            *lock_mutex(&last_files_sig) = Some(files_signature(&paths));
                            *lock_mutex(&last_multi) = None;
                            lock_mutex(&remote_batches).clear();
                            log::info!("已将 {} 个文件放入被控端剪贴板", paths.len());
                        } else {
                            log::warn!("写入被控端剪贴板失败");
                        }
                    }
                }
                FrameKind::FilePull => {
                    if let Ok(req) = decode_msg::<FilePullRequest>(&payload) {
                        if !permission_enabled(&permissions_handle, PermissionKind::FileTransfer) {
                            log::info!("文件传输权限未开启，拒绝下载请求（id={}）", req.id);
                            send_download_fail(&writer, req.id, "被控端未授予文件传输权限");
                            continue;
                        }
                        handle_file_pull(
                            req,
                            &remote_batches,
                            &writer,
                            &stop,
                            &cancelled_downloads,
                        );
                    }
                }
                FrameKind::AudioControl => {
                    let _ = apply_audio_control(&payload, &controller_audio_on);
                }
                FrameKind::VoiceCallRequest => match decode_msg::<VoiceCallRequestMsg>(&payload) {
                    Ok(req) => {
                        if req.is_connect {
                            if !state.is_voice_call_active() {
                                state.begin_voice_call(req.req_timestamp);
                                log::info!(
                                    "收到主控端 {} 的语音通话请求，等待本机接听/拒绝",
                                    client_info.name
                                );
                            }
                        } else {
                            if state.is_voice_call_active() || state.pending_voice_call().is_some()
                            {
                                state.stop_voice_call();
                                if let Some(player) = voice_player.as_ref() {
                                    player.clear();
                                }
                                log::info!("主控端已挂断语音通话");
                            }
                        }
                    }
                    Err(e) => log::debug!("解析语音通话请求失败: {e}"),
                },
                FrameKind::VoiceCallResponse => {
                    // 被控端未主动发起语音通话，收到应答仅做忽略
                    log::debug!("忽略未预期的语音通话应答");
                }
                FrameKind::AudioFormat => {
                    if state.is_voice_call_active() {
                        if let Ok(msg) = decode_msg::<AudioFormatMsg>(&payload) {
                            let player = voice_player.get_or_insert_with(AudioPlayer::new);
                            player.set_format(msg.sample_rate, msg.channels);
                        }
                    }
                }
                FrameKind::AudioFrame => {
                    if state.is_voice_call_active() {
                        if let Some(player) = voice_player.as_ref() {
                            player.push_frame(payload.clone());
                        }
                    }
                }
                FrameKind::SwitchSides => match decode_msg::<SwitchSidesMsg>(&payload) {
                    Ok(msg) if msg.is_valid() => {
                        if controller_device_id.is_empty() {
                            log::warn!("切换控制端请求缺少发起方设备码，忽略");
                        } else {
                            let target_addr = SocketAddr::new(peer.ip(), msg.control_port);
                            state.set_switch_outbound(SwitchOutboundRequest {
                                uuid: msg.uuid.clone(),
                                target_addr,
                                peer_device_id: controller_device_id.clone(),
                                peer_name: client_info.name.clone(),
                            });
                            log::info!(
                                "主控端 {}（{peer}）请求切换控制端，准备回连 {target_addr}",
                                client_info.name
                            );
                            bye_reason = "切换控制端".to_string();
                            break;
                        }
                    }
                    Ok(_) => log::warn!("收到非法的切换控制端请求（UUID 或端口无效），忽略"),
                    Err(e) => log::debug!("解析切换控制端请求失败: {e}"),
                },
                FrameKind::TerminalAction => match decode_msg::<TerminalActionMsg>(&payload) {
                    Ok(action) => {
                        let terminal_id = terminal_action_id(&action);
                        if !permission_enabled(&permissions_handle, PermissionKind::Terminal) {
                            if let Some(manager) = terminal_manager.as_ref() {
                                if let Some(service_id) = terminal_service_id.as_deref() {
                                    release_terminal_service(service_id, manager);
                                } else {
                                    lock_mutex(manager.as_ref()).shutdown_all();
                                }
                            }
                            let resp = TerminalResponseMsg::Error(TerminalError {
                                terminal_id,
                                message: "被控端已关闭远程终端权限".to_string(),
                            });
                            if send_terminal_response(&writer, &resp).is_err() {
                                break;
                            }
                            continue;
                        }
                        let Some(manager) = terminal_manager.as_ref() else {
                            log::debug!("非终端会话收到 TerminalAction，忽略");
                            continue;
                        };
                        let response = {
                            let mut manager = lock_mutex(manager);
                            let response = manager.handle_action(action);
                            // 对关闭/错误等立即响应，同时顺带回收已经到达的输出
                            let mut responses = manager.poll_outputs();
                            if let Some(response) = response {
                                responses.insert(0, response);
                            }
                            responses
                        };
                        let mut disconnected = false;
                        for response in response {
                            if send_terminal_response(&writer, &response).is_err() {
                                disconnected = true;
                                break;
                            }
                        }
                        if disconnected {
                            break;
                        }
                    }
                    Err(e) => log::debug!("解析终端操作失败: {e}"),
                },
                FrameKind::Bye => {
                    if let Ok(bye) = decode_msg::<ByeMsg>(&payload) {
                        bye_reason = bye.reason;
                    }
                    break;
                }
                other => log::debug!("忽略未预期的帧类型: {other:?}"),
            },
            Err(e) => {
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) {
                    bye_reason = "空闲超时".to_string();
                    log::info!("会话空闲超时，断开 {peer}");
                }
                break;
            }
        }
    }

    // ---- 9. 收尾：通知其他线程退出并等待回收 ----
    // 参照 RustDesk：断开/退出前抬起所有仍按下的按键与鼠标按键，避免被控端粘键。
    let released = lock_input(&input_sink).release_all();
    if released > 0 {
        log::info!("会话结束，释放 {released} 个仍按下的按键/鼠标按键");
    }
    // 参照 RustDesk：会话结束时必须恢复被控端本机输入，避免遗留阻止状态。
    if *lock_mutex(&block_input_active) {
        match backend.set_block_input(false) {
            Ok(()) => log::info!("会话结束，已恢复被控端本机用户输入"),
            Err(e) => log::warn!("会话结束恢复被控端本机用户输入失败: {e}"),
        }
        *lock_mutex(&block_input_active) = false;
    }
    // 参照 RustDesk：远程连接全部断开时复位虚拟显示器，避免遗留额外显示器
    if virtual_display_touched {
        match backend.reset_virtual_displays() {
            Ok(()) => log::info!("会话结束，已复位全部虚拟显示器"),
            Err(e) => log::warn!("会话结束复位虚拟显示器失败: {e}"),
        }
    }
    stop.store(true, Ordering::Relaxed);
    if let Some(port_forward) = port_forward_mux.as_ref() {
        port_forward.close_all();
    }
    writer.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
    conn.shutdown();
    if let Some(h) = producer {
        let _ = h.join();
    }
    // 推流线程已退出，收尾传入会话录制（写出索引并关闭文件）
    if let Some(recorder) = incoming_recorder {
        match recorder.stop() {
            Ok(summary) => log::info!(
                "传入会话录制结束：{} 帧，{} 个文件，耗时 {} ms，错误 {} 个",
                summary.frames,
                summary.files.len(),
                summary.duration_ms,
                summary.errors.len()
            ),
            Err(e) => log::warn!("传入会话录制收尾失败: {e}"),
        }
    }
    if let Some(h) = clip_thread {
        let _ = h.join();
    }
    if let Some(h) = privacy_monitor {
        let _ = h.join();
    }
    if let Some(h) = chat_thread {
        let _ = h.join();
    }
    if let Some(h) = switch_back_thread {
        let _ = h.join();
    }
    if let Some(h) = voice_thread {
        let _ = h.join();
    }
    if let Some(h) = cursor_thread {
        let _ = h.join();
    }
    if let Some(h) = display_list_thread {
        let _ = h.join();
    }
    if let Some(manager) = terminal_manager.as_ref() {
        let keep_alive = manager
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_persistent();
        if let Some(service_id) = terminal_service_id.as_deref() {
            finish_terminal_service(service_id, manager, keep_alive);
        } else {
            lock_mutex(manager.as_ref()).shutdown_all();
        }
    }
    if let Some(h) = terminal_thread {
        let _ = h.join();
    }
    if let Some(h) = permission_thread {
        let _ = h.join();
    }
    if let Some(h) = stuck_key_thread {
        let _ = h.join();
    }
    state.stop_voice_call();
    state.set_chat_sender(None);
    state.set_switch_back_sender(None);
    drop(voice_player);
    if let Some(h) = audio_thread {
        let _ = h.join();
    }
    // 会话结束撤下白板覆盖层（Drop 会发送清空与退出事件）
    drop(whiteboard);
    // 会话结束立即撤下隐私屏遮罩（Drop 同样会兜底关闭）
    let _ = lock_privacy(&privacy).set_enabled(false);
    drop(privacy);
    // 参照 RustDesk：仅在主控端开启“会话结束后锁定”、仍具备键鼠权限且非切换控制端时锁定被控端
    if lock_after_session_end
        && permission_enabled(&permissions_handle, PermissionKind::KeyboardMouse)
        && bye_reason != "切换控制端"
    {
        match backend.perform_system_action(SystemActionKind::Lock) {
            Ok(()) => log::info!("会话结束，已按主控端选项锁定被控端桌面"),
            Err(e) => log::warn!("会话结束锁定被控端失败: {e}"),
        }
    }
    // 保留未接收完的 .part/.meta，供下次同指纹续传
    file_rx.preserve_partial();
    drop(session_guard);
    log::info!(
        "会话结束: {peer}（{}）",
        if bye_reason.is_empty() {
            "连接已断开"
        } else {
            &bye_reason
        }
    );
}

/// 响应主控端的远端文件/目录（剪贴板批次）下载请求：校验后发 `DownloadStart`，
/// 普通文件再派生下载线程；目录条目直接由主控端在本地创建空目录，不发送数据块。
fn handle_file_pull(
    req: FilePullRequest,
    remote_batches: &Mutex<RemoteBatches>,
    writer: &Arc<Mutex<Conn>>,
    stop: &Arc<AtomicBool>,
    cancelled_downloads: &Arc<Mutex<HashSet<u32>>>,
) {
    let resolved: Result<RemoteBatchEntry, String> = if req.batch > 0 {
        let batches = lock_mutex(remote_batches);
        batches
            .batches
            .get(&req.batch)
            .and_then(|list| list.get(req.index as usize))
            .cloned()
            .ok_or_else(|| "远端剪贴板文件批次已失效".to_string())
    } else if let Some(p) = req.path.as_ref().filter(|p| !p.trim().is_empty()) {
        Ok(RemoteBatchEntry {
            path: PathBuf::from(p),
            relative_name: String::new(),
            is_dir: false,
        })
    } else {
        Err("缺少下载路径".to_string())
    };

    let entry = match resolved {
        Ok(entry) => entry,
        Err(reason) => {
            send_download_fail(writer, req.id, &reason);
            return;
        }
    };
    let meta = match fs::metadata(&entry.path) {
        Ok(meta) => meta,
        Err(e) => {
            send_download_fail(writer, req.id, &format!("无法读取远端文件: {e}"));
            return;
        }
    };
    let name = entry
        .path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "download.bin".to_string());
    if entry.is_dir {
        // 仅剪贴板批次中的目录条目允许按目录创建；按路径下载仍要求普通文件
        if req.batch == 0 {
            send_download_fail(writer, req.id, "目标不是普通文件");
            return;
        }
        if !meta.is_dir() {
            send_download_fail(writer, req.id, "目标不是目录");
            return;
        }
        let start = DownloadStart {
            id: req.id,
            ok: true,
            name,
            size: 0,
            offset: 0,
            relative_path: entry.relative_name,
            is_dir: true,
            reason: None,
        };
        if let Ok(bytes) = encode_msg(&start) {
            if let Err(e) = write_locked(writer, FrameKind::DownloadStart, &bytes) {
                log::debug!("发送目录 DownloadStart 失败: {e}");
            }
        }
        return;
    }
    if !meta.is_file() {
        send_download_fail(writer, req.id, "目标不是普通文件");
        return;
    }
    let size = meta.len();
    let offset = req.offset.min(size);
    let start = DownloadStart {
        id: req.id,
        ok: true,
        name,
        size,
        offset,
        relative_path: entry.relative_name,
        is_dir: false,
        reason: None,
    };
    match encode_msg(&start) {
        Ok(bytes) => {
            if let Err(e) = write_locked(writer, FrameKind::DownloadStart, &bytes) {
                log::debug!("发送 DownloadStart 失败: {e}");
                return;
            }
        }
        Err(_) => return,
    }
    let id = req.id;
    let path = entry.path;
    let thread_writer = Arc::clone(writer);
    let stop = Arc::clone(stop);
    let cancelled = Arc::clone(cancelled_downloads);
    let spawned = thread::Builder::new()
        .name(format!("restdesk-host-download-{id}"))
        .spawn(move || {
            download_worker(id, &path, size, offset, &thread_writer, &stop, &cancelled);
        });
    if let Err(e) = spawned {
        log::warn!("创建下载线程失败: {e}");
        send_download_fail(writer, id, "被控端无法创建下载线程");
    }
}

/// 发送下载失败响应（`DownloadStart` ok=false）。
fn send_download_fail(writer: &Mutex<Conn>, id: u32, reason: &str) {
    let msg = DownloadStart {
        id,
        ok: false,
        name: String::new(),
        size: 0,
        offset: 0,
        relative_path: String::new(),
        is_dir: false,
        reason: Some(reason.to_string()),
    };
    if let Ok(bytes) = encode_msg(&msg) {
        let _ = write_locked(writer, FrameKind::DownloadStart, &bytes);
    }
}

/// 下载工作线程：从 `offset` 开始顺序发送 `FileChunk`，完成后发 `FileDone`。
fn download_worker(
    id: u32,
    path: &Path,
    size: u64,
    offset: u64,
    writer: &Mutex<Conn>,
    stop: &AtomicBool,
    cancelled: &Mutex<HashSet<u32>>,
) {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            send_download_fail(writer, id, &format!("打开远端文件失败: {e}"));
            return;
        }
    };
    if offset > 0 {
        if let Err(e) = file.seek(SeekFrom::Start(offset)) {
            send_download_fail(writer, id, &format!("定位下载偏移失败: {e}"));
            return;
        }
    }
    if lock_mutex(cancelled).remove(&id) {
        return;
    }
    let mut buf = vec![0u8; DOWNLOAD_CHUNK];
    let mut remaining = size.saturating_sub(offset);
    while remaining > 0 && !stop.load(Ordering::Relaxed) {
        if lock_mutex(cancelled).remove(&id) {
            log::info!("下载任务 {id} 已取消");
            return;
        }
        let want = remaining.min(DOWNLOAD_CHUNK as u64) as usize;
        match file.read(&mut buf[..want]) {
            Ok(0) => {
                send_download_fail(writer, id, "远端文件在传输过程中被截断");
                return;
            }
            Ok(n) => {
                let payload = encode_file_chunk(id, &buf[..n]);
                if let Err(e) = write_locked(writer, FrameKind::FileChunk, &payload) {
                    log::debug!("下载块写入失败（连接已断开）: {e}");
                    return;
                }
                remaining -= n as u64;
            }
            Err(e) => {
                send_download_fail(writer, id, &format!("读取远端文件失败: {e}"));
                return;
            }
        }
    }
    if stop.load(Ordering::Relaxed) || lock_mutex(cancelled).remove(&id) {
        return;
    }
    if let Ok(bytes) = encode_msg(&FileDone { id }) {
        let _ = write_locked(writer, FrameKind::FileDone, &bytes);
    }
}

/// 提取终端操作针对的 terminal_id，便于在权限被收回时回发错误。
fn terminal_action_id(action: &TerminalActionMsg) -> i32 {
    match action {
        TerminalActionMsg::Open(open) => open.terminal_id,
        TerminalActionMsg::Data(data) => data.terminal_id,
        TerminalActionMsg::Resize(resize) => resize.terminal_id,
        TerminalActionMsg::Close(close) => close.terminal_id,
    }
}

/// 编码并发送一条终端响应。
fn send_terminal_response(
    writer: &Mutex<Conn>,
    response: &TerminalResponseMsg,
) -> Result<(), restdesk_protocol::ProtocolError> {
    let bytes = encode_msg(response)?;
    write_locked(writer, FrameKind::TerminalResponse, &bytes)
        .map_err(|e| restdesk_protocol::ProtocolError::Protobuf(format!("发送终端响应失败: {e}")))
}

/// 发送阻止用户输入结果回执（参照 RustDesk `BackNotification`）。
fn send_block_input_notification(
    writer: &Mutex<Conn>,
    block_input_state: BlockInputState,
    details: &str,
) {
    let msg = BackNotificationMsg {
        block_input_state,
        details: details.to_string(),
    };
    if let Ok(payload) = encode_msg(&msg) {
        let _ = write_locked(writer, FrameKind::BackNotification, &payload);
    }
}

/// 切换被控端本机输入阻止状态；串行化读循环与权限监视线程的并发请求。
fn set_host_block_input(
    backend: &Arc<dyn HostBackend>,
    active: &Mutex<bool>,
    enabled: bool,
) -> Result<(), String> {
    let mut guard = active.lock().unwrap_or_else(|e| e.into_inner());
    if *guard == enabled {
        return Ok(());
    }
    backend.set_block_input(enabled)?;
    *guard = enabled;
    Ok(())
}

/// 隐私屏监视线程：轮询遮罩状态，本机按 Ctrl+P 解除后同步给主控端。
/// 监视会话权限变化并实时推送给主控端（参照 RustDesk：被控端收回权限后主控端立即生效）。
fn permission_monitor_loop(
    permissions: &Arc<RwLock<Permissions>>,
    writer: &Mutex<Conn>,
    stop: &AtomicBool,
    initial: Permissions,
    input_sink: Option<&Arc<Mutex<Box<dyn InputSink>>>>,
    backend: &Arc<dyn HostBackend>,
    block_input_active: &Mutex<bool>,
) {
    // 基线是登录回复里已下发的权限，而不是线程启动时的当前值：
    // 用户在会话刚建立时立即收回权限也不会漏发 PermissionInfo。
    let mut last = initial;
    while !stop.load(Ordering::Relaxed) {
        sleep_interruptible(PERMISSION_POLL, stop);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let current = *permissions.read().unwrap_or_else(|e| e.into_inner());
        // 参照 RustDesk `SwitchPermission("keyboard")`：只要当前键鼠权限为关闭，就持续确保
        // 已按下的键全部释放。不能只依赖轮询到的 false 跳变，否则权限在两次轮询之间
        // 短暂开启又收回时可能漏掉释放，导致被控端卡键。
        if !current.keyboard_mouse {
            if let Some(sink) = input_sink {
                let released = lock_input(sink).release_all();
                if released > 0 {
                    log::info!("被控端收回键鼠权限，已释放 {released} 个仍按下的按键/鼠标按键");
                }
            }
        }
        // 只要当前缺少键鼠或阻止输入权限且本机输入仍处于阻止状态，就立即恢复，避免本机
        // 用户被持续锁死；同样不依赖轮询是否恰好看到权限跳变。
        let block_allowed = current.keyboard_mouse && current.block_input;
        if !block_allowed && *lock_mutex(block_input_active) {
            match set_host_block_input(backend, block_input_active, false) {
                Ok(()) => {
                    log::info!("被控端收回权限，已恢复本机用户输入");
                    send_block_input_notification(
                        writer,
                        BlockInputState::OffSucceeded,
                        "因权限被收回已恢复用户输入",
                    );
                }
                Err(e) => {
                    log::warn!("被控端收回权限后恢复本机用户输入失败: {e}");
                    send_block_input_notification(writer, BlockInputState::OffFailed, &e);
                }
            }
        }
        if current == last {
            continue;
        }
        let Ok(payload) = encode_msg(&PermissionInfoMsg {
            permissions: current,
        }) else {
            continue;
        };
        if write_locked(writer, FrameKind::PermissionInfo, &payload).is_err() {
            log::debug!("发送权限变更失败（连接已断开）");
            break;
        }
        log::info!(
            "已向主控端推送权限变更：录制={} 音频={} 剪贴板={} 文件={} 键鼠={}",
            current.recording,
            current.audio,
            current.clipboard,
            current.file_transfer,
            current.keyboard_mouse
        );
        last = current;
    }
}

fn privacy_monitor_loop(
    privacy: &Mutex<Box<dyn PrivacyShield>>,
    writer: &Mutex<Conn>,
    stop: &AtomicBool,
    client: &ActiveClient,
) {
    let mut was_on = lock_privacy(privacy).is_enabled();
    while !stop.load(Ordering::Relaxed) {
        sleep_interruptible(PRIVACY_POLL, stop);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let (on, locked) = {
            let shield = lock_privacy(privacy);
            (shield.is_enabled(), shield.input_locked())
        };
        client.set_privacy(on);
        client.set_privacy_locked(locked);
        if was_on && !on {
            log::info!("本机已解除隐私屏（Ctrl+P 或系统关闭）");
            // 显式关闭以释放遮罩/放大镜状态并恢复虚拟显示隐私屏切换的显示拓扑
            let _ = lock_privacy(privacy).set_enabled(false);
            let msg = PrivacyMsg::state(false, false, "本机已按 Ctrl+P 解除隐私屏");
            if let Ok(bytes) = encode_msg(&msg) {
                let _ = write_locked(writer, FrameKind::Privacy, &bytes);
            }
        }
        was_on = on;
    }
}

/// 拒绝认证并关闭连接。
fn reject(conn: &mut Conn, reason: AuthFail) {
    let _ = conn.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = write_msg(conn, FrameKind::AuthResult, &AuthResult::failure(reason));
    conn.shutdown();
}

/// 读取并解析一帧期望类型的 protobuf 控制消息。
fn read_msg<T: WireMessage>(conn: &mut Conn, expect: FrameKind) -> Result<T, String> {
    let (kind, payload) = conn.read_frame().map_err(|e| e.to_string())?;
    if kind != expect {
        return Err(format!("期望 {expect:?} 帧，实际收到 {kind:?}"));
    }
    decode_msg::<T>(&payload).map_err(|e| e.to_string())
}

/// 编码并写入一帧 protobuf 控制消息。
fn write_msg<T: WireMessage>(conn: &mut Conn, kind: FrameKind, msg: &T) -> Result<(), String> {
    let payload = encode_msg(msg).map_err(|e| e.to_string())?;
    conn.write_frame(kind, &payload).map_err(|e| e.to_string())
}

/// 加锁写入一帧（锁中毒时继续使用内部数据）。
fn write_locked(writer: &Mutex<Conn>, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
    w.write_frame(kind, payload)
}

/// 写入一次 `MultiClipboards` 负载：小负载单帧，大负载在同一个写锁内连续写出分块。
fn write_clipboard_locked(writer: &Mutex<Conn>, payload: &[u8], id: u32) -> io::Result<()> {
    let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
    write_clipboard_payload(&mut w, payload, id)
}

fn lock_clip(c: &Mutex<Box<dyn ClipboardAccess>>) -> MutexGuard<'_, Box<dyn ClipboardAccess>> {
    c.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_privacy(p: &Mutex<Box<dyn PrivacyShield>>) -> MutexGuard<'_, Box<dyn PrivacyShield>> {
    p.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_input(i: &Mutex<Box<dyn InputSink>>) -> MutexGuard<'_, Box<dyn InputSink>> {
    i.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_mutex<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 由设备标识生成主控端光标颜色（照搬 RustDesk `str2color` 的 Dart 哈希算法）。
fn str2color(s: &str, alpha: u8) -> u32 {
    let bytes = s.as_bytes();
    // dart code `160 << 16 + 114 << 8 + 91` results `0`。
    let mut hash: u32 = 0;
    for &byte in bytes {
        let code = byte as u32;
        hash = code.wrapping_add((hash << 5).wrapping_sub(hash));
    }

    hash %= 16777216;
    let rgb = hash & 0xFF7FFF;

    (alpha as u32) << 24 | rgb
}

/// 把主控端提交的名称清理为安全的展示名（去控制字符、限长，空则用 IP）。
fn sanitize_client_name(raw: &str, peer: SocketAddr) -> String {
    let s: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect();
    if s.is_empty() {
        peer.ip().to_string()
    } else {
        s
    }
}

/// 当前毫秒时间戳（用于 Pong 的 host_ts_ms）。
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 帧内容哈希（8 字节分块 FNV-1a），用于检测画面是否变化。
///
/// 所有字节都参与计算，任何单字节变化都会改变结果；分块处理以降低 1080p 帧的计算开销。
pub fn content_hash(data: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let v = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
        h = (h ^ v).wrapping_mul(PRIME);
    }
    for &b in chunks.remainder() {
        h = (h ^ u64::from(b)).wrapping_mul(PRIME);
    }
    h
}

/// 剪贴板文件路径列表的签名（路径与顺序共同决定），用于防回环与去重。
fn files_signature(paths: &[PathBuf]) -> u64 {
    let joined = paths
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect::<Vec<_>>()
        .join("\n");
    content_hash(joined.as_bytes())
}

/// 从 PNG 数据读取宽高（读取 IHDR 块，非法时返回 `(0, 0)`）。
fn png_dimensions(png: &[u8]) -> (u32, u32) {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if png.len() >= 24 && &png[0..8] == SIG && &png[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
        let h = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
        (w, h)
    } else {
        (0, 0)
    }
}

/// 递归收集剪贴板文件/目录条目（保留目录结构与空目录）。
#[derive(Debug, Clone)]
struct CollectedRemoteEntry {
    name: String,
    path: PathBuf,
    size: u64,
    is_dir: bool,
}

/// 递归收集被控端剪贴板文件与目录（目录条目排在子项之前，名称使用 `/` 分隔）。
fn collect_remote_files(paths: &[PathBuf]) -> Vec<CollectedRemoteEntry> {
    fn walk(dir: &Path, rel: &Path, out: &mut Vec<CollectedRemoteEntry>) {
        if out.len() >= MAX_REMOTE_FILES {
            return;
        }
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            if out.len() >= MAX_REMOTE_FILES {
                break;
            }
            let path = ent.path();
            let rel_child = rel.join(ent.file_name());
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            let rel_str = rel_child.to_string_lossy().replace('\\', "/");
            if meta.is_dir() {
                out.push(CollectedRemoteEntry {
                    name: rel_str,
                    path: path.clone(),
                    size: 0,
                    is_dir: true,
                });
                if out.len() < MAX_REMOTE_FILES {
                    walk(&path, &rel_child, out);
                }
            } else if meta.is_file() {
                out.push(CollectedRemoteEntry {
                    name: rel_str,
                    path,
                    size: meta.len(),
                    is_dir: false,
                });
            }
        }
    }

    let mut out = Vec::new();
    for p in paths {
        if out.len() >= MAX_REMOTE_FILES {
            break;
        }
        let Ok(meta) = fs::metadata(p) else { continue };
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        if meta.is_dir() {
            out.push(CollectedRemoteEntry {
                name: name.clone(),
                path: p.clone(),
                size: 0,
                is_dir: true,
            });
            if out.len() < MAX_REMOTE_FILES {
                walk(p, Path::new(&name), &mut out);
            }
        } else if meta.is_file() {
            out.push(CollectedRemoteEntry {
                name: name.replace('\\', "/"),
                path: p.clone(),
                size: meta.len(),
                is_dir: false,
            });
        }
    }
    out
}

/// 可被停止信号打断的睡眠。
/// 读取当前会话某一项权限是否开启。
pub(crate) fn permission_enabled(
    permissions: &Arc<RwLock<Permissions>>,
    kind: PermissionKind,
) -> bool {
    permissions
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(kind)
}

/// 读取当前会话某一项权限是否开启。
fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(IDLE_SLICE));
    }
}

/// 按当前显示器与隐私屏放大镜标记重建采集源并替换插槽。
///
/// 用于隐私屏抓屏排除不可用时切换到放大镜采集（或关闭隐私屏后切回普通采集）。
fn switch_capture_for_privacy(
    backend: &Arc<dyn HostBackend>,
    state: &HostState,
    slot: &Mutex<ScreenSlot>,
    magnifier: bool,
) -> Result<(), PlatformError> {
    let display_index = lock_mutex(slot).display_index;
    let options = state
        .screen_capture_options()
        .with_magnifier_privacy(magnifier);
    let new_screen: Box<dyn ScreenSource> = if display_index == ALL_DISPLAYS_INDEX {
        Box::new(backend.create_all_screens_with_options(options)?)
    } else {
        backend.create_screen_for_with_options(display_index, options)?
    };
    let mut guard = lock_mutex(slot);
    if guard.display_index != display_index {
        // 创建采集源期间显示器已被切换，丢弃本次结果，由切换逻辑负责
        return Ok(());
    }
    guard.screen = new_screen;
    guard.generation = guard.generation.wrapping_add(1);
    guard.magnifier = magnifier;
    log::info!(
        "隐私屏采集方式已切换为{}（显示器 {}）",
        if magnifier {
            "放大镜兼容模式"
        } else {
            "普通采集"
        },
        display_index
    );
    Ok(())
}

/// 让采集源与隐私屏实际状态保持一致（例如被控端本机按 Ctrl+P 退出隐私屏后恢复普通采集）。
fn reconcile_privacy_capture(
    backend: &Arc<dyn HostBackend>,
    state: &HostState,
    slot: &Mutex<ScreenSlot>,
    privacy: &Mutex<Box<dyn PrivacyShield>>,
) {
    let want_magnifier = lock_privacy(privacy).uses_magnifier_capture();
    let current_magnifier = lock_mutex(slot).magnifier;
    if want_magnifier == current_magnifier {
        return;
    }
    if let Err(e) = switch_capture_for_privacy(backend, state, slot, want_magnifier) {
        log::warn!("切换隐私屏采集方式失败（放大镜={want_magnifier}）: {e}");
    }
}

/// 远端鼠标光标同步线程：约 30ms 采集一次，仅在位置/可见性或形状变化时发送。
///
/// 位置与形状分别对应 RustDesk 的 `CursorPosition` 与 `CursorData`，
/// 形状按内容 id 去重，避免每帧重复传输位图。
/// 显示器/摄像头热插拔轮询间隔。
const DISPLAY_LIST_POLL: Duration = Duration::from_millis(1000);

/// 按会话类型统一排序显示器/摄像头列表，保证比较与下发给主控端的顺序稳定。
fn normalize_display_list(mut list: Vec<DisplayInfo>, view_camera: bool) -> Vec<DisplayInfo> {
    if view_camera {
        list.sort_by_key(|d| d.index);
    } else {
        list.sort_by_key(|d| (d.origin_x, d.origin_y, d.index));
    }
    list
}

/// 热插拔监视线程：周期性枚举显示器/摄像头，列表变化时更新共享列表并推送 `DisplayList`。
///
/// 后端返回空列表（例如回退为单显示器模式）时忽略变化，避免误清空已有列表。
fn display_list_loop(
    backend: &Arc<dyn HostBackend>,
    writer: &Mutex<Conn>,
    stop: &AtomicBool,
    displays: &Mutex<Vec<DisplayInfo>>,
    view_camera: bool,
) {
    let mut last = normalize_display_list(lock_mutex(displays).clone(), view_camera);
    while !stop.load(Ordering::Relaxed) {
        // 分片休眠以便会话结束时快速退出
        let mut slept = Duration::ZERO;
        while slept < DISPLAY_LIST_POLL && !stop.load(Ordering::Relaxed) {
            let step = Duration::from_millis(100);
            thread::sleep(step);
            slept += step;
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let current = normalize_display_list(
            if view_camera {
                backend.list_cameras()
            } else {
                backend.list_displays()
            },
            view_camera,
        );
        if current.is_empty() || current == last {
            continue;
        }
        *lock_mutex(displays) = current.clone();
        let msg = DisplayListMsg {
            displays: current.clone(),
        };
        match encode_msg(&msg) {
            Ok(bytes) => {
                if let Err(e) = write_locked(writer, FrameKind::DisplayList, &bytes) {
                    log::debug!("发送显示器列表失败（连接已断开）: {e}");
                    break;
                }
                log::info!(
                    "显示器/摄像头列表已变化，推送新列表（{} 个）",
                    current.len()
                );
                last = current;
            }
            Err(e) => log::warn!("编码显示器列表失败: {e}"),
        }
    }
}

/// 返回虚拟桌面坐标点所在显示器的序号；跳过“全部显示器”合成项，屏幕外返回 `None`。
/// 参照 RustDesk `handle_cursor_switch_display` 的矩形命中判定。
fn display_index_at_point(displays: &[DisplayInfo], x: i32, y: i32) -> Option<u32> {
    displays
        .iter()
        .find(|d| {
            d.index != ALL_DISPLAYS_INDEX
                && d.width > 0
                && d.height > 0
                && x >= d.origin_x
                && y >= d.origin_y
                && (x - d.origin_x) < d.width as i32
                && (y - d.origin_y) < d.height as i32
        })
        .map(|d| d.index)
}

/// 发送“切换到指定显示器”通知（对应 RustDesk `Misc.follow_current_display`）。
fn send_follow_current_display(writer: &Mutex<Conn>, display: u32) -> Result<(), ()> {
    let msg = FollowCurrentDisplayMsg { display };
    let bytes = encode_msg(&msg).map_err(|e| log::debug!("编码跟随显示器通知失败: {e}"))?;
    write_locked(writer, FrameKind::FollowCurrentDisplay, &bytes)
        .map_err(|e| log::debug!("发送跟随显示器通知失败（连接已断开）: {e}"))
}

/// 远端光标同步线程：持续发送光标位置与形状；当主控端开启「跟随远端光标」或
/// 「跟随远端窗口焦点」时，检测光标/前台窗口所在显示器变化并下发切换通知。
///
/// 参照 RustDesk：光标跟随由服务端在收到光标位置时判定所在显示器，窗口跟随由
/// 输入服务每 33ms 以 `GetForegroundWindow` 窗口矩形中心判定所在显示器；这里统一
/// 放入 30ms 的光标轮询线程，两个开关各自记录上次已通知的显示器避免重复发送。
fn cursor_loop(
    backend: &Arc<dyn HostBackend>,
    writer: &Mutex<Conn>,
    stop: &AtomicBool,
    displays: &Mutex<Vec<DisplayInfo>>,
    follow_remote_cursor: &AtomicBool,
    follow_remote_window: &AtomicBool,
) {
    let mut last_pos: Option<(i32, i32, bool)> = None;
    let mut last_shape_id: Option<u64> = None;
    let mut last_cursor_display: Option<u32> = None;
    let mut last_window_display: Option<u32> = None;
    while !stop.load(Ordering::Relaxed) {
        let snap = backend.cursor_snapshot();
        if let Some(snap) = &snap {
            let pos_key = (snap.x, snap.y, snap.visible);
            if last_pos != Some(pos_key) {
                let msg = CursorPositionMsg {
                    x: snap.x,
                    y: snap.y,
                    visible: snap.visible,
                };
                match encode_msg(&msg) {
                    Ok(bytes) => {
                        if let Err(e) = write_locked(writer, FrameKind::CursorPosition, &bytes) {
                            log::debug!("发送远端光标位置失败（连接已断开）: {e}");
                            break;
                        }
                        last_pos = Some(pos_key);
                    }
                    Err(e) => log::debug!("编码远端光标位置失败: {e}"),
                }
            }
            if let Some(shape) = &snap.shape
                && shape.is_valid()
            {
                let id = shape.content_id();
                if last_shape_id != Some(id) {
                    let msg = CursorDataMsg {
                        id,
                        width: shape.width,
                        height: shape.height,
                        hot_x: shape.hot_x,
                        hot_y: shape.hot_y,
                        rgba: shape.rgba.clone(),
                    };
                    if msg.is_valid() {
                        match encode_msg(&msg) {
                            Ok(bytes) => {
                                if let Err(e) = write_locked(writer, FrameKind::CursorData, &bytes)
                                {
                                    log::debug!("发送远端光标形状失败（连接已断开）: {e}");
                                    break;
                                }
                                last_shape_id = Some(id);
                            }
                            Err(e) => log::debug!("编码远端光标形状失败: {e}"),
                        }
                    } else {
                        log::debug!("忽略大小非法的远端光标形状: {id:#x}");
                    }
                }
            }
        }
        let track_cursor = follow_remote_cursor.load(Ordering::Relaxed);
        let track_window = follow_remote_window.load(Ordering::Relaxed);
        if !track_cursor {
            last_cursor_display = None;
        }
        if !track_window {
            last_window_display = None;
        }
        if track_cursor || track_window {
            let list = lock_mutex(displays);
            if track_cursor {
                let target = snap
                    .as_ref()
                    .and_then(|s| display_index_at_point(&list, s.x, s.y));
                if let Some(target) = target
                    && last_cursor_display != Some(target)
                {
                    if send_follow_current_display(writer, target).is_err() {
                        break;
                    }
                    log::info!("跟随远端光标所在显示器：{target}");
                    last_cursor_display = Some(target);
                }
            }
            if track_window {
                let target = backend
                    .focused_window_center()
                    .and_then(|(x, y)| display_index_at_point(&list, x, y));
                if let Some(target) = target
                    && last_window_display != Some(target)
                {
                    if send_follow_current_display(writer, target).is_err() {
                        break;
                    }
                    log::info!("跟随远端窗口焦点所在显示器：{target}");
                    last_window_display = Some(target);
                }
            }
        }
        thread::sleep(Duration::from_millis(30));
    }
}

/// 把平台视频编码格式映射为协议枚举。
fn video_codec_kind(codec: VideoCodec) -> VideoCodecKind {
    match codec {
        VideoCodec::Jpeg => VideoCodecKind::Jpeg,
        VideoCodec::H264 => VideoCodecKind::H264,
        VideoCodec::Hevc => VideoCodecKind::Hevc,
        VideoCodec::Vp8 => VideoCodecKind::Vp8,
        VideoCodec::Vp9 => VideoCodecKind::Vp9,
        VideoCodec::Av1 => VideoCodecKind::Av1,
    }
}

/// 把协议视频编码格式映射为平台枚举。
fn platform_video_codec(kind: VideoCodecKind) -> VideoCodec {
    match kind {
        VideoCodecKind::Jpeg => VideoCodec::Jpeg,
        VideoCodecKind::H264 => VideoCodec::H264,
        VideoCodecKind::Hevc => VideoCodec::Hevc,
        VideoCodecKind::Vp8 => VideoCodec::Vp8,
        VideoCodecKind::Vp9 => VideoCodec::Vp9,
        VideoCodecKind::Av1 => VideoCodec::Av1,
    }
}

/// 按主控端偏好顺序选择双方都支持的视频编码（硬件 H.264/H.265 优先，其次
/// 软件 AV1/VP9/VP8），无共同格式时回退 JPEG。
fn negotiate_video_codec(requested: &[VideoCodecKind]) -> VideoCodec {
    if requested.is_empty() {
        return VideoCodec::Jpeg;
    }
    let supported = supported_video_encode_codecs();
    for kind in requested {
        let codec = platform_video_codec(*kind);
        if codec != VideoCodec::Jpeg && supported.contains(&codec) {
            return codec;
        }
    }
    VideoCodec::Jpeg
}

/// 推流线程主循环（支持显示器切换、缩放、多格式硬件/软件视频编码与视频 QoS 自适应）。
fn stream_loop(
    slot: &Mutex<ScreenSlot>,
    writer: &Mutex<Conn>,
    ctl: &StreamControl,
    qos: &Mutex<QosRuntime>,
    stop: &AtomicBool,
    client: &ActiveClient,
    recorder: Option<&RecorderSwitch>,
    backend: &Arc<dyn HostBackend>,
    state: &HostState,
    privacy: &Mutex<Box<dyn PrivacyShield>>,
    view_camera: bool,
    negotiated_codec: VideoCodec,
) {
    let mut frame = ScreenFrame::default();
    let mut jpeg: Vec<u8> = Vec::with_capacity(512 * 1024);
    let mut last_hash: Option<u64> = None;
    let mut last_scale: u8 = 0;
    let mut last_gen: Option<u64> = None;
    let mut seq: u32 = 0;
    let start = Instant::now();
    let mut window_start = Instant::now();
    let mut window_frames: u32 = 0;
    let mut last_fps_cap: Option<u32> = None;
    let mut last_base_quality: Option<u8> = None;
    let mut qos_window_start = Instant::now();
    let mut qos_frames: u32 = 0;
    let mut qos_bytes: u64 = 0;
    let mut last_qos_tick = Instant::now();
    let mut last_privacy_sync = Instant::now() - Duration::from_millis(200);
    // 本次协商的视频编码器：编码/色度/分辨率变化时重建；创建/编码失败时回退 JPEG
    let mut active_codec = negotiated_codec;
    let mut active_i444 = false;
    let mut hw_encoder: Option<(u16, u16, bool, Box<dyn VideoEncoder>)> = None;
    // 视频编码器当前目标码率（kbps）：Some 表示由编码器控制码率，None 表示使用实际发送码率估算
    let mut hw_bitrate_kbps: Option<u32> = None;
    let mut hw_bitrate_dynamic_supported = true;
    let mut force_keyframe = true;
    // 最近一次创建/编码失败后已回退的编码，避免同一候选每帧反复重建；收到新偏好后清除
    let mut failed_codec: Option<VideoCodec> = None;
    let mut seen_codec_generation = ctl.codec_generation.load(Ordering::Relaxed);

    while !stop.load(Ordering::Relaxed) {
        let codec_generation = ctl.codec_generation.load(Ordering::Relaxed);
        if codec_generation != seen_codec_generation {
            seen_codec_generation = codec_generation;
            failed_codec = None;
        }
        let mut desired_codec = ctl.desired_codec();
        if Some(desired_codec) == failed_codec && desired_codec != VideoCodec::Jpeg {
            // 该编码刚创建或编码失败，不立即重试同一格式，保持 JPEG 直到用户重新选择
            desired_codec = VideoCodec::Jpeg;
        }
        let desired_i444 = ctl.prefer_i444() && desired_codec.supports_i444();
        if desired_codec != active_codec || desired_i444 != active_i444 {
            log::info!(
                "视频编码切换：{:?} {} -> {:?} {}（主控端偏好或回退请求）",
                active_codec,
                if active_i444 { "4:4:4" } else { "4:2:0" },
                desired_codec,
                if desired_i444 { "4:4:4" } else { "4:2:0" },
            );
            active_codec = desired_codec;
            active_i444 = desired_i444;
            hw_encoder = None;
            hw_bitrate_kbps = None;
            hw_bitrate_dynamic_supported = true;
            last_hash = None;
            last_scale = 0;
            force_keyframe = true;
        }
        // 0.1 隐私屏状态同步：本机 Ctrl+P 退出或放大镜降级切换后恢复对应采集源
        // 摄像头会话不涉及隐私屏，跳过采集源重建
        if !view_camera && last_privacy_sync.elapsed() >= Duration::from_millis(200) {
            last_privacy_sync = Instant::now();
            reconcile_privacy_capture(backend, state, slot, privacy);
        }
        // 0. 视频 QoS 节拍：每秒更新实际码率与编码帧数，发送 TestDelay 探针或检查探针超时。
        if last_qos_tick.elapsed() >= QOS_TICK {
            last_qos_tick = Instant::now();
            let elapsed = qos_window_start.elapsed().as_secs_f64().max(0.001);
            let bitrate_kbps = ((qos_bytes as f64 * 8.0 / 1000.0) / elapsed)
                .round()
                .min(f64::from(u32::MAX)) as u32;
            let encoded_frames = qos_frames as usize;
            qos_frames = 0;
            qos_bytes = 0;
            qos_window_start = Instant::now();
            let probe = {
                let mut runtime = lock_mutex(qos);
                // 与 RustDesk 一致：非 JPEG 编码器使用目标码率（由比例变化时更新），JPEG 使用实际估算码率
                if hw_bitrate_kbps.is_none() {
                    runtime.qos.store_bitrate(bitrate_kbps);
                }
                runtime.qos.update_display_data(QOS_DISPLAY, encoded_frames);
                if runtime.last_test_delay.is_none() {
                    let msg = TestDelayMsg {
                        time: 0,
                        from_client: false,
                        last_delay: runtime.network_delay,
                        target_bitrate: runtime.qos.bitrate(),
                    };
                    match encode_msg(&msg) {
                        Ok(bytes) => {
                            runtime.last_test_delay = Some(Instant::now());
                            Some(bytes)
                        }
                        Err(e) => {
                            log::debug!("编码延迟探针失败: {e}");
                            None
                        }
                    }
                } else if let Some(sent) = runtime.last_test_delay {
                    runtime
                        .qos
                        .user_delay_response_elapsed(QOS_VIEWER_ID, sent.elapsed().as_millis());
                    None
                } else {
                    None
                }
            };
            if let Some(bytes) = probe {
                if let Err(e) = write_locked(writer, FrameKind::TestDelay, &bytes) {
                    log::info!("发送延迟探针失败（主控端已断开）: {e}");
                    stop.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }

        let frame_start = Instant::now();
        let requested_fps = u32::from(ctl.fps.load(Ordering::Relaxed).max(1));
        let requested_quality = ctl.quality.load(Ordering::Relaxed);
        let scale = ctl.scale.load(Ordering::Relaxed).clamp(25, 100);
        // 主控端的画质/帧率设置同步给 QoS，取当前实际推流帧率、按比例映射后的 JPEG 质量与码率比例。
        let (fps, quality, ratio) = {
            let mut runtime = lock_mutex(qos);
            if last_fps_cap != Some(requested_fps) {
                runtime.qos.user_custom_fps(QOS_VIEWER_ID, requested_fps);
                runtime.qos.update_display_data(QOS_DISPLAY, 0);
                last_fps_cap = Some(requested_fps);
            }
            if last_base_quality != Some(requested_quality) {
                runtime
                    .qos
                    .user_custom_quality(QOS_VIEWER_ID, requested_quality);
                last_base_quality = Some(requested_quality);
            }
            (
                runtime.qos.fps(),
                runtime.qos.jpeg_quality(requested_quality),
                runtime.qos.ratio(),
            )
        };

        // 1. 采集（持有插槽锁只做采集，切换显示器时整体替换采集源）
        let mut capture_err: Option<String> = None;
        let slot_gen;
        let slot_display;
        {
            let mut guard = lock_mutex(slot);
            slot_gen = guard.generation;
            slot_display = guard.display_index;
            if let Err(e) = guard.screen.capture(&mut frame) {
                capture_err = Some(e.to_string());
            }
        }
        if let Some(e) = capture_err {
            log::warn!("采集屏幕失败: {e}");
            sleep_interruptible(Duration::from_millis(250), stop);
            continue;
        }
        if last_gen != Some(slot_gen) {
            // 显示器已切换：重置去重并强制发送关键帧
            last_gen = Some(slot_gen);
            last_hash = None;
            last_scale = 0;
            force_keyframe = true;
        }

        // 2. 画面未变化且缩放设置未变：跳过编码与发送（主控端依靠 Ping/Pong 保活）
        let hash = content_hash(&frame.rgb);
        if last_scale == scale && last_hash == Some(hash) {
            sleep_interruptible(Duration::from_millis(1000 / u64::from(fps)), stop);
            continue;
        }

        // 3. 可选缩小，然后按协商结果走硬件 H.264/H.265、软件 VP8/VP9/AV1 或回退软件 JPEG
        let (scaled_rgb, src_w, src_h) = if scale < 100 {
            match downscale_rgb(&frame.rgb, frame.width, frame.height, scale) {
                Ok((scaled, w, h)) => (Some(scaled), w as u16, h as u16),
                Err(e) => {
                    log::warn!("画面缩放失败: {e}");
                    sleep_interruptible(Duration::from_millis(100), stop);
                    continue;
                }
            }
        } else {
            (None, frame.width as u16, frame.height as u16)
        };
        let rgb_slice: &[u8] = scaled_rgb.as_deref().unwrap_or(&frame.rgb);
        let ts_ms = start.elapsed().as_millis() as u32;

        let mut encoded: Option<(u16, u16, VideoCodec, Vec<u8>)> = None;
        if active_codec != VideoCodec::Jpeg {
            // 硬件 MFT 与 libvpx/libaom 均要求偶数宽高，奇数尺寸向下取偶（采集/缩放通常已是偶数）
            let out_w = (src_w & !1).max(2);
            let out_h = (src_h & !1).max(2);
            let need_recreate = hw_encoder
                .as_ref()
                .map(|(w, h, i444, _)| *w != out_w || *h != out_h || *i444 != active_i444)
                .unwrap_or(true);
            if need_recreate {
                hw_encoder = None;
                hw_bitrate_dynamic_supported = true;
                // 参照 RustDesk：base_bitrate × 画质比例，硬件 H.264/H.265 再按码率区间
                // 施加倍率，软件 VP8/VP9/AV1 直接使用基准码率乘比例
                let bitrate_kbps =
                    codec_bitrate_kbps(active_codec, u32::from(out_w), u32::from(out_h), ratio)
                        .clamp(200, 20_000);
                match create_video_encoder(
                    active_codec,
                    u32::from(out_w),
                    u32::from(out_h),
                    fps,
                    bitrate_kbps,
                    active_i444,
                ) {
                    Ok(enc) => {
                        log::info!(
                            "启用{}，分辨率 {}x{}@{}fps，目标码率 {}kbps，色度 {}",
                            enc.description(),
                            out_w,
                            out_h,
                            fps,
                            bitrate_kbps,
                            if active_i444 { "4:4:4" } else { "4:2:0" }
                        );
                        hw_encoder = Some((out_w, out_h, active_i444, enc));
                        hw_bitrate_kbps = Some(bitrate_kbps);
                        lock_mutex(qos).qos.store_bitrate(bitrate_kbps);
                        force_keyframe = true;
                    }
                    Err(e) => {
                        log::warn!("创建视频编码器失败，回退 JPEG: {e}");
                        failed_codec = Some(active_codec);
                        hw_bitrate_kbps = None;
                        hw_bitrate_dynamic_supported = false;
                        active_codec = VideoCodec::Jpeg;
                        last_hash = None;
                        force_keyframe = true;
                    }
                }
            }
            if let Some((w, h, _, enc)) = hw_encoder.as_mut() {
                // 参照 RustDesk 的 check_qos：码率比例变化时运行时更新编码器码率
                // （硬件编码走 ICodecAPI，VPX 走 reconfigure，AV1 走 aom reconfigure）
                if hw_bitrate_dynamic_supported {
                    let target_kbps =
                        codec_bitrate_kbps(active_codec, u32::from(*w), u32::from(*h), ratio)
                            .clamp(200, 20_000);
                    if hw_bitrate_kbps != Some(target_kbps) {
                        match enc.set_bitrate(target_kbps) {
                            Ok(()) => {
                                log::info!("视频编码器运行时码率调整为 {target_kbps}kbps");
                                hw_bitrate_kbps = Some(target_kbps);
                                lock_mutex(qos).qos.store_bitrate(target_kbps);
                            }
                            Err(e) => {
                                // 与 RustDesk 一致：不支持运行时调整码率时忽略失败，不中断视频编码
                                log::warn!("视频编码器不支持运行时调整码率，保持初始码率: {e}");
                                hw_bitrate_dynamic_supported = false;
                                hw_bitrate_kbps = None;
                            }
                        }
                    }
                }
                match enc.encode_rgb(
                    rgb_slice,
                    u32::from(src_w),
                    u32::from(src_h),
                    ts_ms,
                    force_keyframe,
                ) {
                    Ok(data) if data.is_empty() => {
                        // 部分硬件编码器首帧只完成内部初始化，不产出码流；保持去重状态以便重试同一帧
                        sleep_interruptible(Duration::from_millis(1000 / u64::from(fps)), stop);
                        continue;
                    }
                    Ok(data) => {
                        force_keyframe = false;
                        encoded = Some((*w, *h, active_codec, data));
                    }
                    Err(e) => {
                        log::warn!("视频编码失败，回退 JPEG: {e}");
                        failed_codec = Some(active_codec);
                        hw_encoder = None;
                        hw_bitrate_kbps = None;
                        hw_bitrate_dynamic_supported = false;
                        active_codec = VideoCodec::Jpeg;
                        last_hash = None;
                        force_keyframe = true;
                    }
                }
            }
        }
        if encoded.is_none() {
            match encode_jpeg(rgb_slice, src_w, src_h, quality, &mut jpeg).map(|()| (src_w, src_h))
            {
                Ok((w, h)) => encoded = Some((w, h, VideoCodec::Jpeg, jpeg.clone())),
                Err(e) => {
                    log::warn!("JPEG 编码失败: {e}");
                    sleep_interruptible(Duration::from_millis(100), stop);
                    continue;
                }
            }
        }
        let (enc_w, enc_h, frame_codec, frame_data) = encoded.expect("编码结果已在上方填充");

        // 4. 组装并发送视频帧（开启传入会话自动录制时先写入本机录像，与 RustDesk 一致在发送前落盘）
        if let Some(rec) = recorder {
            if frame_codec == VideoCodec::Jpeg {
                rec.write_frame_data(ts_ms, enc_w, enc_h, slot_display, &frame_data);
            } else if rec.is_recording() {
                // 非 JPEG 编码帧写入 MJPEG AVI 录像前转成 JPEG，仅在录制开启时产生额外编码开销
                let mut record_jpeg = Vec::new();
                if let Err(e) = encode_jpeg(rgb_slice, src_w, src_h, 80, &mut record_jpeg) {
                    log::warn!("传入会话录像 JPEG 转码失败: {e}");
                } else {
                    rec.write_frame_data(ts_ms, src_w, src_h, slot_display, &record_jpeg);
                }
            }
        }
        seq = seq.wrapping_add(1);
        let payload = encode_video_payload(
            video_codec_kind(frame_codec),
            seq,
            ts_ms,
            enc_w,
            enc_h,
            &frame_data,
        );
        if let Err(e) = write_locked(writer, FrameKind::VideoFrame, &payload) {
            log::info!("推流写入失败（主控端已断开）: {e}");
            stop.store(true, Ordering::Relaxed);
            break;
        }
        last_hash = Some(hash);
        last_scale = scale;
        client.frames.fetch_add(1, Ordering::Relaxed);
        client
            .bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        qos_frames = qos_frames.saturating_add(1);
        qos_bytes = qos_bytes.saturating_add(payload.len() as u64);

        // 5. 每秒统计一次实时帧率
        window_frames += 1;
        let elapsed = window_start.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let fps_now = f64::from(window_frames) / elapsed.as_secs_f64();
            client
                .fps_x10
                .store((fps_now * 10.0).round() as u32, Ordering::Relaxed);
            window_start = Instant::now();
            window_frames = 0;
        }

        // 6. 帧间隔控制（扣除本帧处理耗时）
        let interval = Duration::from_millis(1000 / u64::from(fps));
        if let Some(rest) = interval.checked_sub(frame_start.elapsed()) {
            sleep_interruptible(rest, stop);
        }
    }
    log::debug!("推流线程已退出");
}

/// 根据剪贴板快照构造 MultiClipboards 条目（文本/RTF/HTML/图片/SVG/Excel XML 同时携带）。
fn build_multi_entries(
    text: Option<&str>,
    html: Option<&str>,
    rtf: Option<&str>,
    svg: Option<&str>,
    excel_xml: Option<&str>,
    image_png: Option<&[u8]>,
) -> Vec<ClipboardEntry> {
    let mut entries = Vec::new();
    if let Some(text) = text.filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::text(ClipboardFormat::Text, text));
    }
    if let Some(rtf) = rtf.filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::text(ClipboardFormat::Rtf, rtf));
    }
    if let Some(html) = html.filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::text(ClipboardFormat::Html, html));
    }
    if let Some(png) = image_png.filter(|p| !p.is_empty()) {
        let (w, h) = png_dimensions(png);
        entries.push(ClipboardEntry::png(png.to_vec(), w, h));
    }
    if let Some(svg) = svg.filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::text(ClipboardFormat::ImageSvg, svg));
    }
    if let Some(xml) = excel_xml.filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::bytes(
            ClipboardFormat::Special,
            xml.as_bytes().to_vec(),
            CLIPBOARD_FORMAT_EXCEL_XML,
        ));
    }
    entries
}

/// 计算整组多格式剪贴板条目的指纹，用于避免重复推送与防回环。
fn multi_signature(entries: &[ClipboardEntry]) -> u64 {
    let mut data = Vec::new();
    for entry in entries {
        let tag: u8 = match entry.format {
            ClipboardFormat::Text => 0,
            ClipboardFormat::Rtf => 1,
            ClipboardFormat::Html => 2,
            ClipboardFormat::ImageRgba => 3,
            ClipboardFormat::ImagePng => 4,
            ClipboardFormat::ImageSvg => 5,
            ClipboardFormat::Special => 6,
        };
        data.push(tag);
        data.extend_from_slice(&(entry.width as u64).to_be_bytes());
        data.extend_from_slice(&(entry.height as u64).to_be_bytes());
        data.extend_from_slice(&(entry.special_name.len() as u64).to_be_bytes());
        data.extend_from_slice(entry.special_name.as_bytes());
        data.extend_from_slice(&(entry.content.len() as u64).to_be_bytes());
        data.extend_from_slice(&entry.content);
    }
    content_hash(&data)
}

/// 把主控端同步来的多格式剪贴板一次性写入本机剪贴板，并登记防回环状态。
fn apply_remote_clipboard_multi(
    clipboard: &Mutex<Box<dyn ClipboardAccess>>,
    msg: MultiClipboardsMsg,
    last_files_sig: &Mutex<Option<u64>>,
    last_multi: &Mutex<Option<u64>>,
    remote_batches: &Mutex<RemoteBatches>,
) {
    let decoded = match msg.decoded() {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!("忽略非法或损坏的多格式剪贴板消息: {e}");
            return;
        }
    };
    let mut text: Option<String> = None;
    let mut html: Option<String> = None;
    let mut rtf: Option<String> = None;
    let mut svg: Option<String> = None;
    let mut excel_xml: Option<String> = None;
    let mut png: Option<Vec<u8>> = None;
    for entry in decoded {
        match entry.format {
            ClipboardFormat::Text => text = String::from_utf8(entry.content).ok(),
            ClipboardFormat::Html => html = String::from_utf8(entry.content).ok(),
            ClipboardFormat::Rtf => rtf = String::from_utf8(entry.content).ok(),
            ClipboardFormat::ImageSvg => svg = String::from_utf8(entry.content).ok(),
            ClipboardFormat::ImagePng => png = Some(entry.content),
            ClipboardFormat::ImageRgba => {
                // 同时携带 PNG 时优先无损 PNG，RGBA 仅作兜底
                if png.is_none() {
                    png = rgba_to_png(&entry.content, entry.width, entry.height);
                }
            }
            ClipboardFormat::Special => {
                if entry.special_name == CLIPBOARD_FORMAT_EXCEL_XML {
                    excel_xml = String::from_utf8(entry.content).ok();
                }
            }
        }
    }
    let entries = build_multi_entries(
        text.as_deref(),
        html.as_deref(),
        rtf.as_deref(),
        svg.as_deref(),
        excel_xml.as_deref(),
        png.as_deref(),
    );
    if entries.is_empty() {
        log::warn!("多格式剪贴板消息不含可识别的格式，已忽略");
        return;
    }
    let ok = lock_clip(clipboard).set_multi(
        text.as_deref(),
        html.as_deref(),
        rtf.as_deref(),
        svg.as_deref(),
        excel_xml.as_deref(),
        png.as_deref(),
    );
    if ok {
        let sig = multi_signature(&entries);
        *lock_mutex(last_multi) = Some(sig);
        *lock_mutex(last_files_sig) = None;
        lock_mutex(remote_batches).clear();
        log::debug!("已写入远端多格式剪贴板（{} 种格式）", entries.len());
    } else {
        log::warn!("写入多格式剪贴板失败");
    }
}

/// 剪贴板同步线程：轮询本机剪贴板，按“文件 > 多格式内容”优先推送变化。
#[allow(clippy::too_many_arguments)]
fn clipboard_loop(
    clipboard: &Mutex<Box<dyn ClipboardAccess>>,
    writer: &Mutex<Conn>,
    initial_seq: u32,
    last_files_sig: &Mutex<Option<u64>>,
    last_multi: &Mutex<Option<u64>>,
    remote_batches: &Mutex<RemoteBatches>,
    permissions: &Arc<RwLock<Permissions>>,
    stop: &AtomicBool,
) {
    let mut last_seq = initial_seq;
    let mut next_clipboard_id = 0u32;
    while !stop.load(Ordering::Relaxed) {
        sleep_interruptible(CLIPBOARD_POLL, stop);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if !permission_enabled(permissions, PermissionKind::Clipboard) {
            continue;
        }
        let (files, image_png, html, rtf, text, svg, excel_xml) = {
            let mut cb = lock_clip(clipboard);
            let seq = cb.sequence_number();
            if seq == last_seq {
                continue;
            }
            last_seq = seq;
            (
                cb.get_files(),
                cb.get_image_png(),
                cb.get_html(),
                cb.get_rtf(),
                cb.get_text(),
                cb.get_svg(),
                cb.get_excel_xml(),
            )
        };

        // 1. 文件优先
        if !files.is_empty() {
            let sig = files_signature(&files);
            if lock_mutex(last_files_sig).as_ref() == Some(&sig) {
                continue;
            }
            let collected = collect_remote_files(&files);
            if collected.is_empty() {
                *lock_mutex(last_files_sig) = Some(sig);
                continue;
            }
            let mut entries = Vec::with_capacity(collected.len());
            let mut batch_entries = Vec::with_capacity(collected.len());
            for item in collected {
                entries.push(RemoteFileEntry {
                    name: item.name.clone(),
                    size: item.size,
                    is_dir: item.is_dir,
                });
                batch_entries.push(RemoteBatchEntry {
                    path: item.path,
                    relative_name: item.name,
                    is_dir: item.is_dir,
                });
            }
            let batch = lock_mutex(remote_batches).register(batch_entries);
            let msg = RemoteClipboardFiles {
                batch,
                files: entries,
            };
            let Ok(payload) = encode_msg(&msg) else {
                continue;
            };
            match write_locked(writer, FrameKind::ClipboardRemoteFiles, &payload) {
                Ok(()) => {
                    *lock_mutex(last_files_sig) = Some(sig);
                    *lock_mutex(last_multi) = None;
                }
                Err(e) => {
                    log::debug!("推送远端剪贴板文件列表失败（连接已断开）: {e}");
                    break;
                }
            }
            continue;
        }

        // 2. 其余全部格式打包为一条 MultiClipboards 同时同步（文本/RTF/HTML/图片/SVG/Excel XML）
        let multi_entries = build_multi_entries(
            text.as_deref(),
            html.as_deref(),
            rtf.as_deref(),
            svg.as_deref(),
            excel_xml.as_deref(),
            image_png.as_deref(),
        );
        if multi_entries.is_empty() {
            continue;
        }
        let sig = multi_signature(&multi_entries);
        if *lock_mutex(last_multi) == Some(sig) {
            continue;
        }
        let multi = MultiClipboardsMsg {
            clipboards: multi_entries,
        };
        let Ok(payload) = encode_msg(&multi) else {
            continue;
        };
        next_clipboard_id = next_clipboard_id.wrapping_add(1);
        if next_clipboard_id == 0 {
            next_clipboard_id = 1;
        }
        match write_clipboard_locked(writer, &payload, next_clipboard_id) {
            Ok(()) => {
                *lock_mutex(last_multi) = Some(sig);
                *lock_mutex(last_files_sig) = None;
                lock_mutex(remote_batches).clear();
            }
            Err(e) => {
                log::debug!("推送多格式剪贴板失败（连接已断开）: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 会话_qos_首秒保持初始帧率且关闭自适应码率后不进入可变码率状态() {
        let runtime = QosRuntime::new(true, 30, 80);
        assert!(runtime.qos.abr());
        assert!(runtime.qos.in_vbr_state());
        assert_eq!(runtime.qos.fps(), 15, "新会话首秒保持 INIT_FPS");
        assert_eq!(runtime.qos.jpeg_quality(80), 80);

        let runtime = QosRuntime::new(false, 30, 80);
        assert!(!runtime.qos.abr());
        assert!(!runtime.qos.in_vbr_state());
        assert_eq!(runtime.qos.fps(), 15);

        // 自定义帧率上限低于初始帧率时直接按上限推流
        let runtime = QosRuntime::new(true, 5, 70);
        assert_eq!(runtime.qos.fps(), 5);
        assert_eq!(runtime.qos.jpeg_quality(70), 70);
    }

    #[test]
    fn 内容哈希对数据变化敏感() {
        let a = vec![1u8; 4096];
        let mut b = a.clone();
        assert_eq!(content_hash(&a), content_hash(&b));
        // 任意单字节变化都会改变哈希
        b[0] = 2;
        assert_ne!(content_hash(&a), content_hash(&b));
        b = a.clone();
        b[4095] = 9;
        assert_ne!(content_hash(&a), content_hash(&b));
        // 非 8 字节对齐的长度
        assert_ne!(content_hash(&[1, 2, 3]), content_hash(&[1, 2, 4]));
        assert_eq!(content_hash(&[]), content_hash(&[]));
        assert_ne!(content_hash(&[]), content_hash(&[0]));
        // 尾部余数字节参与计算
        let x = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
        let mut y = x;
        y[8] = 10;
        assert_ne!(content_hash(&x), content_hash(&y));
    }

    #[test]
    fn 客户端名称清理规则() {
        let peer: SocketAddr = "192.168.1.8:5000".parse().unwrap();
        assert_eq!(sanitize_client_name("  Alice PC  ", peer), "Alice PC");
        assert_eq!(sanitize_client_name("", peer), "192.168.1.8");
        assert_eq!(sanitize_client_name("   \n\t ", peer), "192.168.1.8");
        assert_eq!(sanitize_client_name("a\u{0007}b", peer), "ab");
        let long = "x".repeat(100);
        assert_eq!(sanitize_client_name(&long, peer).len(), 48);
    }

    #[test]
    fn 光标颜色哈希与_rustdesk_str2color_一致() {
        assert_eq!(str2color("", 0xff), 0xff000000);
        // Dart 哈希：97 -> 98 + 97*31 = 3105 -> 99 + 3105*31 = 96354 = 0x17862
        assert_eq!(str2color("abc", 0xff), 0xff017862);
        assert_eq!(str2color("abc", 0x80), 0x80017862);
    }

    #[test]
    fn 毫秒时间戳可用() {
        let t = now_ms();
        assert!(t > 1_700_000_000_000, "系统时间异常: {t}");
    }

    #[test]
    fn 可打断睡眠及时响应停止信号() {
        let stop = AtomicBool::new(true);
        let start = Instant::now();
        sleep_interruptible(Duration::from_secs(5), &stop);
        assert!(start.elapsed() < Duration::from_millis(200));

        let stop = AtomicBool::new(false);
        let start = Instant::now();
        sleep_interruptible(Duration::from_millis(60), &stop);
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(55),
            "睡眠时间不足: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(500));
    }

    #[test]
    fn 推流控制参数夹紧() {
        let c = StreamControl::new(0, 0, Vec::new(), false);
        assert_eq!(c.fps.load(Ordering::Relaxed), 1);
        assert_eq!(c.quality.load(Ordering::Relaxed), 10);
        assert_eq!(c.scale.load(Ordering::Relaxed), 100);
        let c = StreamControl::new(200, 255, Vec::new(), false);
        assert_eq!(c.fps.load(Ordering::Relaxed), 60);
        assert_eq!(c.quality.load(Ordering::Relaxed), 95);
        c.apply(&QualityMsg::new(30, 85, 50));
        assert_eq!(c.fps.load(Ordering::Relaxed), 30);
        assert_eq!(c.quality.load(Ordering::Relaxed), 85);
        assert_eq!(c.scale.load(Ordering::Relaxed), 50);
        // 非法值被 sanitized 夹紧
        c.apply(&QualityMsg::new(0, 0, 0));
        assert_eq!(c.fps.load(Ordering::Relaxed), 1);
        assert_eq!(c.quality.load(Ordering::Relaxed), 10);
        assert_eq!(c.scale.load(Ordering::Relaxed), 100);
    }

    #[test]
    fn 推流控制在会话内应用视频编码偏好并清除回退状态() {
        let c = StreamControl::new(30, 75, vec![VideoCodecKind::Vp8], false);
        assert_eq!(c.desired_codec(), VideoCodec::Vp8);
        assert!(!c.prefer_i444());
        assert_eq!(c.codec_generation.load(Ordering::Relaxed), 0);

        c.apply_video_codecs(vec![VideoCodecKind::Vp9, VideoCodecKind::Vp8], true);
        assert_eq!(c.desired_codec(), VideoCodec::Vp9);
        assert!(c.prefer_i444());
        assert_eq!(c.codec_generation.load(Ordering::Relaxed), 1);

        // 4:4:4 仅对 VP9/AV1 生效：切到 VP8 后请求仍被记录，但推流线程不会启用 4:4:4
        c.apply_video_codecs(vec![VideoCodecKind::Vp8], true);
        assert!(c.prefer_i444());
        assert!(!c.desired_codec().supports_i444());

        // 主控端解码失败回退 JPEG 后，新的偏好请求应清除回退状态并尝试新编码
        c.force_jpeg.store(true, Ordering::Relaxed);
        assert_eq!(c.desired_codec(), VideoCodec::Jpeg);
        c.apply_video_codecs(vec![VideoCodecKind::Vp8], false);
        assert!(!c.force_jpeg.load(Ordering::Relaxed));
        assert_eq!(c.desired_codec(), VideoCodec::Vp8);
        assert_eq!(c.codec_generation.load(Ordering::Relaxed), 3);

        // 空候选列表表示回退 JPEG
        c.apply_video_codecs(Vec::new(), false);
        assert_eq!(c.desired_codec(), VideoCodec::Jpeg);
        assert_eq!(c.codec_generation.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn 读取_png_宽高() {
        // 最小 PNG 签名 + IHDR 块头
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&[0, 0, 0, 13]);
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1920u32.to_be_bytes());
        png.extend_from_slice(&1080u32.to_be_bytes());
        assert_eq!(png_dimensions(&png), (1920, 1080));
        assert_eq!(png_dimensions(b"not png"), (0, 0));
        assert_eq!(png_dimensions(&png[..20]), (0, 0));
    }

    #[test]
    fn 远端剪贴板批次登记与清理() {
        let mut b = RemoteBatches::default();
        assert_eq!(b.next_batch, 0);
        let entry = |name: &str| RemoteBatchEntry {
            path: PathBuf::from(name),
            relative_name: name.to_string(),
            is_dir: false,
        };
        let b1 = b.register(vec![entry("a.txt")]);
        assert_eq!(b1, 1);
        let b2 = b.register(vec![entry("b.txt")]);
        assert_eq!(b2, 2);
        assert!(b.batches.contains_key(&1));
        assert!(b.batches.contains_key(&2));
        for _ in 0..MAX_REMOTE_BATCHES + 3 {
            b.register(vec![entry("c.txt")]);
        }
        assert!(b.batches.len() <= MAX_REMOTE_BATCHES);
        assert!(!b.batches.contains_key(&1), "旧批次应被淘汰");
        b.clear();
        assert!(b.batches.is_empty());
    }

    #[test]
    fn 剪贴板文件签名区分路径与顺序() {
        let a = vec![PathBuf::from(r"C:\tmp\a.txt")];
        let b = vec![PathBuf::from(r"C:\tmp\b.txt")];
        let ab = vec![
            PathBuf::from(r"C:\tmp\a.txt"),
            PathBuf::from(r"C:\tmp\b.txt"),
        ];
        let ba = vec![
            PathBuf::from(r"C:\tmp\b.txt"),
            PathBuf::from(r"C:\tmp\a.txt"),
        ];
        assert_eq!(files_signature(&a), files_signature(&a));
        assert_ne!(files_signature(&a), files_signature(&b));
        assert_ne!(files_signature(&ab), files_signature(&ba));
    }

    #[test]
    fn 递归收集剪贴板文件保持目录结构与上限() {
        let dir = std::env::temp_dir().join(format!("restdesk-collect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sub = dir.join("folder").join("sub");
        let empty = dir.join("folder").join("empty");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&empty).unwrap();
        fs::write(dir.join("folder").join("a.txt"), b"1").unwrap();
        fs::write(sub.join("b.txt"), b"22").unwrap();
        fs::write(dir.join("top.bin"), b"333").unwrap();

        let list = collect_remote_files(&[
            dir.join("folder"),
            dir.join("top.bin"),
            dir.join("missing.txt"),
        ]);
        let names: Vec<_> = list.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "folder",
                "folder/a.txt",
                "folder/empty",
                "folder/sub",
                "folder/sub/b.txt",
                "top.bin"
            ]
        );
        let sizes: Vec<u64> = list.iter().map(|e| e.size).collect();
        assert_eq!(sizes, vec![0, 1, 0, 0, 2, 3]);
        let is_dir: Vec<bool> = list.iter().map(|e| e.is_dir).collect();
        assert_eq!(is_dir, vec![true, false, true, true, false, false]);
        assert_eq!(list[1].path, dir.join("folder").join("a.txt"));
        assert_eq!(list[3].path, dir.join("folder").join("sub"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn 隐私屏报告辅助结构字段一致() {
        let r = restdesk_platform::PrivacyReport {
            enabled: true,
            input_locked: true,
            message: "ok".into(),
        };
        assert!(r.enabled && r.input_locked);
        assert_eq!(r.message, "ok");
    }

    #[test]
    fn 视频编码协商按主控端偏好并回退jpeg() {
        assert_eq!(negotiate_video_codec(&[]), VideoCodec::Jpeg);
        assert_eq!(
            negotiate_video_codec(&[VideoCodecKind::Jpeg]),
            VideoCodec::Jpeg
        );
        let supported = supported_video_encode_codecs();
        for kind in [
            VideoCodecKind::H264,
            VideoCodecKind::Hevc,
            VideoCodecKind::Vp8,
            VideoCodecKind::Vp9,
            VideoCodecKind::Av1,
        ] {
            let codec = platform_video_codec(kind);
            let chosen = negotiate_video_codec(&[kind]);
            if supported.contains(&codec) {
                assert_eq!(chosen, codec, "本机支持 {kind:?} 时应协商为该格式");
                assert_eq!(video_codec_kind(chosen), kind);
            } else {
                assert_eq!(
                    chosen,
                    VideoCodec::Jpeg,
                    "本机不支持 {kind:?} 时应回退 JPEG"
                );
            }
        }
        // 软件编码格式必须可用；优先按主控端列出的顺序选择
        for kind in [
            VideoCodecKind::Vp8,
            VideoCodecKind::Vp9,
            VideoCodecKind::Av1,
        ] {
            assert_eq!(negotiate_video_codec(&[kind]), platform_video_codec(kind));
        }
        assert_eq!(
            negotiate_video_codec(&[
                VideoCodecKind::Av1,
                VideoCodecKind::Vp9,
                VideoCodecKind::Vp8
            ]),
            VideoCodec::Av1
        );
        assert_eq!(
            negotiate_video_codec(&[
                VideoCodecKind::Vp8,
                VideoCodecKind::Vp9,
                VideoCodecKind::Av1
            ]),
            VideoCodec::Vp8
        );
        if supported.contains(&VideoCodec::H264) && supported.contains(&VideoCodec::Hevc) {
            assert_eq!(
                negotiate_video_codec(&[VideoCodecKind::Hevc, VideoCodecKind::H264]),
                VideoCodec::Hevc
            );
            assert_eq!(
                negotiate_video_codec(&[VideoCodecKind::H264, VideoCodecKind::Hevc]),
                VideoCodec::H264
            );
        }
    }

    #[test]
    fn 跟随显示器按虚拟桌面坐标命中屏幕矩形() {
        let displays = vec![
            DisplayInfo {
                index: ALL_DISPLAYS_INDEX,
                name: "全部显示器".to_string(),
                width: 4480,
                height: 1440,
                origin_x: -1280,
                origin_y: 0,
                primary: false,
            },
            DisplayInfo {
                index: 0,
                name: "主显示器".to_string(),
                width: 1920,
                height: 1080,
                origin_x: 0,
                origin_y: 0,
                primary: true,
            },
            DisplayInfo {
                index: 1,
                name: "左侧副屏".to_string(),
                width: 1280,
                height: 1024,
                origin_x: -1280,
                origin_y: 0,
                primary: false,
            },
            DisplayInfo {
                index: 2,
                name: "下方副屏".to_string(),
                width: 2560,
                height: 360,
                origin_x: 0,
                origin_y: 1080,
                primary: false,
            },
        ];
        assert_eq!(display_index_at_point(&displays, 0, 0), Some(0));
        assert_eq!(display_index_at_point(&displays, 1919, 1079), Some(0));
        assert_eq!(display_index_at_point(&displays, 1920, 1079), None);
        assert_eq!(display_index_at_point(&displays, -1280, 0), Some(1));
        assert_eq!(display_index_at_point(&displays, -1, 1023), Some(1));
        assert_eq!(display_index_at_point(&displays, -1, 1080), None);
        assert_eq!(display_index_at_point(&displays, 100, 1080), Some(2));
        assert_eq!(display_index_at_point(&displays, 100, 1440), None);
        assert_eq!(display_index_at_point(&displays, -1280, 1080), None);
        assert_eq!(display_index_at_point(&[], 0, 0), None);
    }
}
