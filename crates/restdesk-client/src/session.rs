//! 主控端会话：连接被控设备、完成挑战响应认证与传输加密协商、后台线程接收屏幕帧与控制消息，
//! 并提供键鼠输入、多格式剪贴板、文件剪贴板、多显示器切换、画质调整、隐私屏开关、
//! 文件上传（含目录与断点续传）和远端文件下载的接口。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use restdesk_platform::audio_codec::VoiceCaptureHandle;
use restdesk_platform::{
    VideoChroma, VideoCodec, VideoDecoder, create_video_decoder, supported_video_decode_codecs,
};
use restdesk_protocol::EncryptionMode;
use restdesk_protocol::auth::{compute_hmac_hex, random_hex};
use restdesk_protocol::clipboard::ClipboardChunkReassembler;
use restdesk_protocol::crypto::{
    EphemeralKeypair, HandshakeTranscript, HostIdentity, decode_hex32, derive_session_keys,
    handshake_transcript, negotiate_encryption,
};
use restdesk_protocol::filename::MAX_RELATIVE_DEPTH;
use restdesk_protocol::filename::{sanitize_file_name, sanitize_relative_path, unique_path};
use restdesk_protocol::frame::{FrameKind, PROTOCOL_VERSION};

use crate::recording::{RecorderSwitch, RecordingDirection, RecordingSummary};
use restdesk_protocol::message::{
    ALL_DISPLAYS_INDEX, ApprovalMode, AudioControlMsg, AudioFormatMsg, AuthFail, AuthRequest,
    AuthResult, BackNotificationMsg, BlockInputState, ByeMsg, CLIPBOARD_FORMAT_EXCEL_XML,
    Challenge, ChatMsg, ClipboardEntry, ClipboardFormat, CloseTerminal, ConnType, CursorDataMsg,
    CursorPositionMsg, DirOp, DirRequest, DirResponse, DisplayInfo, DisplayListMsg, DisplayMsg,
    DownloadStart, FileAccept, FileCancel, FileDone, FileOffer, FilePullRequest, FileResult,
    FollowCurrentDisplayMsg, InputEvent, MAX_AUDIO_FRAME_DATA, MAX_FILE_CHUNK_DATA,
    MultiClipboardsMsg, OpenTerminal, OwnedVideoFrame, PermissionInfoMsg, Permissions, PingMsg,
    PongMsg, PortForwardChannel, PrivacyMode, PrivacyMsg, QualityMsg, RemoteClipboardFiles,
    RemoteFileEntry, ResizeTerminal, SelectedSidMsg, SessionInfo, SessionOptionMsg, SwitchSidesMsg,
    SystemActionKind, SystemActionMsg, TerminalActionMsg, TerminalData, TerminalResponseMsg,
    TestDelayMsg, TrustGrant, VideoCodecKind, VideoCodecPreference, VideoCodecUpdateMsg,
    VirtualDisplayMsg, VoiceCallRequestMsg, VoiceCallResponseMsg, compress_terminal_data,
    decode_file_chunk, decode_msg, decode_video_payload, decompress_terminal_data,
    encode_file_chunk, encode_msg, is_valid_switch_uuid,
};
use restdesk_transport::{Conn, write_clipboard_payload};

use crate::port_forward::PortForwardClient;

/// 心跳探测间隔（读取超时即触发一次 Ping）。
pub const PING_INTERVAL: Duration = Duration::from_secs(2);
/// 独立文件管理器单次等待被控端响应的超时时间。
pub const DIR_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 超过该时长未收到被控端任何数据（帧/心跳应答/剪贴板）则判定连接断开。
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(12);
/// 握手阶段读超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
/// 点击同意模式下等待被控端操作者审批的读超时（略长于被控端 60 秒审批超时）。
const APPROVAL_WAIT_TIMEOUT: Duration = Duration::from_secs(65);
/// 会话期间写超时。
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// 默认 TCP 连接超时。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// 发送文件时每个数据块的大小（不超过协议单块上限）。
/// 文件块大小（与协议层 RustDesk 风格 128 KiB 分块一致）。
pub const FILE_CHUNK_SIZE: usize = restdesk_protocol::FILE_CHUNK_SIZE;
/// 文件发送过程中每累计发送这么多字节上报一次进度。
const FILE_PROGRESS_STEP: u64 = 256 * 1024;
/// 等待被控端响应 FileOffer 的超时。
const FILE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
/// 等待被控端返回 FileResult / DownloadStart 的超时。
const FILE_RESULT_TIMEOUT: Duration = Duration::from_secs(120);
/// 下载过程中等待下一个数据块的最长时间。
const DOWNLOAD_STREAM_TIMEOUT: Duration = Duration::from_secs(30);
/// 一次发送任务最多展开的文件/目录条目数。
const MAX_SEND_JOBS: usize = 5000;

/// 把平台视频编码格式映射为协议枚举。
fn platform_codec_to_kind(codec: VideoCodec) -> VideoCodecKind {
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
fn kind_to_platform_codec(kind: VideoCodecKind) -> VideoCodec {
    match kind {
        VideoCodecKind::Jpeg => VideoCodec::Jpeg,
        VideoCodecKind::H264 => VideoCodec::H264,
        VideoCodecKind::Hevc => VideoCodec::Hevc,
        VideoCodecKind::Vp8 => VideoCodec::Vp8,
        VideoCodecKind::Vp9 => VideoCodec::Vp9,
        VideoCodecKind::Av1 => VideoCodec::Av1,
    }
}

/// 主控端读线程持有的视频解码器（同一时刻只服务一个码流；尺寸或格式变化时重建）。
struct VideoDecoderSlot {
    kind: VideoCodecKind,
    width: u16,
    height: u16,
    decoder: Box<dyn VideoDecoder>,
}

/// 会话内视频编解码运行时状态（主控端界面与读线程共享）。
///
/// 会话中切换编解码器时（对应 RustDesk 的 `codec-preference` 会话内调整），
/// `advertised` 是本次请求的新候选列表，`allowed` 在切换过渡期同时保留旧编码，
/// 避免已进入 TCP 缓冲的旧格式帧被误判为异常帧并触发永久回退 JPEG。
#[derive(Debug)]
struct VideoCodecRuntime {
    /// 是否在本会话启用了视频编解码协商（关闭时始终 JPEG）
    enabled: bool,
    /// 是否允许硬件 H.264/H.265（来自连接参数，会话内切换偏好时沿用）
    hardware_codec_enabled: bool,
    /// 当前主控端编解码器偏好
    preference: VideoCodecPreference,
    /// 是否启用 4:4:4 真彩色（对应 RustDesk `i444` 选项，仅 VP9/AV1 生效）
    prefer_i444: bool,
    /// 最近一次请求通告的候选编码列表（按主控端优先级）
    advertised: Vec<VideoCodecKind>,
    /// 当前允许接收的非 JPEG 编码（过渡期包含旧编码）
    allowed: Vec<VideoCodecKind>,
    /// 当前实际生效的编码
    active: VideoCodecKind,
    /// 偏好更新代数，用于读线程重置解码失败回退标记
    generation: u64,
}

impl VideoCodecRuntime {
    fn new(
        enabled: bool,
        hardware_codec_enabled: bool,
        preference: VideoCodecPreference,
        prefer_i444: bool,
        advertised: Vec<VideoCodecKind>,
        active: VideoCodecKind,
    ) -> Self {
        Self {
            enabled,
            hardware_codec_enabled,
            preference,
            prefer_i444: prefer_i444 && enabled,
            allowed: advertised.clone(),
            advertised,
            active,
            generation: 0,
        }
    }

    /// 判断应接受哪些非 JPEG 编码（当前生效编码 + 已通告候选）。
    fn accepts(&self, codec: VideoCodecKind) -> bool {
        codec == VideoCodecKind::Jpeg || codec == self.active || self.allowed.contains(&codec)
    }

    /// 处理一个已接受的帧编码；返回 `true` 表示实际生效编码发生变化。
    fn on_frame_codec(&mut self, codec: VideoCodecKind) -> bool {
        if codec == self.active {
            return false;
        }
        self.active = codec;
        // 已收到新编码（或 JPEG 回退）帧，结束切换过渡期，仅保留本次通告的候选
        self.allowed = self.advertised.clone();
        true
    }
}

/// 把收到的视频帧还原为待展示帧：JPEG 直接透传，H.264/H.265 走硬件解码，
/// VP8/VP9/AV1 走软件解码并回填 RGB。
fn decode_incoming_frame(
    frame: restdesk_protocol::VideoFrameData<'_>,
    slot: &mut Option<VideoDecoderSlot>,
) -> Result<Option<OwnedVideoFrame>, String> {
    if frame.codec == VideoCodecKind::Jpeg {
        return Ok(Some(frame.to_owned_frame()));
    }
    let need_new = slot
        .as_ref()
        .map(|s| s.kind != frame.codec || s.width != frame.width || s.height != frame.height)
        .unwrap_or(true);
    if need_new {
        *slot = None;
        let codec = kind_to_platform_codec(frame.codec);
        let decoder = create_video_decoder(codec, frame.width, frame.height)?;
        log::info!(
            "主控端启用{}，分辨率 {}x{}",
            decoder.description(),
            frame.width,
            frame.height
        );
        *slot = Some(VideoDecoderSlot {
            kind: frame.codec,
            width: frame.width,
            height: frame.height,
            decoder,
        });
    }
    let decoded = slot.as_mut().expect("解码器已在上方创建").decoder.decode(
        frame.data,
        frame.width,
        frame.height,
    )?;
    let Some(decoded) = decoded else {
        // 硬件解码器首帧可能只缓存参数集，等待后续帧再输出
        return Ok(None);
    };
    let expected = usize::from(frame.width) * usize::from(frame.height) * 3;
    if decoded.rgb.len() != expected {
        return Err(format!(
            "视频解码输出尺寸异常：{}x{} 输出 {} 字节，期望 {} 字节",
            decoded.width,
            decoded.height,
            decoded.rgb.len(),
            expected
        ));
    }
    let mut owned = frame.to_owned_frame();
    owned.width = decoded.width as u16;
    owned.height = decoded.height as u16;
    owned.rgb = Some(decoded.rgb);
    owned.chroma_444 = decoded.chroma == VideoChroma::I444;
    Ok(Some(owned))
}

/// 连接失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// 网络/IO 错误（连接被拒绝、不可达等）
    Io(String),
    /// 连接超时
    Timeout,
    /// 被控端拒绝认证（密码错误、忙碌、暂停、加密要求不一致等）
    Auth(AuthFail),
    /// 协议错误（对端不是 RustDeskLocal 或版本不兼容）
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
    /// 本端传输加密设置（与被控端协商）
    pub encryption: EncryptionMode,
    /// 双重认证（2FA）动态验证码；被控端未启用时留空
    pub totp_code: String,
    /// 本机设备码（用于被控端受信任设备识别）
    pub client_device_id: String,
    /// 按被控端设备码索引的受信任设备令牌
    pub trust_tokens: HashMap<String, TrustGrant>,
    /// 本次通过 2FA 后是否请求被控端记住此设备（30 天）
    pub remember_device: bool,
    /// 切换控制端后反向回连使用的一次性 UUID；普通连接留空
    pub switch_uuid: String,
    /// 连接类型：远程桌面或查看摄像头（参照 RustDesk 的 ConnType）
    pub conn_type: ConnType,
    /// 按被控端设备码固定的长期身份公钥（十六进制）；首次连接留空按 TOFU 接受并固定
    pub pinned_host_identities: HashMap<String, String>,
    /// 是否向被控端通告本机可用的视频编解码能力（硬件 H.264/H.265 + 软件 AV1/VP9/VP8）；
    /// 关闭时始终使用 JPEG
    pub video_codecs_enabled: bool,
    /// 是否启用硬件 H.264/H.265 编解码；关闭后只通告软件 AV1/VP9/VP8
    /// （对应 RustDesk 的 `enable-hwcodec`，硬件编码不可用时回退软件编码）
    pub hardware_codec_enabled: bool,
    /// 主控端视频编解码器偏好（对应 RustDesk 的 `codec-preference`）
    pub video_codec_preference: VideoCodecPreference,
    /// 是否请求 4:4:4 真彩色（对应 RustDesk 的 `i444` 选项，仅 VP9/AV1 软件编码生效）
    pub prefer_i444: bool,
    /// 远程终端持久服务编号（重连时携带上次收到的 service_id；空表示新建）
    pub terminal_service_id: String,
    /// 远程终端是否请求断线后保留会话（参照 RustDesk terminal_persistent）
    pub terminal_persistent: bool,
    /// 端口转发登录绑定的远端目标主机（空表示 localhost）
    pub port_forward_host: String,
    /// 端口转发登录绑定的远端目标端口
    pub port_forward_port: u32,
}

impl ConnectOptions {
    /// 使用默认超时构造连接参数。
    pub fn new(
        addr: SocketAddr,
        password: impl Into<String>,
        client_name: impl Into<String>,
    ) -> Self {
        Self {
            addr,
            password: password.into(),
            client_name: client_name.into(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            encryption: EncryptionMode::Preferred,
            totp_code: String::new(),
            client_device_id: String::new(),
            trust_tokens: HashMap::new(),
            remember_device: false,
            switch_uuid: String::new(),
            conn_type: ConnType::Desktop,
            pinned_host_identities: HashMap::new(),
            video_codecs_enabled: false,
            hardware_codec_enabled: true,
            video_codec_preference: VideoCodecPreference::Auto,
            prefer_i444: false,
            terminal_service_id: String::new(),
            terminal_persistent: true,
            port_forward_host: String::new(),
            port_forward_port: 0,
        }
    }

    /// 设置端口转发登录目标（参照 RustDesk 登录时绑定唯一远端目标，后续通道只能打开该目标）。
    pub fn with_port_forward_target(mut self, host: impl Into<String>, port: u32) -> Self {
        self.port_forward_host = host.into();
        self.port_forward_port = port;
        self
    }

    /// 设置按被控端设备码固定的身份公钥表（设备码 -> 公钥十六进制）。
    pub fn with_pinned_host_identities(mut self, pinned: HashMap<String, String>) -> Self {
        self.pinned_host_identities = pinned;
        self
    }

    /// 启用/关闭视频编解码协商（默认关闭，桌面端连接默认开启；关闭时回退 JPEG）。
    pub fn with_video_codecs(mut self, enabled: bool) -> Self {
        self.video_codecs_enabled = enabled;
        self
    }

    /// 启用/关闭硬件 H.264/H.265 编解码（默认开启；关闭后仅使用软件 AV1/VP9/VP8）。
    pub fn with_hardware_codec(mut self, enabled: bool) -> Self {
        self.hardware_codec_enabled = enabled;
        self
    }

    /// 设置主控端编解码器偏好（默认自动，顺序 H.265 > H.264 > AV1 > VP9 > VP8）。
    pub fn with_video_codec_preference(mut self, preference: VideoCodecPreference) -> Self {
        self.video_codec_preference = preference;
        self
    }

    /// 启用/关闭 4:4:4 真彩色（仅 VP9/AV1 软件编码生效，默认关闭）。
    pub fn with_i444(mut self, enabled: bool) -> Self {
        self.prefer_i444 = enabled;
        self
    }
}

/// 按编解码器偏好与硬件开关生成候选视频编码顺序（参照 RustDesk 的 `codec.rs`）。
///
/// - 自动：硬件开启时为 H.265 > H.264 > AV1 > VP9 > VP8；硬件关闭时为 AV1 > VP9 > VP8。
/// - 指定 H.264/H.265：硬件开启时优先该硬件格式，其次按自动软件顺序回退；
///   硬件关闭时与 RustDesk 一致回退自动软件顺序。
/// - 指定 AV1/VP9/VP8：只请求该软件格式，由被控端无可用编码器时回退 JPEG。
fn preferred_video_codecs(
    preference: VideoCodecPreference,
    hardware_codec_enabled: bool,
) -> Vec<VideoCodec> {
    const SOFTWARE_FALLBACK: [VideoCodec; 3] = [VideoCodec::Av1, VideoCodec::Vp9, VideoCodec::Vp8];
    match preference {
        VideoCodecPreference::Auto => {
            if hardware_codec_enabled {
                vec![
                    VideoCodec::Hevc,
                    VideoCodec::H264,
                    VideoCodec::Av1,
                    VideoCodec::Vp9,
                    VideoCodec::Vp8,
                ]
            } else {
                SOFTWARE_FALLBACK.to_vec()
            }
        }
        VideoCodecPreference::H264 => {
            if hardware_codec_enabled {
                let mut list = vec![VideoCodec::H264];
                list.extend(SOFTWARE_FALLBACK);
                list
            } else {
                SOFTWARE_FALLBACK.to_vec()
            }
        }
        VideoCodecPreference::Hevc => {
            if hardware_codec_enabled {
                let mut list = vec![VideoCodec::Hevc, VideoCodec::H264];
                list.extend(SOFTWARE_FALLBACK);
                list
            } else {
                SOFTWARE_FALLBACK.to_vec()
            }
        }
        VideoCodecPreference::Av1 => vec![VideoCodec::Av1],
        VideoCodecPreference::Vp9 => vec![VideoCodec::Vp9],
        VideoCodecPreference::Vp8 => vec![VideoCodec::Vp8],
    }
}

/// 将候选顺序过滤为本机实际具备解码能力的协议格式列表。
fn build_advertised_video_codecs(
    preference: VideoCodecPreference,
    hardware_codec_enabled: bool,
    supported: &[VideoCodec],
) -> Vec<VideoCodecKind> {
    preferred_video_codecs(preference, hardware_codec_enabled)
        .into_iter()
        .filter(|codec| supported.contains(codec))
        .map(platform_codec_to_kind)
        .collect()
}

/// 文件传输方向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransferDirection {
    /// 主控端 -> 被控端（上传）
    #[default]
    Upload,
    /// 被控端 -> 主控端（下载）
    Download,
}

/// 文件传输的进度/结果更新。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTransferUpdate {
    /// 文件传输编号
    pub id: u32,
    /// 文件名（不含路径）
    pub name: String,
    /// 已传输字节数
    pub transferred: u64,
    /// 文件总字节数
    pub total: u64,
    /// 是否已结束（成功或失败）
    pub finished: bool,
    /// 结束时是否成功
    pub ok: bool,
    /// 上传成功时文件在被控端的保存路径；下载失败时为 None
    pub remote_path: Option<String>,
    /// 失败原因
    pub error: Option<String>,
    /// 传输方向
    pub direction: TransferDirection,
    /// 下载成功时文件在本机的保存路径
    pub local_path: Option<PathBuf>,
}

impl FileTransferUpdate {
    /// 上传中的进度更新。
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
            direction: TransferDirection::Upload,
            local_path: None,
        }
    }

    /// 上传成功。
    pub fn success(
        id: u32,
        name: impl Into<String>,
        total: u64,
        remote_path: Option<String>,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            transferred: total,
            total,
            finished: true,
            ok: true,
            remote_path,
            error: None,
            direction: TransferDirection::Upload,
            local_path: None,
        }
    }

    /// 上传失败。
    pub fn failed(
        id: u32,
        name: impl Into<String>,
        transferred: u64,
        total: u64,
        error: impl Into<String>,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            transferred,
            total,
            finished: true,
            ok: false,
            remote_path: None,
            error: Some(error.into()),
            direction: TransferDirection::Upload,
            local_path: None,
        }
    }

    /// 下载中的进度更新。
    pub fn download_progress(
        id: u32,
        name: impl Into<String>,
        transferred: u64,
        total: u64,
    ) -> Self {
        Self {
            direction: TransferDirection::Download,
            ..Self::progress(id, name, transferred, total)
        }
    }

    /// 下载成功。
    pub fn download_success(
        id: u32,
        name: impl Into<String>,
        total: u64,
        local_path: PathBuf,
    ) -> Self {
        Self {
            id,
            name: name.into(),
            transferred: total,
            total,
            finished: true,
            ok: true,
            remote_path: None,
            error: None,
            direction: TransferDirection::Download,
            local_path: Some(local_path),
        }
    }

    /// 下载失败。
    pub fn download_failed(
        id: u32,
        name: impl Into<String>,
        transferred: u64,
        total: u64,
        error: impl Into<String>,
    ) -> Self {
        Self {
            direction: TransferDirection::Download,
            ..Self::failed(id, name, transferred, total, error)
        }
    }
}

/// 被控端对文件传输请求的回复（由读线程分发给正在发送文件的线程）。
#[derive(Debug, Clone)]
enum FileReply {
    Accept {
        accepted: bool,
        reason: Option<String>,
        offset: u64,
    },
    Result {
        ok: bool,
        path: Option<String>,
        reason: Option<String>,
    },
}

/// 下载线程从读线程接收的事件。
#[derive(Debug, Clone)]
enum DownloadEvent {
    Start {
        ok: bool,
        name: String,
        size: u64,
        offset: u64,
        relative_path: String,
        is_dir: bool,
        reason: Option<String>,
    },
    Chunk(Vec<u8>),
    Done,
    Failed(String),
}

/// 单个待发送文件/目录的任务描述（由发送线程持有）。
struct FileJob {
    id: u32,
    /// 目录条目为 None
    path: Option<PathBuf>,
    name: String,
    size: u64,
    relative_path: String,
    is_dir: bool,
    /// 是否为本次发送的顶层条目（顶层目录/文件才进入被控端剪贴板）
    top_level: bool,
    fingerprint: String,
    /// 上传目标目录（空串表示被控端默认接收目录）
    dest_dir: String,
}

/// 被控端一次 MultiClipboards 推送中解码出的全部可用格式。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiClipboardsContent {
    pub text: Option<String>,
    pub html: Option<String>,
    pub rtf: Option<String>,
    pub svg: Option<String>,
    pub excel_xml: Option<String>,
    pub image_png: Option<Vec<u8>>,
    pub image_width: u32,
    pub image_height: u32,
}

impl MultiClipboardsContent {
    /// 是否没有任何可用格式。
    pub fn is_empty(&self) -> bool {
        self.text.is_none()
            && self.html.is_none()
            && self.rtf.is_none()
            && self.svg.is_none()
            && self.excel_xml.is_none()
            && self.image_png.is_none()
    }

    /// 携带的格式数量（用于界面提示“同时同步 N 种格式”）。
    pub fn format_count(&self) -> usize {
        [
            self.text.is_some(),
            self.html.is_some(),
            self.rtf.is_some(),
            self.svg.is_some(),
            self.excel_xml.is_some(),
            self.image_png.is_some(),
        ]
        .into_iter()
        .filter(|v| *v)
        .count()
    }

    /// 是否包含图片格式。
    pub fn has_image(&self) -> bool {
        self.image_png.is_some()
    }
}

/// 主控端收到的事件。
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// 收到一帧屏幕画面（JPEG 原始数据）
    Frame(OwnedVideoFrame),
    /// 会话内视频编码实际生效格式发生变化（切换编解码器或回退 JPEG）
    VideoCodecChanged(VideoCodecKind),
    /// 被控端一次剪贴板同步携带的全部格式（参照 RustDesk 的 MultiClipboards）
    Clipboards(MultiClipboardsContent),
    /// 被控端剪贴板中出现文件列表（可按批次拉取同步）
    RemoteClipboardFiles {
        batch: u32,
        files: Vec<RemoteFileEntry>,
    },
    /// 心跳往返延迟（毫秒）
    Latency(u32),
    /// 被控端延迟探针回传的画质状态（参照 RustDesk TestDelay 中的延迟与目标码率）
    QualityStatus { delay_ms: u32, target_bitrate: u32 },
    /// 隐私屏实际生效状态（被控端回发；系统不支持时即使请求开启也为 `false`）
    Privacy(bool),
    /// 隐私屏详细状态（本机键鼠锁定情况与提示文字）
    PrivacyState {
        enabled: bool,
        input_locked: bool,
        message: String,
    },
    /// 被控端已切换当前显示器
    Display(DisplayInfo),
    /// 被控端通知切换到光标/前台窗口所在的显示器（参照 RustDesk `Misc.follow_current_display`）
    FollowCurrentDisplay(u32),
    /// 被控端显示器/摄像头列表因热插拔或几何变化而更新
    DisplayList(Vec<DisplayInfo>),
    /// 被控端实时变更了本次会话的权限（参照 RustDesk 的 PermissionInfo）
    PermissionsChanged(Permissions),
    /// 收到被控端发送的聊天消息（参照 RustDesk 文字聊天）
    Chat(String),
    /// 远端鼠标光标位置与可见性（虚拟桌面绝对坐标，参照 RustDesk CursorPosition）
    CursorPosition { x: i32, y: i32, visible: bool },
    /// 远端鼠标光标形状（按 id 缓存，参照 RustDesk CursorData）
    CursorData(CursorDataMsg),
    /// 被控端返回的系统快捷动作执行结果
    SystemAction {
        action: SystemActionKind,
        ok: bool,
        error: Option<String>,
    },
    /// 被控端回执的阻止本机用户输入状态（参照 RustDesk BackNotification）
    BlockInputState {
        state: BlockInputState,
        details: String,
    },
    /// 被控端对切换虚拟显示器请求的回执（参照 RustDesk ToggleVirtualDisplay 行为）
    VirtualDisplay {
        display: i32,
        on: bool,
        ok: bool,
        count: u32,
        error: String,
    },
    /// 被控端音频格式（开始或恢复系统声音采集时下发）
    AudioFormat { sample_rate: u32, channels: u16 },
    /// 一帧 Opus 编码的远程音频（10ms）
    AudioFrame(Vec<u8>),
    /// 被控端对语音通话请求的应答
    VoiceCallResponse { accepted: bool, req_timestamp: i64 },
    /// 语音通话已结束（对端挂断或连接断开）
    VoiceCallEnded,
    /// 文件传输进度/结果
    FileTransfer(FileTransferUpdate),
    /// 收到新控制端下发的切回控制端请求（仅切换回连建立的会话可收到一次）
    SwitchBack,
    /// 远程终端响应（已打开/输出数据/已关闭/错误；数据已在读线程解压）
    Terminal(TerminalResponseMsg),
    /// 连接已断开（含原因）
    Disconnected(String),
}

/// 主控端语音通话状态与本地麦克风采集线程（参照 RustDesk Voice Call）。
struct VoiceCallState {
    capture: Mutex<Option<VoiceCaptureHandle>>,
    /// 已发起请求并等待/处于通话中
    requested: AtomicBool,
    /// 远端已接听，本机麦克风正在发送
    active: AtomicBool,
}

impl VoiceCallState {
    fn new() -> Self {
        Self {
            capture: Mutex::new(None),
            requested: AtomicBool::new(false),
            active: AtomicBool::new(false),
        }
    }

    /// 记录本机已发起语音通话请求（等待被控端应答）。
    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
    }

    /// 被控端接受后启动默认输入设备采集并发送 AudioFormat / AudioFrame。
    fn accept(&self, writer: &Arc<Mutex<Conn>>) {
        if !self.requested.load(Ordering::SeqCst) {
            return;
        }
        let mut slot = lock_mutex(&self.capture);
        if slot.is_none() {
            let writer = Arc::clone(writer);
            let handle = VoiceCaptureHandle::start(
                restdesk_platform::create_default_audio_input_capture,
                move |kind, bytes| write_locked(&writer, kind, &bytes).is_ok(),
            );
            *slot = Some(handle);
        }
        self.active.store(true, Ordering::SeqCst);
        log::info!("语音通话已接通，开始采集本机麦克风");
    }

    /// 结束语音通话并释放本机麦克风。
    fn hangup(&self) {
        self.requested.store(false, Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
        if let Some(mut handle) = lock_mutex(&self.capture).take() {
            handle.stop();
        }
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }
}

/// 一次已认证的主控端会话。
pub struct ClientSession {
    writer: Arc<Mutex<Conn>>,
    events: Receiver<ClientEvent>,
    events_tx: Sender<ClientEvent>,
    info: SessionInfo,
    encrypted: bool,
    permissions: Arc<RwLock<Permissions>>,
    /// 本次认证通过后新授予的受信任设备令牌（勾选记住设备且通过 2FA 时存在）
    trust_grant: Option<TrustGrant>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    /// 下一个文件传输编号（从 1 开始，上传/下载共用）
    next_file_id: Arc<AtomicU32>,
    /// 下一个文件管理器请求编号（从 1 开始）
    next_dir_id: Arc<AtomicU32>,
    /// 文件管理器请求编号 -> 等待被控端响应的发送者
    dir_waiters: Arc<Mutex<HashMap<u32, Sender<DirResponse>>>>,
    /// 文件传输编号 -> 等待被控端回复的发送者
    file_waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>>,
    /// 文件传输编号 -> 下载事件接收端
    download_waiters: Arc<Mutex<HashMap<u32, Sender<DownloadEvent>>>>,
    /// 已被用户取消的传输编号
    cancelled: Arc<Mutex<HashSet<u32>>>,
    /// 端口转发多路复用客户端（与当前会话共享连接）
    port_forward: PortForwardClient,
    /// 是否仍可接收一次切回控制端请求（仅切换回连建立的会话为真）
    switch_back_allowed: Arc<AtomicBool>,
    /// 主控端本地会话录制开关（读线程投递远端视频帧，界面控制启停）
    recorder: RecorderSwitch,
    /// 语音通话状态（麦克风采集与接听/挂断）
    voice: Arc<VoiceCallState>,
    /// 本次会话被控端长期身份公钥（十六进制，首次连接后可写入本地固定表）
    host_identity_pub: String,
    /// 本次会话视频编解码运行时状态（当前编码、偏好、候选列表，支持会话内切换）
    video_codec_runtime: Arc<Mutex<VideoCodecRuntime>>,
    /// 远程终端持久服务编号（由被控端 TerminalOpened 下发，重连时复用）
    terminal_service_id: Arc<RwLock<String>>,
    /// 本次终端会话是否在断线后保留（对应 RustDesk terminal_persistent）
    terminal_persistent: bool,
    /// 本次会话连接的目标地址（用于桌面端按地址保存终端持久服务编号）
    remote_addr: String,
    /// 本次独立端口转发会话登录时绑定的目标（`主机:端口`）
    port_forward_target: Option<String>,
    /// 被控端是否支持虚拟显示器（参照 RustDesk platform_additions.idd_impl）
    virtual_display_supported: bool,
    /// 登录时被控端当前活动虚拟显示器数量（对应 amyuni_virtual_displays）
    virtual_display_initial_count: u32,
}

impl ClientSession {
    /// 连接到被控端并完成挑战响应认证与加密协商。
    ///
    /// 该函数阻塞执行握手流程（通常几十毫秒），成功后启动后台读线程。
    pub fn connect(options: ConnectOptions) -> Result<Self, ConnectError> {
        let switch_uuid = options.switch_uuid.trim().to_string();
        if !switch_uuid.is_empty() && !is_valid_switch_uuid(&switch_uuid) {
            return Err(ConnectError::Protocol(
                "切换控制端 UUID 格式非法".to_string(),
            ));
        }
        let is_switch = !switch_uuid.is_empty();
        let remote_addr = options.addr.to_string();
        let mut conn = Conn::connect(options.addr, Some(options.connect_timeout))?;
        conn.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        conn.set_write_timeout(Some(WRITE_TIMEOUT))?;

        // ---- 1. 读取首帧：通常为 Challenge；也可能是被控端直接拒绝的 AuthResult ----
        let (kind, payload) = conn.read_frame()?;
        let challenge: Challenge = match kind {
            FrameKind::Challenge => {
                decode_msg(&payload).map_err(|e| ConnectError::Protocol(e.to_string()))?
            }
            FrameKind::AuthResult => {
                let result: AuthResult =
                    decode_msg(&payload).map_err(|e| ConnectError::Protocol(e.to_string()))?;
                return Err(ConnectError::Auth(
                    result.reason.unwrap_or(AuthFail::BadPassword),
                ));
            }
            other => {
                return Err(ConnectError::Protocol(format!(
                    "握手首帧类型异常: {other:?}，对端可能不是 RustDeskLocal"
                )));
            }
        };
        if challenge.protocol != PROTOCOL_VERSION {
            return Err(ConnectError::Auth(AuthFail::ProtocolMismatch));
        }
        // 校验被控端临时公钥与长期身份公钥格式；已固定身份的设备若公钥变化直接拒绝。
        let host_ephemeral_pub = decode_hex32(&challenge.host_ephemeral_pub)
            .map_err(|e| ConnectError::Protocol(format!("被控端临时公钥非法: {e}")))?;
        decode_hex32(&challenge.host_identity_pub)
            .map_err(|e| ConnectError::Protocol(format!("被控端身份公钥非法: {e}")))?;
        if let Some(pinned) = options.pinned_host_identities.get(&challenge.device_id) {
            if !pinned
                .trim()
                .eq_ignore_ascii_case(&challenge.host_identity_pub)
            {
                return Err(ConnectError::Protocol(format!(
                    "被控端身份指纹与本地固定值不一致，已拒绝连接（设备码 {}）",
                    challenge.device_id
                )));
            }
        }
        let client_ephemeral = EphemeralKeypair::generate();

        // ---- 1.5 本地预检加密协商（最终以被控端 AuthResult.encryption 为准） ----
        let use_encryption = negotiate_encryption(challenge.encryption, options.encryption)
            .map_err(|_| ConnectError::Auth(AuthFail::EncryptionMismatch))?;

        // ---- 2. 计算挑战响应并发送认证请求 ----
        // 切换回连以一次性 UUID 作为共享口令；点击同意模式无密码用空口令；其余用访问密码
        let login_secret = if is_switch {
            switch_uuid.as_str()
        } else if challenge.approval_mode == ApprovalMode::Click {
            ""
        } else {
            options.password.as_str()
        };
        let hmac = compute_hmac_hex(login_secret, &challenge.nonce);
        let client_nonce = random_hex(16);
        // 若此前记住过该被控端，提交对应的受信任设备令牌以跳过 2FA
        let trust_token = options
            .trust_tokens
            .get(&challenge.device_id)
            .map(|grant| grant.token.clone())
            .unwrap_or_default();
        let view_camera = options.conn_type == ConnType::ViewCamera;
        // 独立端口转发与 RDP 会话在登录时绑定唯一远端目标（参照 RustDesk PortForward/RDP 登录选项）
        let port_forward = matches!(options.conn_type, ConnType::PortForward | ConnType::Rdp);
        let (pf_host, pf_port, pf_target) = if port_forward {
            match restdesk_protocol::port_forward::normalize_target(
                &options.port_forward_host,
                options.port_forward_port,
            ) {
                Ok((host, port, target)) => (host, port, target),
                Err(e) => return Err(ConnectError::Protocol(e)),
            }
        } else {
            (String::new(), 0, String::new())
        };
        let port_forward_target = if port_forward { Some(pf_target) } else { None };
        // 仅向被控端通告本机实际具备解码能力的格式，顺序由编解码器偏好与硬件开关决定：
        // 自动按 RustDesk 顺序 H.265 > H.264 > AV1 > VP9 > VP8，关闭硬件编解码后为软件 AV1/VP9/VP8。
        let advertised_video_codecs: Vec<VideoCodecKind> = if options.video_codecs_enabled {
            let supported = supported_video_decode_codecs();
            build_advertised_video_codecs(
                options.video_codec_preference,
                options.hardware_codec_enabled,
                &supported,
            )
        } else {
            Vec::new()
        };
        let request = AuthRequest {
            client_name: options.client_name,
            hmac,
            want_control: true,
            client_nonce: client_nonce.clone(),
            encryption: options.encryption,
            totp_code: options.totp_code.trim().to_string(),
            client_device_id: options.client_device_id.trim().to_string(),
            trust_token,
            remember_device: options.remember_device,
            switch_uuid: switch_uuid.clone(),
            conn_type: options.conn_type,
            client_ephemeral_pub: client_ephemeral.public_hex(),
            video_codecs: advertised_video_codecs.clone(),
            video_i444: options.video_codecs_enabled && options.prefer_i444,
            terminal_service_id: options.terminal_service_id.trim().to_string(),
            terminal_persistent: options.terminal_persistent,
            port_forward_host: pf_host,
            port_forward_port: pf_port,
        };
        if !is_switch && challenge.approval_mode.requires_click() {
            conn.set_read_timeout(Some(APPROVAL_WAIT_TIMEOUT))?;
        } else if !is_switch && view_camera {
            // 被控端需要枚举并打开摄像头，留出比普通握手更宽裕的等待时间
            conn.set_read_timeout(Some(Duration::from_secs(15)))?;
        }
        let request_payload =
            encode_msg(&request).map_err(|e| ConnectError::Protocol(e.to_string()))?;
        conn.write_frame(FrameKind::Auth, &request_payload)?;

        // ---- 3. 读取认证结果 ----
        let (kind, payload) = conn.read_frame()?;
        if kind != FrameKind::AuthResult {
            return Err(ConnectError::Protocol(format!(
                "认证阶段收到意外帧类型: {kind:?}"
            )));
        }
        let result: AuthResult =
            decode_msg(&payload).map_err(|e| ConnectError::Protocol(e.to_string()))?;
        if !result.ok {
            return Err(ConnectError::Auth(
                result.reason.unwrap_or(AuthFail::BadPassword),
            ));
        }
        let info = result
            .info
            .ok_or_else(|| ConnectError::Protocol("认证成功但缺少会话信息".to_string()))?;
        let encrypted = result.encryption;
        if result.video_codec != VideoCodecKind::Jpeg
            && !advertised_video_codecs.contains(&result.video_codec)
        {
            return Err(ConnectError::Protocol(
                "被控端选择了主控端未通告的视频编码".to_string(),
            ));
        }
        let permissions = Arc::new(RwLock::new(result.permissions));
        let trust_grant = result.trust_grant.clone();
        let virtual_display_supported = result.virtual_display_supported;
        let virtual_display_initial_count = result.virtual_display_count;
        if encrypted && !use_encryption {
            return Err(ConnectError::Protocol(
                "被控端启用了未协商的传输加密".to_string(),
            ));
        }
        // 校验被控端长期 Ed25519 签名：确认握手参数未被中间人篡改，且身份即 Challenge 声明的身份。
        let transcript = handshake_transcript(&HandshakeTranscript {
            protocol: challenge.protocol,
            device_id: &challenge.device_id,
            hostname: &challenge.hostname,
            host_nonce: &challenge.nonce,
            client_nonce: &client_nonce,
            hmac: &request.hmac,
            client_name: &request.client_name,
            client_device_id: &request.client_device_id,
            switch_uuid: &switch_uuid,
            conn_type: request.conn_type.code(),
            terminal_service_id: request.terminal_service_id.as_str(),
            terminal_persistent: request.terminal_persistent,
            port_forward_host: &request.port_forward_host,
            port_forward_port: request.port_forward_port,
            challenge_encryption: challenge.encryption.code(),
            client_encryption: request.encryption.code(),
            approval_mode: challenge.approval_mode.code(),
            host_ephemeral_pub,
            client_ephemeral_pub: client_ephemeral.public_bytes(),
            encryption: encrypted,
        });
        HostIdentity::verify(
            &challenge.host_identity_pub,
            &transcript,
            &result.host_signature,
        )
        .map_err(|e| ConnectError::Protocol(format!("被控端握手签名校验失败: {e}")))?;
        let shared_secret = client_ephemeral
            .shared_secret(&host_ephemeral_pub)
            .map_err(|e| ConnectError::Protocol(format!("临时密钥协商失败: {e}")))?;

        // ---- 4. 按协商结果设置双向密钥并启动后台读线程 ----
        let mut writer_conn = conn.try_clone()?;
        if encrypted {
            let (c2h, h2c) = derive_session_keys(&shared_secret, &transcript);
            writer_conn.set_send_cipher(&c2h);
            conn.set_recv_cipher(&h2c);
        }
        let writer = Arc::new(Mutex::new(writer_conn));
        // 读线程用 2 秒读超时驱动心跳：每次超时发送一次 Ping
        conn.set_read_timeout(Some(PING_INTERVAL))?;

        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let events_tx = tx.clone();
        let file_waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let dir_waiters: Arc<Mutex<HashMap<u32, Sender<DirResponse>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let download_waiters: Arc<Mutex<HashMap<u32, Sender<DownloadEvent>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let port_forward = PortForwardClient::new(Arc::clone(&writer));
        let thread_port_forward = port_forward.clone();
        let thread_writer = Arc::clone(&writer);
        let thread_stop = Arc::clone(&stop);
        let thread_waiters = Arc::clone(&file_waiters);
        let thread_dirs = Arc::clone(&dir_waiters);
        let thread_downloads = Arc::clone(&download_waiters);
        // 切换回连成功后允许接收一次“切回控制端”请求；普通会话始终拒绝
        let switch_back_allowed = Arc::new(AtomicBool::new(is_switch));
        let thread_switch_back = Arc::clone(&switch_back_allowed);
        let recorder = RecorderSwitch::new();
        let thread_recorder = recorder.clone();
        let voice = Arc::new(VoiceCallState::new());
        let thread_voice = Arc::clone(&voice);
        let thread_permissions = Arc::clone(&permissions);
        let initial_display = info.display_index;
        let negotiated_video_codec = result.video_codec;
        let video_codec_runtime = Arc::new(Mutex::new(VideoCodecRuntime::new(
            options.video_codecs_enabled,
            options.hardware_codec_enabled,
            options.video_codec_preference,
            options.prefer_i444,
            advertised_video_codecs,
            negotiated_video_codec,
        )));
        let thread_video_codec = Arc::clone(&video_codec_runtime);
        let terminal_service_id =
            Arc::new(RwLock::new(options.terminal_service_id.trim().to_string()));
        let thread_terminal_service_id = Arc::clone(&terminal_service_id);
        let reader = thread::Builder::new()
            .name("restdesk-client-read".to_string())
            .spawn(move || {
                reader_loop(
                    conn,
                    thread_writer,
                    tx,
                    thread_stop,
                    thread_waiters,
                    thread_dirs,
                    thread_downloads,
                    thread_port_forward,
                    thread_switch_back,
                    thread_recorder,
                    thread_voice,
                    thread_permissions,
                    initial_display,
                    thread_video_codec,
                    thread_terminal_service_id,
                    options.conn_type,
                );
            })?;

        Ok(Self {
            writer,
            events: rx,
            events_tx,
            info,
            encrypted,
            permissions,
            trust_grant,
            stop,
            reader: Some(reader),
            next_file_id: Arc::new(AtomicU32::new(1)),
            next_dir_id: Arc::new(AtomicU32::new(1)),
            dir_waiters,
            file_waiters,
            download_waiters,
            cancelled: Arc::new(Mutex::new(HashSet::new())),
            port_forward,
            switch_back_allowed,
            recorder,
            voice,
            host_identity_pub: challenge.host_identity_pub.clone(),
            video_codec_runtime,
            terminal_service_id,
            terminal_persistent: options.terminal_persistent,
            remote_addr,
            port_forward_target,
            virtual_display_supported,
            virtual_display_initial_count,
        })
    }

    /// 被控端是否支持远程切换虚拟显示器（仅 Windows 后台服务模式为真）。
    pub fn virtual_display_supported(&self) -> bool {
        self.virtual_display_supported
    }

    /// 登录时被控端当前活动的虚拟显示器数量。
    pub fn virtual_display_initial_count(&self) -> u32 {
        self.virtual_display_initial_count
    }

    /// 选择要共享的 Windows 登录会话（参照 RustDesk `Misc.selected_sid`）。
    pub fn send_selected_sid(&self, sid: u32) -> Result<(), String> {
        let payload =
            encode_msg(&SelectedSidMsg { sid }).map_err(|e| format!("编码会话选择失败：{e}"))?;
        write_locked(&self.writer, FrameKind::SelectedSid, &payload)
            .map_err(|e| format!("发送会话选择失败：{e}"))
    }

    /// 请求被控端切换虚拟显示器（参照 RustDesk ToggleVirtualDisplay）。
    ///
    /// `display=-1` 表示拔出全部；Amyuni 方案下 `on=true` 增加一块，`on=false` 移除一块。
    /// 最终结果以被控端回发的 [`ClientEvent::VirtualDisplay`] 为准。
    pub fn send_virtual_display(&self, display: i32, on: bool) -> Result<(), String> {
        let payload = encode_msg(&VirtualDisplayMsg {
            display,
            on,
            ..Default::default()
        })
        .map_err(|e| format!("编码虚拟显示器请求失败：{e}"))?;
        write_locked(&self.writer, FrameKind::VirtualDisplay, &payload)
            .map_err(|e| format!("发送虚拟显示器请求失败：{e}"))
    }

    /// 本次会话连接的目标地址（`IP:端口` 字符串）。
    pub fn remote_addr(&self) -> &str {
        &self.remote_addr
    }

    /// 远程终端持久服务编号（重连时携带，空表示尚未收到被控端分配）。
    pub fn terminal_service_id(&self) -> String {
        self.terminal_service_id
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 本次远程终端会话断线后是否保留。
    pub fn terminal_persistent(&self) -> bool {
        self.terminal_persistent
    }

    /// 本次会话当前实际生效的视频编码格式。
    pub fn video_codec(&self) -> VideoCodecKind {
        lock_mutex(&self.video_codec_runtime).active
    }

    /// 本次会话是否启用了视频编解码协商（关闭时始终使用 JPEG）。
    pub fn video_codecs_enabled(&self) -> bool {
        lock_mutex(&self.video_codec_runtime).enabled
    }

    /// 本次会话当前的编解码器偏好。
    pub fn video_codec_preference(&self) -> VideoCodecPreference {
        lock_mutex(&self.video_codec_runtime).preference
    }

    /// 本次会话当前是否允许硬件 H.264/H.265 编解码。
    pub fn hardware_codec_enabled(&self) -> bool {
        lock_mutex(&self.video_codec_runtime).hardware_codec_enabled
    }

    /// 本次会话是否启用了 4:4:4 真彩色偏好。
    pub fn prefer_i444(&self) -> bool {
        lock_mutex(&self.video_codec_runtime).prefer_i444
    }

    /// 会话内切换 4:4:4 真彩色（对应 RustDesk 显示选项中的 `i444` 开关）：
    /// 重新通告候选编码与色度偏好，被控端按需重建 VP9/AV1 软件编码器。
    pub fn send_i444(&self, enabled: bool) -> Result<(), String> {
        let (preference, hardware_enabled) = {
            let runtime = lock_mutex(&self.video_codec_runtime);
            (runtime.preference, runtime.hardware_codec_enabled)
        };
        self.send_video_codec_update(preference, hardware_enabled, enabled)
    }

    /// 会话内切换视频编解码器偏好（参照 RustDesk 在远程画面显示选项菜单中调整
    /// `codec-preference`）：按当前硬件编解码开关与本机解码能力重新生成候选顺序并通知被控端，
    /// 被控端立即重建编码器并继续推流，无需断开重连。
    pub fn send_video_codec_preference(
        &self,
        preference: VideoCodecPreference,
    ) -> Result<(), String> {
        let hardware_enabled = self.hardware_codec_enabled();
        self.send_video_codec_options(preference, hardware_enabled)
    }

    /// 会话内同时更新编解码器偏好与硬件编解码开关（对应 RustDesk 的 `codec-preference` 与
    /// `enable-hwcodec` 热切换）：重新生成候选顺序并通知被控端立即重建编码器。
    pub fn send_video_codec_options(
        &self,
        preference: VideoCodecPreference,
        hardware_codec_enabled: bool,
    ) -> Result<(), String> {
        let prefer_i444 = self.prefer_i444();
        self.send_video_codec_update(preference, hardware_codec_enabled, prefer_i444)
    }

    /// 统一发送候选编码与 4:4:4 色度偏好。
    fn send_video_codec_update(
        &self,
        preference: VideoCodecPreference,
        hardware_codec_enabled: bool,
        prefer_i444: bool,
    ) -> Result<(), String> {
        let mut runtime = lock_mutex(&self.video_codec_runtime);
        if !runtime.enabled {
            return Err("当前会话未启用视频编解码协商".to_string());
        }
        // 先计算候选并持有运行时锁完成发送与状态更新，避免新编码帧先于候选状态
        // 到达读线程而被误判为未通告编码并触发永久回退 JPEG。
        let supported = supported_video_decode_codecs();
        let advertised =
            build_advertised_video_codecs(preference, hardware_codec_enabled, &supported);
        let msg = VideoCodecUpdateMsg::new(advertised, prefer_i444);
        let payload = encode_msg(&msg).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::VideoCodecUpdate, &payload)
            .map_err(|e| e.to_string())?;
        let active = runtime.active;
        runtime.preference = preference;
        runtime.hardware_codec_enabled = hardware_codec_enabled;
        runtime.prefer_i444 = prefer_i444;
        runtime.advertised = msg.codecs.clone();
        runtime.allowed = msg.codecs.clone();
        if active != VideoCodecKind::Jpeg && !runtime.allowed.contains(&active) {
            // 过渡期保留旧编码，接受已进入通道的旧格式帧
            runtime.allowed.push(active);
        }
        runtime.generation = runtime.generation.wrapping_add(1);
        Ok(())
    }

    /// 本次会话被控端的长期身份公钥（十六进制），用于本地身份固定（TOFU）。
    pub fn host_identity_pub(&self) -> &str {
        &self.host_identity_pub
    }

    /// 本次会话被控端身份短指纹（便于界面展示与人工核对）。
    pub fn host_identity_fingerprint(&self) -> Option<String> {
        HostIdentity::fingerprint(&self.host_identity_pub)
    }

    /// 本次会话是否仍可接收一次切回控制端请求。
    pub fn is_switch_back_allowed(&self) -> bool {
        self.switch_back_allowed.load(Ordering::Relaxed)
    }

    /// 发送切换控制端请求（携带一次性 UUID 与本机控制端口）；发出后应主动关闭当前会话。
    pub fn send_switch_sides(&self, uuid: &str, control_port: u16) -> Result<(), String> {
        let msg = SwitchSidesMsg {
            uuid: uuid.to_string(),
            control_port,
        };
        if !msg.is_valid() {
            return Err("切换控制端参数非法".to_string());
        }
        let payload = encode_msg(&msg).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::SwitchSides, &payload).map_err(|e| e.to_string())
    }

    /// 被控端授予本次会话的权限。
    pub fn permissions(&self) -> Permissions {
        *self.permissions.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 认证通过后由被控端下发的会话信息。
    pub fn info(&self) -> &SessionInfo {
        &self.info
    }

    /// 本次会话是否为查看摄像头会话（参照 RustDesk View Camera）。
    pub fn is_view_camera(&self) -> bool {
        self.info.conn_type == ConnType::ViewCamera
    }

    /// 本次会话是否为独立文件传输会话（参照 RustDesk File Transfer 连接）。
    pub fn is_file_transfer(&self) -> bool {
        self.info.conn_type == ConnType::FileTransfer
    }

    /// 本次会话是否为远程终端会话（参照 RustDesk Terminal 连接）。
    pub fn is_terminal(&self) -> bool {
        self.info.conn_type == ConnType::Terminal
    }

    /// 本次会话是否为独立端口转发或 RDP 转发会话（参照 RustDesk `is_port_forward`）。
    pub fn is_port_forward(&self) -> bool {
        matches!(self.info.conn_type, ConnType::PortForward | ConnType::Rdp)
    }

    /// 本次会话是否为 RDP 转发会话（参照 RustDesk `is_rdp`）。
    pub fn is_rdp(&self) -> bool {
        self.info.conn_type == ConnType::Rdp
    }

    /// 独立端口转发会话登录时绑定的远端目标（`主机:端口`）。
    pub fn port_forward_target(&self) -> Option<&str> {
        self.port_forward_target.as_deref()
    }

    /// 发送一条终端操作帧（TerminalAction）。
    fn send_terminal_action(&self, action: &TerminalActionMsg) -> Result<(), String> {
        if !self.is_terminal() {
            return Err("当前不是远程终端会话".to_string());
        }
        let payload = encode_msg(action).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::TerminalAction, &payload).map_err(|e| e.to_string())
    }

    /// 打开远程终端（`terminal_id = 0` 表示由被控端自动分配编号）。
    pub fn send_terminal_open(&self, terminal_id: i32, rows: u32, cols: u32) -> Result<(), String> {
        self.send_terminal_action(&TerminalActionMsg::Open(OpenTerminal {
            terminal_id,
            rows,
            cols,
        }))
    }

    /// 向远程终端发送键盘输入（超过阈值自动压缩）。
    pub fn send_terminal_data(&self, terminal_id: i32, data: &[u8]) -> Result<(), String> {
        let (data, compressed) = compress_terminal_data(data);
        self.send_terminal_action(&TerminalActionMsg::Data(TerminalData {
            terminal_id,
            data,
            compressed,
        }))
    }

    /// 调整远程终端窗口尺寸。
    pub fn send_terminal_resize(
        &self,
        terminal_id: i32,
        rows: u32,
        cols: u32,
    ) -> Result<(), String> {
        self.send_terminal_action(&TerminalActionMsg::Resize(ResizeTerminal {
            terminal_id,
            rows,
            cols,
        }))
    }

    /// 关闭远程终端。
    pub fn send_terminal_close(&self, terminal_id: i32) -> Result<(), String> {
        self.send_terminal_action(&TerminalActionMsg::Close(CloseTerminal { terminal_id }))
    }

    /// 本次认证新授予的受信任设备令牌（如通过 2FA 并记住设备）。
    pub fn trust_grant(&self) -> Option<&TrustGrant> {
        self.trust_grant.as_ref()
    }

    /// 当前会话是否启用了帧级加密传输。
    pub fn is_encrypted(&self) -> bool {
        self.encrypted
    }

    /// 事件接收端（非阻塞 `try_recv` 读取）。
    pub fn events(&self) -> &Receiver<ClientEvent> {
        &self.events
    }

    /// 返回端口转发客户端（可克隆并移入后台线程，与当前会话共享连接）。
    pub fn port_forward(&self) -> PortForwardClient {
        self.port_forward.clone()
    }

    /// 会话是否仍然连接。
    pub fn is_connected(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }

    /// 发送一条键鼠输入事件。
    pub fn send_input(&self, event: &InputEvent) -> Result<(), String> {
        if self.is_view_camera() {
            return Err("查看摄像头会话不支持远程输入".to_string());
        }
        if self.is_file_transfer() {
            return Err("文件传输会话不支持远程输入".to_string());
        }
        if self.is_terminal() {
            return Err("远程终端会话不支持键鼠输入".to_string());
        }
        let payload = encode_msg(event).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::Input, &payload).map_err(|e| e.to_string())
    }

    /// 检查当前会话是否允许同步剪贴板（摄像头与独立文件传输会话不允许）。
    fn ensure_clipboard_allowed(&self) -> Result<(), String> {
        if self.is_view_camera() {
            return Err("查看摄像头会话不支持剪贴板同步".to_string());
        }
        if self.is_file_transfer() {
            return Err("文件传输会话不支持剪贴板同步".to_string());
        }
        if self.is_terminal() {
            return Err("远程终端会话不支持剪贴板同步".to_string());
        }
        Ok(())
    }

    /// 一次发送多种剪贴板格式（参照 RustDesk 的 MultiClipboards）。
    ///
    /// 同一份剪贴板中同时存在的文本、HTML、RTF、SVG、Excel XML 与 PNG 图片
    /// 会打包为一条消息发出；超过单帧阈值时自动走 `ClipboardChunk` 分块。
    pub fn send_multi_clipboards(&self, entries: Vec<ClipboardEntry>) -> Result<(), String> {
        self.ensure_clipboard_allowed()?;
        let msg = MultiClipboardsMsg {
            clipboards: entries,
        };
        if !msg.is_valid() {
            return Err("多格式剪贴板内容为空、条目过多或单条超过上限".to_string());
        }
        let payload = encode_msg(&msg).map_err(|e| e.to_string())?;
        let id = self.next_file_id.fetch_add(1, Ordering::Relaxed);
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        write_clipboard_payload(&mut writer, &payload, id).map_err(|e| e.to_string())
    }

    /// 发送剪贴板文本到被控端（以单一 Text 条目走 MultiClipboards）。
    pub fn send_clipboard(&self, text: &str) -> Result<(), String> {
        self.send_multi_clipboards(vec![ClipboardEntry::text(ClipboardFormat::Text, text)])
    }

    /// 发送剪贴板富文本（HTML / RTF / 纯文本回退 / SVG / Excel XML）到被控端。
    ///
    /// 全部非空格式打包在同一条 MultiClipboards 中同时送达。
    pub fn send_clipboard_rich(
        &self,
        html: Option<&str>,
        rtf: Option<&str>,
        text: Option<&str>,
        svg: Option<&str>,
        excel_xml: Option<&str>,
    ) -> Result<(), String> {
        let entries = build_clipboard_entries(text, html, rtf, svg, excel_xml, None);
        if entries.is_empty() {
            return Err("富文本内容为空".to_string());
        }
        self.send_multi_clipboards(entries)
    }

    /// 发送剪贴板图片（PNG）到被控端（以单一 ImagePng 条目走 MultiClipboards）。
    pub fn send_clipboard_image(&self, width: u32, height: u32, png: &[u8]) -> Result<(), String> {
        if png.is_empty() {
            return Err("图片数据为空".to_string());
        }
        self.send_multi_clipboards(vec![ClipboardEntry::png(png.to_vec(), width, height)])
    }

    /// 请求被控端调整推流参数（帧率 1..=60，JPEG 质量 10..=95，缩放 25..=100%）。
    pub fn send_quality(&self, fps: u8, quality: u8, scale: u8) -> Result<(), String> {
        let msg = QualityMsg::new(fps, quality, scale).sanitized();
        let payload = encode_msg(&msg).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::Quality, &payload).map_err(|e| e.to_string())
    }

    /// 请求被控端切换当前采集的显示器；被控端回发后产生 [`ClientEvent::Display`]。
    pub fn send_display(&self, index: u32) -> Result<(), String> {
        let payload = encode_msg(&DisplayMsg::request(index)).map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::Display, &payload).map_err(|e| e.to_string())
    }

    /// 请求开启或关闭被控端隐私屏（可同时锁定被控端本机键鼠）。
    /// 被控端会通过 [`ClientEvent::Privacy`] 与 [`ClientEvent::PrivacyState`] 回发实际生效状态。
    pub fn send_privacy(
        &self,
        enabled: bool,
        lock_input: bool,
        mode: PrivacyMode,
    ) -> Result<(), String> {
        let payload = encode_msg(&PrivacyMsg::request(enabled, lock_input, mode))
            .map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::Privacy, &payload).map_err(|e| e.to_string())
    }

    /// 取消一个正在进行的上传或下载任务（同时通知被控端清理临时文件）。
    pub fn cancel_transfer(&self, id: u32) -> Result<(), String> {
        lock_mutex(&self.cancelled).insert(id);
        // 移除等待者会让阻塞在等待回复/数据块的传输线程立即返回
        lock_waiters(&self.file_waiters).remove(&id);
        lock_download_waiters(&self.download_waiters).remove(&id);
        let payload = encode_msg(&FileCancel {
            id,
            reason: "主控端取消".to_string(),
        })
        .map_err(|e| e.to_string())?;
        write_locked(&self.writer, FrameKind::FileCancel, &payload).map_err(|e| e.to_string())
    }

    /// 在后台线程中依次上传文件或目录到被控端，立即返回各条目对应的传输编号。
    ///
    /// - 目录会被递归展开：先创建目录条目，再按相对路径上传其中的文件（支持空目录）；
    /// - 发送进度与结果通过 [`ClientEvent::FileTransfer`] 事件上报；
    /// - `to_clipboard = true` 时，全部条目成功后会通知被控端把这些文件放入其剪贴板，
    ///   被控端在资源管理器中按 `Ctrl+V` 即可粘贴（即“复制文件 → 远程粘贴”）。
    pub fn send_files(&self, paths: &[PathBuf], to_clipboard: bool) -> Result<Vec<u32>, String> {
        self.send_files_to(paths, "", to_clipboard)
    }

    /// 与 [`Self::send_files`] 相同，但把文件/目录上传到被控端的指定绝对目录（文件管理器使用）。
    ///
    /// `dest_dir` 为空串时保存到被控端默认接收目录。
    pub fn send_files_to(
        &self,
        paths: &[PathBuf],
        dest_dir: &str,
        to_clipboard: bool,
    ) -> Result<Vec<u32>, String> {
        if paths.is_empty() {
            return Err("没有要发送的文件".to_string());
        }
        let dest_dir = dest_dir.trim();
        if !dest_dir.is_empty() {
            let p = Path::new(dest_dir);
            if !p.is_absolute() {
                return Err("上传目标目录必须为绝对路径".to_string());
            }
        }
        // 先展开并校验全部文件/目录，任何一项不合法都不启动发送
        let mut jobs: Vec<FileJob> = Vec::new();
        for path in paths {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("文件名无效: {}", path.display()))?
                .to_string();
            expand_send_path(path, &name, 0, &mut jobs, &self.next_file_id)?;
        }
        if jobs.is_empty() {
            return Err("没有要发送的文件".to_string());
        }
        for job in &mut jobs {
            job.dest_dir = dest_dir.to_string();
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
        let cancelled = Arc::clone(&self.cancelled);
        let spawned = thread::Builder::new()
            .name("restdesk-client-file".to_string())
            .spawn(move || {
                file_send_loop(
                    writer,
                    events_tx,
                    waiters,
                    receivers,
                    stop,
                    cancelled,
                    jobs,
                    to_clipboard,
                )
            });
        if let Err(e) = spawned {
            let mut waiters = lock_waiters(&self.file_waiters);
            for id in &ids {
                waiters.remove(id);
            }
            return Err(format!("创建文件发送线程失败: {e}"));
        }
        Ok(ids)
    }

    /// 在后台线程中从被控端下载文件（保存到 `save_dir`），返回下载任务编号。
    ///
    /// - `batch > 0` 时按被控端 `RemoteClipboardFiles` 批次与索引下载；`batch == 0` 时按 `path`
    ///   指定的被控端绝对路径下载；
    /// - `save_dir` 下已存在同名 `.part` 时自动请求断点续传；
    /// - 进度与结果通过 [`ClientEvent::FileTransfer`]（方向为下载）上报。
    #[allow(clippy::too_many_arguments)]
    pub fn pull_remote_file(
        &self,
        batch: u32,
        index: u32,
        path: Option<String>,
        save_dir: &Path,
        to_clipboard: bool,
    ) -> Result<u32, String> {
        self.pull_remote_file_with_local_path(batch, index, path, save_dir, to_clipboard, None)
    }

    /// 与 [`Self::pull_remote_file`] 相同，但可指定保存目录下的相对目标路径（用于保留目录结构
    /// 以及桌面端对顶层重名条目的统一避让映射）。
    #[allow(clippy::too_many_arguments)]
    pub fn pull_remote_file_with_local_path(
        &self,
        batch: u32,
        index: u32,
        path: Option<String>,
        save_dir: &Path,
        to_clipboard: bool,
        local_relative: Option<&Path>,
    ) -> Result<u32, String> {
        if batch == 0 && path.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true) {
            return Err("缺少远端文件路径".to_string());
        }
        if save_dir.as_os_str().is_empty() {
            return Err("保存目录不能为空".to_string());
        }
        if batch == 0 && path.is_none() {
            return Err("缺少下载参数".to_string());
        }
        let id = self.next_file_id.fetch_add(1, Ordering::Relaxed);
        let (ev_tx, ev_rx) = mpsc::channel();
        lock_download_waiters(&self.download_waiters).insert(id, ev_tx);
        let req = FilePullRequest {
            id,
            batch,
            index,
            path,
            offset: 0,
            to_clipboard,
        };
        let writer = Arc::clone(&self.writer);
        let tx = self.events_tx.clone();
        let stop = Arc::clone(&self.stop);
        let waiters = Arc::clone(&self.download_waiters);
        let cancelled = Arc::clone(&self.cancelled);
        let save_dir = save_dir.to_path_buf();
        let local_relative = local_relative.map(Path::to_path_buf);
        let spawned = thread::Builder::new()
            .name(format!("restdesk-client-download-{id}"))
            .spawn(move || {
                download_loop(
                    writer,
                    tx,
                    waiters,
                    stop,
                    cancelled,
                    id,
                    req,
                    ev_rx,
                    save_dir,
                    local_relative,
                );
            });
        if let Err(e) = spawned {
            lock_download_waiters(&self.download_waiters).remove(&id);
            return Err(format!("创建下载线程失败: {e}"));
        }
        Ok(id)
    }

    /// 向被控端发送系统快捷动作（Ctrl+Alt+Del / 锁定 / 重启），结果通过事件返回。
    pub fn send_system_action(&self, action: SystemActionKind) -> Result<(), String> {
        let payload = encode_msg(&SystemActionMsg::request(action))
            .map_err(|e| format!("编码系统动作失败：{e}"))?;
        write_locked(&self.writer, FrameKind::SystemAction, &payload)
            .map_err(|e| format!("发送系统动作失败：{e}"))
    }

    /// 通知被控端开启或关闭远程声音（参照 RustDesk 的 `disable-audio` 开关）。
    pub fn send_audio_control(&self, enabled: bool) -> Result<(), String> {
        let payload = encode_msg(&AudioControlMsg { enabled })
            .map_err(|e| format!("编码音频开关失败：{e}"))?;
        write_locked(&self.writer, FrameKind::AudioControl, &payload)
            .map_err(|e| format!("发送音频开关失败：{e}"))
    }

    /// 发起语音通话（参照 RustDesk Voice Call）：发送请求，被控端接听后自动采集本机麦克风。
    pub fn start_voice_call(&self) -> Result<(), String> {
        let msg = VoiceCallRequestMsg {
            is_connect: true,
            req_timestamp: now_ms() as i64,
        };
        let payload = encode_msg(&msg).map_err(|e| format!("编码语音通话请求失败：{e}"))?;
        self.voice.request();
        write_locked(&self.writer, FrameKind::VoiceCallRequest, &payload)
            .map_err(|e| format!("发送语音通话请求失败：{e}"))
    }

    /// 挂断语音通话：停止本机麦克风并通知被控端关闭。
    pub fn stop_voice_call(&self) -> Result<(), String> {
        self.voice.hangup();
        let msg = VoiceCallRequestMsg {
            is_connect: false,
            req_timestamp: now_ms() as i64,
        };
        let payload = encode_msg(&msg).map_err(|e| format!("编码挂断请求失败：{e}"))?;
        write_locked(&self.writer, FrameKind::VoiceCallRequest, &payload)
            .map_err(|e| format!("发送挂断请求失败：{e}"))
    }

    /// 语音通话当前是否已接通（本机麦克风正在发送）。
    pub fn is_voice_call_active(&self) -> bool {
        self.voice.is_active()
    }

    /// 通知被控端在会话结束时是否锁定桌面（参照 RustDesk 的 `lock-after-session-end`）。
    pub fn send_lock_after_session_end(&self, enabled: bool) -> Result<(), String> {
        let payload = encode_msg(&SessionOptionMsg {
            lock_after_session_end: Some(enabled),
            ..Default::default()
        })
        .map_err(|e| format!("编码会话选项失败：{e}"))?;
        write_locked(&self.writer, FrameKind::SessionOption, &payload)
            .map_err(|e| format!("发送会话选项失败：{e}"))
    }

    /// 通知被控端在被控端本机屏幕叠加显示主控端光标与名称
    /// （参照 RustDesk 的 `SessionOption.show_my_cursor` 白板覆盖层）。
    pub fn send_show_my_cursor(&self, enabled: bool) -> Result<(), String> {
        let payload = encode_msg(&SessionOptionMsg {
            show_my_cursor: Some(enabled),
            ..Default::default()
        })
        .map_err(|e| format!("编码显示我的光标选项失败：{e}"))?;
        write_locked(&self.writer, FrameKind::SessionOption, &payload)
            .map_err(|e| format!("发送显示我的光标选项失败：{e}"))
    }

    /// 请求阻止或恢复被控端本机用户输入（参照 RustDesk 的 `block-input` 选项）。
    ///
    /// 最终是否生效以被控端回发的 [`ClientEvent::BlockInputState`] 为准。
    pub fn send_block_input(&self, enabled: bool) -> Result<(), String> {
        let payload = encode_msg(&SessionOptionMsg {
            block_input: Some(enabled),
            ..Default::default()
        })
        .map_err(|e| format!("编码阻止用户输入选项失败：{e}"))?;
        write_locked(&self.writer, FrameKind::SessionOption, &payload)
            .map_err(|e| format!("发送阻止用户输入选项失败：{e}"))
    }

    /// 通知被控端开启/关闭「跟随远端光标」：光标跨显示器时自动切换当前查看的显示器
    /// （参照 RustDesk `follow-remote-cursor`）。
    pub fn send_follow_remote_cursor(&self, enabled: bool) -> Result<(), String> {
        let payload = encode_msg(&SessionOptionMsg {
            follow_remote_cursor: Some(enabled),
            ..Default::default()
        })
        .map_err(|e| format!("编码跟随远端光标选项失败：{e}"))?;
        write_locked(&self.writer, FrameKind::SessionOption, &payload)
            .map_err(|e| format!("发送跟随远端光标选项失败：{e}"))
    }

    /// 通知被控端开启/关闭「跟随远端窗口焦点」：前台窗口切到其他显示器时自动切换当前查看的显示器
    /// （参照 RustDesk `follow-remote-window`）。
    pub fn send_follow_remote_window(&self, enabled: bool) -> Result<(), String> {
        let payload = encode_msg(&SessionOptionMsg {
            follow_remote_window: Some(enabled),
            ..Default::default()
        })
        .map_err(|e| format!("编码跟随远端窗口选项失败：{e}"))?;
        write_locked(&self.writer, FrameKind::SessionOption, &payload)
            .map_err(|e| format!("发送跟随远端窗口选项失败：{e}"))
    }

    /// 向被控端发送一条文字聊天消息（参照 RustDesk 会话内文字聊天）。
    pub fn send_chat(&self, text: &str) -> Result<(), String> {
        let text = ChatMsg::sanitize(text)?;
        let payload =
            encode_msg(&ChatMsg { text }).map_err(|e| format!("编码聊天消息失败：{e}"))?;
        write_locked(&self.writer, FrameKind::Chat, &payload)
            .map_err(|e| format!("发送聊天消息失败：{e}"))
    }

    /// 向被控端发送文件管理器请求并等待对应响应。
    fn dir_request(&self, op: DirOp, path: &str) -> Result<DirResponse, String> {
        self.dir_request_with_target(op, path, "")
    }

    /// 向被控端发送带附加参数的文件管理器请求（重命名使用）。
    fn dir_request_with_target(
        &self,
        op: DirOp,
        path: &str,
        target: &str,
    ) -> Result<DirResponse, String> {
        let id = self.next_dir_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        lock_dir_waiters(&self.dir_waiters).insert(id, tx);
        let req = if target.is_empty() {
            DirRequest::new(id, op, path)
        } else {
            DirRequest::with_target(id, op, path, target)
        };
        let payload = match encode_msg(&req) {
            Ok(p) => p,
            Err(e) => {
                lock_dir_waiters(&self.dir_waiters).remove(&id);
                return Err(format!("编码文件管理器请求失败：{e}"));
            }
        };
        if let Err(e) = write_locked(&self.writer, FrameKind::DirRequest, &payload) {
            lock_dir_waiters(&self.dir_waiters).remove(&id);
            return Err(format!("发送文件管理器请求失败：{e}"));
        }
        match rx.recv_timeout(DIR_REQUEST_TIMEOUT) {
            Ok(resp) if resp.ok => Ok(resp),
            Ok(resp) => Err(resp.error.unwrap_or_else(|| "远程文件操作失败".to_string())),
            Err(_) => {
                lock_dir_waiters(&self.dir_waiters).remove(&id);
                Err("等待被控端文件管理器响应超时".to_string())
            }
        }
    }

    /// 获取被控端用户主目录并列出其内容。
    pub fn remote_home(&self) -> Result<DirResponse, String> {
        self.dir_request(DirOp::Home, "")
    }

    /// 列出被控端指定绝对路径目录。
    pub fn list_remote_dir(&self, path: &str) -> Result<DirResponse, String> {
        self.dir_request(DirOp::List, path)
    }

    /// 在被控端创建目录（`path` 为完整目标路径）。
    pub fn create_remote_dir(&self, path: &str) -> Result<DirResponse, String> {
        if path.trim().is_empty() {
            return Err("目录路径不能为空".to_string());
        }
        self.dir_request(DirOp::CreateDir, path)
    }

    /// 删除被控端文件或目录（`path` 为完整目标路径）。
    pub fn delete_remote_path(&self, path: &str) -> Result<DirResponse, String> {
        if path.trim().is_empty() {
            return Err("目标路径不能为空".to_string());
        }
        self.dir_request(DirOp::Delete, path)
    }

    /// 重命名被控端文件或目录（`new_name` 仅为新名称，不含路径）。
    pub fn rename_remote_path(&self, path: &str, new_name: &str) -> Result<DirResponse, String> {
        if path.trim().is_empty() {
            return Err("目标路径不能为空".to_string());
        }
        let name = new_name.trim();
        if name.is_empty() {
            return Err("新名称不能为空".to_string());
        }
        self.dir_request_with_target(DirOp::Rename, path, name)
    }

    /// 开始会话录制：录像保存到默认录像目录（`<用户目录>/Videos/RustDeskLocal`）。
    ///
    /// 参照 RustDesk 的 `session_record_screen(start=true)`：由主控端在本地保存远端画面，
    /// 需要被控端在认证结果中授予「会话录制」权限；未收到画面就停止不会产生空文件。
    pub fn start_recording(&self) -> Result<(), String> {
        self.start_recording_in(restdesk_platform::system::default_recording_dir())
    }

    /// 开始会话录制并指定保存目录（便于测试或自定义目录）。
    pub fn start_recording_in(&self, dir: impl Into<PathBuf>) -> Result<(), String> {
        if !self
            .permissions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .recording
        {
            return Err("被控端未授予会话录制权限".to_string());
        }
        self.recorder.start(
            dir.into(),
            self.info.device_id.clone(),
            RecordingDirection::Outgoing,
        )
    }

    /// 停止会话录制并等待后台写线程收尾，返回本次录像汇总。
    pub fn stop_recording(&self) -> Result<RecordingSummary, String> {
        self.recorder.stop()
    }

    /// 当前是否正在录制。
    pub fn is_recording(&self) -> bool {
        self.recorder.is_recording()
    }

    /// 主动断开连接（发送 Bye、关闭套接字并等待读线程退出），幂等。
    pub fn close(&mut self) {
        if self.stop.swap(true, Ordering::Relaxed) {
            return;
        }
        self.voice.hangup();
        // 清空等待表：正在等待被控端回复的上传/下载线程会立即收到“通道关闭”并退出
        lock_waiters(&self.file_waiters).clear();
        lock_dir_waiters(&self.dir_waiters).clear();
        lock_download_waiters(&self.download_waiters).clear();
        // 关闭全部端口转发通道并唤醒等待信用的本地转发线程
        self.port_forward.close_all();
        if let Ok(payload) = encode_msg(&ByeMsg {
            reason: "主控端主动断开".to_string(),
        }) {
            let mut w = lock_conn(&self.writer);
            let _ = w.write_frame(FrameKind::Bye, &payload);
            w.shutdown();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        // 断线或关闭窗口时自动收尾录像，避免留下未写入索引的损坏文件
        if let Ok(summary) = self.recorder.stop() {
            log::info!(
                "会话结束时自动停止录制：{} 个文件，{} 帧",
                summary.files.len(),
                summary.frames
            );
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

fn lock_mutex<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn write_locked(writer: &Mutex<Conn>, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    let mut w = lock_conn(writer);
    w.write_frame(kind, payload)
}

fn lock_dir_waiters(
    waiters: &Mutex<HashMap<u32, Sender<DirResponse>>>,
) -> MutexGuard<'_, HashMap<u32, Sender<DirResponse>>> {
    waiters.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_waiters(
    waiters: &Mutex<HashMap<u32, Sender<FileReply>>>,
) -> MutexGuard<'_, HashMap<u32, Sender<FileReply>>> {
    waiters.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_download_waiters(
    waiters: &Mutex<HashMap<u32, Sender<DownloadEvent>>>,
) -> MutexGuard<'_, HashMap<u32, Sender<DownloadEvent>>> {
    waiters.lock().unwrap_or_else(|e| e.into_inner())
}

/// 读线程收到 FileAccept / FileResult 后，把回复转交给正在发送该文件的后台线程。
fn dispatch_file_reply(
    waiters: &Mutex<HashMap<u32, Sender<FileReply>>>,
    id: u32,
    reply: FileReply,
) {
    if let Some(tx) = lock_waiters(waiters).get(&id) {
        let _ = tx.send(reply);
    }
}

/// 读线程收到下载相关帧后，把事件转交给对应下载线程；返回是否找到等待者。
fn dispatch_download(
    waiters: &Mutex<HashMap<u32, Sender<DownloadEvent>>>,
    id: u32,
    ev: DownloadEvent,
) -> bool {
    if let Some(tx) = lock_download_waiters(waiters).get(&id) {
        let _ = tx.send(ev);
        true
    } else {
        false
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

/// 计算用于断点续传校验的文件指纹（大小 + 修改时间 + 路径的 FNV-1a 哈希）。
pub fn file_fingerprint(path: &Path, size: u64) -> String {
    let mtime = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    let text = format!("{size}:{}:{}:{}", mtime.0, mtime.1, path.to_string_lossy());
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.as_bytes() {
        h = (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// 递归展开待发送路径为文件/目录任务（目录条目在前，子项按名称排序，限制总条目与层级）。
fn expand_send_path(
    path: &Path,
    relative_path: &str,
    depth: usize,
    jobs: &mut Vec<FileJob>,
    next_id: &AtomicU32,
) -> Result<(), String> {
    if jobs.len() >= MAX_SEND_JOBS {
        return Err(format!(
            "待发送的文件/目录超过 {MAX_SEND_JOBS} 项，请分批发送"
        ));
    }
    if depth > MAX_RELATIVE_DEPTH {
        return Err(format!("目录层级过深: {}", path.display()));
    }
    let meta = fs::metadata(path).map_err(|e| format!("无法读取文件 {}: {e}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("文件名无效: {}", path.display()))?
        .to_string();
    if meta.is_dir() {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        jobs.push(FileJob {
            id,
            path: None,
            name: name.clone(),
            size: 0,
            relative_path: relative_path.to_string(),
            is_dir: true,
            top_level: depth == 0,
            fingerprint: String::new(),
            dest_dir: String::new(),
        });
        let mut entries: Vec<_> = fs::read_dir(path)
            .map_err(|e| format!("无法读取目录 {}: {e}", path.display()))?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            let child = ent.path();
            let child_name = ent.file_name().to_string_lossy().to_string();
            if child_name.is_empty() {
                continue;
            }
            let child_rel = format!("{relative_path}/{child_name}");
            expand_send_path(&child, &child_rel, depth + 1, jobs, next_id)?;
        }
        Ok(())
    } else if meta.is_file() {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        jobs.push(FileJob {
            id,
            path: Some(path.to_path_buf()),
            name,
            size: meta.len(),
            relative_path: relative_path.to_string(),
            is_dir: false,
            top_level: depth == 0,
            fingerprint: file_fingerprint(path, meta.len()),
            dest_dir: String::new(),
        });
        Ok(())
    } else {
        Err(format!("不是普通文件或目录，无法发送: {}", path.display()))
    }
}

/// 是否已请求取消（保留标记直到传输线程清理）。
fn is_cancelled(cancelled: &Mutex<HashSet<u32>>, id: u32) -> bool {
    lock_mutex(cancelled).contains(&id)
}

/// 上传线程主循环：依次发送每个文件/目录；全部成功后（且 `to_clipboard = true`）通知被控端写入剪贴板。
#[allow(clippy::too_many_arguments)]
fn file_send_loop(
    writer: Arc<Mutex<Conn>>,
    tx: Sender<ClientEvent>,
    waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>>,
    mut receivers: HashMap<u32, Receiver<FileReply>>,
    stop: Arc<AtomicBool>,
    cancelled: Arc<Mutex<HashSet<u32>>>,
    jobs: Vec<FileJob>,
    to_clipboard: bool,
) {
    let mut all_ok = true;
    for job in jobs {
        let Some(rx) = receivers.remove(&job.id) else {
            continue;
        };
        if stop.load(Ordering::Relaxed) {
            let _ = tx.send(ClientEvent::FileTransfer(FileTransferUpdate::failed(
                job.id,
                job.name.clone(),
                0,
                job.size,
                "会话已断开",
            )));
            lock_waiters(&waiters).remove(&job.id);
            continue;
        }
        match send_one_file(&writer, &job, to_clipboard, &rx, &tx, &stop, &cancelled) {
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
        lock_mutex(&cancelled).remove(&job.id);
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

/// 发送单个文件/目录：FileOffer -> 等待 FileAccept -> 分块 FileChunk -> FileDone -> 等待 FileResult。
///
/// 成功返回被控端保存路径（可能为空），失败返回 `(已发送字节数, 错误说明)`。
#[allow(clippy::too_many_arguments)]
fn send_one_file(
    writer: &Mutex<Conn>,
    job: &FileJob,
    to_clipboard: bool,
    rx: &Receiver<FileReply>,
    tx: &Sender<ClientEvent>,
    stop: &AtomicBool,
    cancelled: &Mutex<HashSet<u32>>,
) -> Result<Option<String>, (u64, String)> {
    if is_cancelled(cancelled, job.id) {
        return Err((0, "已取消".to_string()));
    }
    // 1. 发送文件/目录元数据
    let offer = FileOffer {
        id: job.id,
        name: job.name.clone(),
        size: job.size,
        to_clipboard: to_clipboard && job.top_level,
        relative_path: job.relative_path.clone(),
        is_dir: job.is_dir,
        fingerprint: job.fingerprint.clone(),
        dest_dir: job.dest_dir.clone(),
    };
    let payload = encode_msg(&offer).map_err(|e| (0, format!("编码文件信息失败: {e}")))?;
    write_locked(writer, FrameKind::FileOffer, &payload)
        .map_err(|e| (0, format!("发送文件信息失败: {e}")))?;
    let _ = tx.send(ClientEvent::FileTransfer(FileTransferUpdate::progress(
        job.id,
        job.name.clone(),
        0,
        job.size,
    )));

    // 2. 等待被控端接受（含断点续传偏移）
    let offset = match wait_file_reply(rx, FILE_ACCEPT_TIMEOUT) {
        Ok(FileReply::Accept {
            accepted: true,
            offset,
            ..
        }) => offset,
        Ok(FileReply::Accept {
            accepted: false,
            reason,
            ..
        }) => {
            return Err((
                0,
                reason.unwrap_or_else(|| "被控端拒绝接收文件".to_string()),
            ));
        }
        Ok(FileReply::Result { .. }) => return Err((0, "被控端返回了意外的响应".to_string())),
        Err(e) => {
            return Err((
                0,
                if is_cancelled(cancelled, job.id) {
                    "已取消".into()
                } else {
                    e
                },
            ));
        }
    };

    // 目录条目没有数据块，直接发送完成通知
    if job.is_dir {
        let done = encode_msg(&FileDone { id: job.id })
            .map_err(|e| (0, format!("编码完成消息失败: {e}")))?;
        write_locked(writer, FrameKind::FileDone, &done)
            .map_err(|e| (0, format!("发送完成消息失败: {e}")))?;
        return match wait_file_reply(rx, FILE_RESULT_TIMEOUT) {
            Ok(FileReply::Result { ok: true, path, .. }) => Ok(path),
            Ok(FileReply::Result {
                ok: false, reason, ..
            }) => Err((
                0,
                reason.unwrap_or_else(|| "被控端创建目录失败".to_string()),
            )),
            Ok(FileReply::Accept { .. }) => Err((0, "被控端返回了意外的响应".to_string())),
            Err(e) => Err((
                0,
                if is_cancelled(cancelled, job.id) {
                    "已取消".into()
                } else {
                    e
                },
            )),
        };
    }

    // 3. 分块发送文件数据（offset 为被控端已存在的部分字节数）
    let Some(path) = job.path.as_ref() else {
        return Err((0, "缺少本地文件路径".to_string()));
    };
    if offset > job.size {
        return Err((0, format!("被控端续传偏移异常（{offset} > {}）", job.size)));
    }
    let mut file = File::open(path).map_err(|e| (0, format!("打开文件失败: {e}")))?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| (0, format!("定位续传偏移失败: {e}")))?;
    }
    let mut buf = vec![0u8; FILE_CHUNK_SIZE.min(MAX_FILE_CHUNK_DATA)];
    let mut transferred = offset;
    let mut last_report = offset;
    if offset > 0 {
        let _ = tx.send(ClientEvent::FileTransfer(FileTransferUpdate::progress(
            job.id,
            job.name.clone(),
            transferred,
            job.size,
        )));
    }
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err((transferred, "会话已断开".to_string()));
        }
        if is_cancelled(cancelled, job.id) {
            return Err((transferred, "已取消".to_string()));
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
    if is_cancelled(cancelled, job.id) {
        return Err((transferred, "已取消".to_string()));
    }
    let done = encode_msg(&FileDone { id: job.id })
        .map_err(|e| (transferred, format!("编码完成消息失败: {e}")))?;
    write_locked(writer, FrameKind::FileDone, &done)
        .map_err(|e| (transferred, format!("发送完成消息失败: {e}")))?;
    match wait_file_reply(rx, FILE_RESULT_TIMEOUT) {
        Ok(FileReply::Result { ok: true, path, .. }) => Ok(path),
        Ok(FileReply::Result {
            ok: false, reason, ..
        }) => Err((
            transferred,
            reason.unwrap_or_else(|| "被控端保存文件失败".to_string()),
        )),
        Ok(FileReply::Accept { .. }) => Err((transferred, "被控端返回了意外的响应".to_string())),
        Err(e) => Err((
            transferred,
            if is_cancelled(cancelled, job.id) {
                "已取消".into()
            } else {
                e
            },
        )),
    }
}

/// 下载线程主循环：发送 FilePull 请求 -> 接收 DownloadStart -> 追加写入 `.part` -> 完成后改名。
#[allow(clippy::too_many_arguments)]
fn download_loop(
    writer: Arc<Mutex<Conn>>,
    tx: Sender<ClientEvent>,
    waiters: Arc<Mutex<HashMap<u32, Sender<DownloadEvent>>>>,
    stop: Arc<AtomicBool>,
    cancelled: Arc<Mutex<HashSet<u32>>>,
    id: u32,
    mut req: FilePullRequest,
    rx: Receiver<DownloadEvent>,
    save_dir: PathBuf,
    local_relative: Option<PathBuf>,
) {
    let mut display_name = req
        .path
        .as_ref()
        .and_then(|p| Path::new(p).file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| format!("文件-{id}"));
    let mut transferred = 0u64;
    let mut total = 0u64;
    let mut part_for_cleanup: Option<PathBuf> = None;
    let result: Result<(PathBuf, u64), (u64, String)> = (|| {
        // 1. 解析本地映射目标（若调用方指定了保存目录下的相对路径）
        // 映射由调用方统一规划（如桌面端对同批顶层名称做冲突避让），这里直接采用，
        // 不再因目录条目并发创建父目录而二次改名。
        let mapped_target: Option<PathBuf> = local_relative
            .as_ref()
            .and_then(|p| sanitize_relative_path(&p.to_string_lossy()))
            .map(|rel| save_dir.join(rel));
        // 若保存目录已有同名的 .part，按已有长度请求续传
        let clean_guess =
            sanitize_file_name(&display_name).unwrap_or_else(|| format!("file-{id}.bin"));
        let probe_target = mapped_target
            .clone()
            .unwrap_or_else(|| unique_path(&save_dir, &clean_guess));
        let mut guess_part = probe_target.into_os_string();
        guess_part.push(".part");
        let guess_part = PathBuf::from(guess_part);
        req.offset = fs::metadata(&guess_part).map(|m| m.len()).unwrap_or(0);
        let payload = encode_msg(&req).map_err(|e| (0, format!("编码下载请求失败: {e}")))?;
        write_locked(&writer, FrameKind::FilePull, &payload)
            .map_err(|e| (0, format!("发送下载请求失败: {e}")))?;

        // 2. 等待 DownloadStart
        let (name, size, offset, relative_path, is_dir) = match rx.recv_timeout(FILE_ACCEPT_TIMEOUT)
        {
            Ok(DownloadEvent::Start {
                ok: true,
                name,
                size,
                offset,
                relative_path,
                is_dir,
                ..
            }) => (name, size, offset, relative_path, is_dir),
            Ok(DownloadEvent::Start {
                ok: false, reason, ..
            }) => {
                return Err((0, reason.unwrap_or_else(|| "被控端拒绝下载".to_string())));
            }
            Ok(DownloadEvent::Failed(e)) => return Err((0, e)),
            Ok(_) => return Err((0, "被控端返回了意外的响应".to_string())),
            Err(RecvTimeoutError::Timeout) => return Err((0, "等待被控端响应超时".to_string())),
            Err(RecvTimeoutError::Disconnected) => {
                return Err((
                    0,
                    if is_cancelled(&cancelled, id) {
                        "已取消".into()
                    } else {
                        "会话已断开".into()
                    },
                ));
            }
        };
        if !name.is_empty() {
            display_name = name.clone();
        }

        // 2.1 目录条目：在本地重建目录即可，无需接收数据块
        if is_dir {
            fs::create_dir_all(&save_dir).map_err(|e| (0, format!("创建保存目录失败: {e}")))?;
            let desired_rel = local_relative
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .filter(|s| !s.trim().is_empty())
                .or_else(|| Some(relative_path).filter(|s| !s.trim().is_empty()))
                .and_then(|s| sanitize_relative_path(&s))
                .or_else(|| sanitize_file_name(&display_name).map(PathBuf::from));
            let target = if let Some(mapped) = mapped_target {
                mapped
            } else if let Some(rel) = desired_rel {
                save_dir.join(rel)
            } else {
                save_dir.join(format!("dir-{id}"))
            };
            fs::create_dir_all(&target).map_err(|e| (0, format!("创建本地目录失败: {e}")))?;
            let shown = target
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| display_name.clone());
            let _ = tx.send(ClientEvent::FileTransfer(
                FileTransferUpdate::download_success(id, shown, 0, target.clone()),
            ));
            return Ok((target, 0));
        }

        total = size;
        let final_path = if let Some(mapped) = mapped_target {
            mapped
        } else if let Some(rel) = sanitize_relative_path(&relative_path) {
            let desired = save_dir.join(rel);
            if desired.exists() {
                match (
                    desired.parent(),
                    desired.file_name().and_then(|s| s.to_str()),
                ) {
                    (Some(parent), Some(name)) => unique_path(parent, name),
                    _ => desired,
                }
            } else {
                desired
            }
        } else {
            let clean =
                sanitize_file_name(&display_name).unwrap_or_else(|| format!("file-{id}.bin"));
            unique_path(&save_dir, &clean)
        };
        fs::create_dir_all(final_path.parent().unwrap_or(&save_dir))
            .map_err(|e| (0, format!("创建保存目录失败: {e}")))?;
        let mut part_os = final_path.as_os_str().to_os_string();
        part_os.push(".part");
        let part_path = PathBuf::from(part_os);
        part_for_cleanup = Some(part_path.clone());

        // 3. 打开（或续写）本地 .part 文件
        let local_len = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        if local_len < offset {
            // 本机缺少被控端起始偏移之前的数据，无法拼接
            let cancel = encode_msg(&FileCancel {
                id,
                reason: "本机断点数据缺失".to_string(),
            });
            if let Ok(bytes) = cancel {
                let _ = write_locked(&writer, FrameKind::FileCancel, &bytes);
            }
            return Err((0, "本机断点数据缺失，无法续传".to_string()));
        }
        let mut file = if offset > 0 && local_len >= offset {
            let mut f = OpenOptions::new()
                .write(true)
                .open(&part_path)
                .map_err(|e| (0, format!("打开临时文件失败: {e}")))?;
            f.set_len(offset)
                .map_err(|e| (0, format!("截断续传文件失败: {e}")))?;
            f.seek(SeekFrom::Start(offset))
                .map_err(|e| (0, format!("定位续传偏移失败: {e}")))?;
            f
        } else {
            File::create(&part_path).map_err(|e| (0, format!("创建临时文件失败: {e}")))?
        };
        transferred = offset;
        let _ = tx.send(ClientEvent::FileTransfer(
            FileTransferUpdate::download_progress(id, display_name.clone(), transferred, total),
        ));

        // 4. 循环接收数据块并写入
        let mut last_report = transferred;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err((transferred, "会话已断开".to_string()));
            }
            if is_cancelled(&cancelled, id) {
                return Err((transferred, "已取消".to_string()));
            }
            match rx.recv_timeout(DOWNLOAD_STREAM_TIMEOUT) {
                Ok(DownloadEvent::Chunk(data)) => {
                    if transferred.saturating_add(data.len() as u64) > total {
                        return Err((transferred, "下载数据超出声明大小".to_string()));
                    }
                    file.write_all(&data)
                        .map_err(|e| (transferred, format!("写入文件失败: {e}")))?;
                    transferred += data.len() as u64;
                    if transferred - last_report >= FILE_PROGRESS_STEP {
                        last_report = transferred;
                        let _ = tx.send(ClientEvent::FileTransfer(
                            FileTransferUpdate::download_progress(
                                id,
                                display_name.clone(),
                                transferred,
                                total,
                            ),
                        ));
                    }
                }
                Ok(DownloadEvent::Done) => break,
                Ok(DownloadEvent::Failed(e)) => return Err((transferred, e)),
                Ok(DownloadEvent::Start { .. }) => {}
                Err(RecvTimeoutError::Timeout) => {
                    return Err((transferred, "等待下载数据超时".to_string()));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err((
                        transferred,
                        if is_cancelled(&cancelled, id) {
                            "已取消".into()
                        } else {
                            "会话已断开".into()
                        },
                    ));
                }
            }
        }
        file.flush().ok();
        drop(file);
        if transferred != total {
            return Err((
                transferred,
                format!("下载大小不匹配（收到 {transferred} 字节，远端 {total} 字节）"),
            ));
        }
        // 5. 完成后改名（若期间出现同名文件则重新避让）
        let mut dest = final_path;
        if dest.exists() {
            if let (Some(parent), Some(name)) =
                (dest.parent(), dest.file_name().and_then(|s| s.to_str()))
            {
                dest = unique_path(parent, name);
            }
        }
        if let Err(e) = fs::rename(&part_path, &dest) {
            return Err((transferred, format!("保存下载文件失败: {e}")));
        }
        Ok((dest, total))
    })();

    // 收尾：清理等待者/取消标记；失败时删除临时文件
    lock_download_waiters(&waiters).remove(&id);
    lock_mutex(&cancelled).remove(&id);
    match result {
        Ok((path, size)) => {
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or(display_name);
            let _ = tx.send(ClientEvent::FileTransfer(
                FileTransferUpdate::download_success(id, name, size, path),
            ));
        }
        Err((done, err)) => {
            // 取消时清理本次写入的 .part 临时文件；其他失败保留 .part 供下次续传
            if err == "已取消" {
                if let Some(part) = part_for_cleanup {
                    let _ = fs::remove_file(part);
                }
            }
            let _ = tx.send(ClientEvent::FileTransfer(
                FileTransferUpdate::download_failed(id, display_name, done, total, err),
            ));
        }
    }
    log::debug!("下载线程已退出（id={id}）");
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 按统一顺序构造多格式剪贴板条目（文本、RTF、HTML、SVG、Excel XML 与可选 PNG 图片）。
fn build_clipboard_entries(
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
        let (w, h) = restdesk_client_image_dimensions(png);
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

/// 从 PNG 头部读取宽高，非法 PNG 返回 `(0, 0)`。
fn restdesk_client_image_dimensions(png: &[u8]) -> (u32, u32) {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if png.len() >= 24 && &png[0..8] == SIG && &png[12..16] == b"IHDR" {
        (
            u32::from_be_bytes([png[16], png[17], png[18], png[19]]),
            u32::from_be_bytes([png[20], png[21], png[22], png[23]]),
        )
    } else {
        (0, 0)
    }
}

/// 解码 MultiClipboards 消息为界面可直接使用的多格式内容。
fn decode_multi_clipboards(msg: MultiClipboardsMsg) -> Option<MultiClipboardsContent> {
    let decoded = match msg.decoded() {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!("忽略非法或损坏的多格式剪贴板消息: {e}");
            return None;
        }
    };
    let mut content = MultiClipboardsContent::default();
    for entry in decoded {
        match entry.format {
            ClipboardFormat::Text => content.text = String::from_utf8(entry.content).ok(),
            ClipboardFormat::Html => content.html = String::from_utf8(entry.content).ok(),
            ClipboardFormat::Rtf => content.rtf = String::from_utf8(entry.content).ok(),
            ClipboardFormat::ImageSvg => content.svg = String::from_utf8(entry.content).ok(),
            ClipboardFormat::ImagePng => {
                content.image_width = entry.width;
                content.image_height = entry.height;
                content.image_png = Some(entry.content);
            }
            ClipboardFormat::ImageRgba => {
                if content.image_png.is_none() {
                    content.image_png =
                        restdesk_platform::rgba_to_png(&entry.content, entry.width, entry.height);
                    content.image_width = entry.width;
                    content.image_height = entry.height;
                }
            }
            ClipboardFormat::Special => {
                if entry.special_name == CLIPBOARD_FORMAT_EXCEL_XML {
                    content.excel_xml = String::from_utf8(entry.content).ok();
                }
            }
        }
    }
    if content.is_empty() {
        None
    } else {
        Some(content)
    }
}

/// 后台读线程：收帧、收剪贴板（文本/图片/文件列表）、收显示器/隐私屏/下载事件与心跳应答，
/// 并每隔 [`PING_INTERVAL`] 发送一次 Ping。
fn reader_loop(
    mut conn: Conn,
    writer: Arc<Mutex<Conn>>,
    tx: Sender<ClientEvent>,
    stop: Arc<AtomicBool>,
    waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>>,
    dir_waiters: Arc<Mutex<HashMap<u32, Sender<DirResponse>>>>,
    download_waiters: Arc<Mutex<HashMap<u32, Sender<DownloadEvent>>>>,
    port_forward: PortForwardClient,
    switch_back_allowed: Arc<AtomicBool>,
    recorder: RecorderSwitch,
    voice: Arc<VoiceCallState>,
    permissions: Arc<RwLock<Permissions>>,
    mut current_display: u32,
    video_codec_runtime: Arc<Mutex<VideoCodecRuntime>>,
    terminal_service_id: Arc<RwLock<String>>,
    conn_type: ConnType,
) {
    let mut last_data = Instant::now();
    let mut last_ping = Instant::now();
    let mut clipboard_chunks = ClipboardChunkReassembler::new();
    // 当前正在观看的显示器信息，用于判断热插拔后是否需要重建采集源
    let mut current_info: Option<DisplayInfo> = None;
    let mut video_decoder: Option<VideoDecoderSlot> = None;
    let mut fallback_requested = false;
    let mut seen_codec_generation = lock_mutex(&video_codec_runtime).generation;
    while !stop.load(Ordering::Relaxed) {
        match conn.read_frame() {
            Ok((kind, payload)) => {
                last_data = Instant::now();
                match kind {
                    FrameKind::VideoFrame => match decode_video_payload(&payload) {
                        Ok(frame) => {
                            let (generation, active_codec, accepted) = {
                                let runtime = lock_mutex(&video_codec_runtime);
                                (
                                    runtime.generation,
                                    runtime.active,
                                    runtime.accepts(frame.codec),
                                )
                            };
                            if generation != seen_codec_generation {
                                // 主控端刚调整了编码偏好：允许新编码重新尝试，重置回退标记
                                seen_codec_generation = generation;
                                fallback_requested = false;
                            }
                            // 只接受当前生效或已通告的编码格式（JPEG 可在任意时刻作为回退）；
                            // 否则按异常帧忽略并请求回退
                            if !accepted {
                                log::warn!(
                                    "收到未协商的视频编码 {:?}（当前生效 {:?}），忽略该帧",
                                    frame.codec,
                                    active_codec
                                );
                                if !fallback_requested {
                                    fallback_requested = true;
                                    let _ =
                                        write_locked(&writer, FrameKind::VideoCodecRequest, b"");
                                }
                                continue;
                            }
                            let codec_changed = {
                                let mut runtime = lock_mutex(&video_codec_runtime);
                                runtime.on_frame_codec(frame.codec)
                            };
                            if codec_changed {
                                fallback_requested = false;
                                log::info!("主控端视频编码已切换为 {}", frame.codec.name());
                                if tx
                                    .send(ClientEvent::VideoCodecChanged(frame.codec))
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            match decode_incoming_frame(frame, &mut video_decoder) {
                                Ok(Some(owned)) => {
                                    // 录制开启时先投递到后台写线程，再交给界面消费
                                    recorder.write_frame(&owned, current_display);
                                    if tx.send(ClientEvent::Frame(owned)).is_err() {
                                        // 接收端已丢弃，无人消费事件，主动退出
                                        break;
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => {
                                    log::warn!("视频帧解码失败（帧序号 {}）: {e}", frame.seq);
                                    video_decoder = None;
                                    // 仅在首次失败时请求被控端回退 JPEG，避免逐帧刷请求
                                    if !fallback_requested {
                                        fallback_requested = true;
                                        if let Err(e) =
                                            write_locked(&writer, FrameKind::VideoCodecRequest, b"")
                                        {
                                            log::debug!("发送视频编码回退请求失败: {e}");
                                        }
                                    }
                                }
                            }
                        }
                        Err(e) => log::debug!("收到非法的视频帧负载: {e}"),
                    },
                    FrameKind::PortForwardChannel => {
                        if let Ok(msg) = decode_msg::<PortForwardChannel>(&payload) {
                            port_forward.dispatch(msg);
                        }
                    }
                    FrameKind::BackNotification => {
                        if let Ok(msg) = decode_msg::<BackNotificationMsg>(&payload) {
                            log::info!(
                                "被控端阻止用户输入回执：{:?} {}",
                                msg.block_input_state,
                                msg.details
                            );
                            if tx
                                .send(ClientEvent::BlockInputState {
                                    state: msg.block_input_state,
                                    details: msg.details,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    FrameKind::VirtualDisplay => {
                        if let Ok(msg) = decode_msg::<VirtualDisplayMsg>(&payload) {
                            log::info!(
                                "被控端虚拟显示器回执：display={} on={} ok={} count={} error={}",
                                msg.display,
                                msg.on,
                                msg.ok,
                                msg.count,
                                msg.error
                            );
                            if tx
                                .send(ClientEvent::VirtualDisplay {
                                    display: msg.display,
                                    on: msg.on,
                                    ok: msg.ok,
                                    count: msg.count,
                                    error: msg.error,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    FrameKind::PermissionInfo => {
                        if let Ok(msg) = decode_msg::<PermissionInfoMsg>(&payload) {
                            let mut guard = permissions.write().unwrap_or_else(|e| e.into_inner());
                            let changed = *guard != msg.permissions;
                            *guard = msg.permissions;
                            drop(guard);
                            if changed {
                                // 参照 RustDesk：被控端实时收回录制权限时，立即停止主控端已开启的录制
                                if !msg.permissions.recording && recorder.is_recording() {
                                    match recorder.stop() {
                                        Ok(summary) => log::info!(
                                            "被控端收回会话录制权限，已停止录制（{} 帧，{} 个文件）",
                                            summary.frames,
                                            summary.files.len()
                                        ),
                                        Err(e) => log::warn!("收回录制权限后停止录制失败: {e}"),
                                    }
                                }
                                if tx
                                    .send(ClientEvent::PermissionsChanged(msg.permissions))
                                    .is_err()
                                {
                                    break;
                                }
                                // 参照 RustDesk：文件传输会话中文件权限被收回时立即结束会话
                                if conn_type == ConnType::FileTransfer
                                    && !msg.permissions.file_transfer
                                {
                                    log::info!("被控端已收回文件传输权限，断开文件传输会话");
                                    let _ = tx.send(ClientEvent::Disconnected(
                                        "被控端已收回文件传输权限".to_string(),
                                    ));
                                    stop.store(true, Ordering::Relaxed);
                                    // 立即关闭底层连接，通知被控端释放会话占位
                                    lock_conn(&writer).shutdown();
                                    conn.shutdown();
                                    break;
                                }
                            }
                        }
                    }
                    FrameKind::SwitchBack => {
                        // 仅切换回连建立的会话允许一次切回，未授权或重复请求直接忽略
                        if switch_back_allowed.swap(false, Ordering::SeqCst) {
                            log::info!("收到切回控制端请求");
                            if tx.send(ClientEvent::SwitchBack).is_err() {
                                break;
                            }
                        } else {
                            log::warn!("忽略未授权或重复的切回控制端请求");
                        }
                    }
                    FrameKind::CursorPosition => {
                        if let Ok(msg) = decode_msg::<CursorPositionMsg>(&payload) {
                            if tx
                                .send(ClientEvent::CursorPosition {
                                    x: msg.x,
                                    y: msg.y,
                                    visible: msg.visible,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    FrameKind::CursorData => {
                        if let Ok(msg) = decode_msg::<CursorDataMsg>(&payload) {
                            if msg.is_valid() {
                                if tx.send(ClientEvent::CursorData(msg)).is_err() {
                                    break;
                                }
                            } else {
                                log::debug!("忽略非法远端光标形状: id={:#x}", msg.id);
                            }
                        }
                    }
                    FrameKind::Chat => {
                        if let Ok(msg) = decode_msg::<ChatMsg>(&payload) {
                            if let Ok(text) = ChatMsg::sanitize(&msg.text) {
                                let _ = tx.send(ClientEvent::Chat(text));
                            }
                        }
                    }
                    FrameKind::TerminalResponse => {
                        match decode_msg::<TerminalResponseMsg>(&payload) {
                            Ok(mut msg) => {
                                if let TerminalResponseMsg::Opened(opened) = &msg {
                                    if opened.success && !opened.service_id.is_empty() {
                                        *terminal_service_id
                                            .write()
                                            .unwrap_or_else(|e| e.into_inner()) =
                                            opened.service_id.clone();
                                    }
                                }
                                if let TerminalResponseMsg::Data(data) = &mut msg {
                                    if data.compressed {
                                        match decompress_terminal_data(&data.data) {
                                            Ok(raw) => {
                                                data.data = raw;
                                                data.compressed = false;
                                            }
                                            Err(e) => {
                                                log::warn!("终端输出解压失败: {e}");
                                                continue;
                                            }
                                        }
                                    }
                                }
                                if tx.send(ClientEvent::Terminal(msg)).is_err() {
                                    break;
                                }
                            }
                            Err(e) => log::debug!("解析终端响应失败: {e}"),
                        }
                    }
                    FrameKind::SystemAction => {
                        if let Ok(msg) = decode_msg::<SystemActionMsg>(&payload) {
                            let _ = tx.send(ClientEvent::SystemAction {
                                action: msg.action,
                                ok: msg.ok,
                                error: msg.error,
                            });
                        }
                    }
                    FrameKind::AudioFormat => {
                        if let Ok(msg) = decode_msg::<AudioFormatMsg>(&payload) {
                            if msg.is_supported() {
                                if tx
                                    .send(ClientEvent::AudioFormat {
                                        sample_rate: msg.sample_rate,
                                        channels: msg.channels,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            } else {
                                log::debug!(
                                    "忽略不支持的远程音频格式: {} Hz / {} 声道",
                                    msg.sample_rate,
                                    msg.channels
                                );
                            }
                        }
                    }
                    FrameKind::AudioFrame => {
                        if payload.is_empty() || payload.len() > MAX_AUDIO_FRAME_DATA {
                            log::debug!("忽略非法的远程音频帧（{} 字节）", payload.len());
                        } else if tx.send(ClientEvent::AudioFrame(payload)).is_err() {
                            // 接收端已丢弃，无人消费事件，主动退出
                            break;
                        }
                    }
                    FrameKind::VoiceCallResponse => {
                        if let Ok(msg) = decode_msg::<VoiceCallResponseMsg>(&payload) {
                            if msg.accepted {
                                voice.accept(&writer);
                            } else {
                                voice.hangup();
                            }
                            let _ = tx.send(ClientEvent::VoiceCallResponse {
                                accepted: msg.accepted,
                                req_timestamp: msg.req_timestamp,
                            });
                        }
                    }
                    FrameKind::VoiceCallRequest => {
                        if let Ok(msg) = decode_msg::<VoiceCallRequestMsg>(&payload) {
                            if !msg.is_connect {
                                let was_active = voice.is_active();
                                voice.hangup();
                                if was_active {
                                    log::info!("被控端已挂断语音通话");
                                }
                                let _ = tx.send(ClientEvent::VoiceCallEnded);
                            }
                        }
                    }
                    FrameKind::MultiClipboards => {
                        if let Ok(msg) = decode_msg::<MultiClipboardsMsg>(&payload) {
                            if let Some(content) = decode_multi_clipboards(msg) {
                                let _ = tx.send(ClientEvent::Clipboards(content));
                            }
                        }
                    }
                    FrameKind::ClipboardChunk => match clipboard_chunks.accept(&payload) {
                        Ok(Some(data)) => {
                            if let Ok(msg) = decode_msg::<MultiClipboardsMsg>(&data) {
                                if let Some(content) = decode_multi_clipboards(msg) {
                                    let _ = tx.send(ClientEvent::Clipboards(content));
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(e) => log::debug!("丢弃非法剪贴板分块: {e}"),
                    },
                    FrameKind::ClipboardRemoteFiles => {
                        if let Ok(msg) = decode_msg::<RemoteClipboardFiles>(&payload) {
                            let _ = tx.send(ClientEvent::RemoteClipboardFiles {
                                batch: msg.batch,
                                files: msg.files,
                            });
                        }
                    }
                    FrameKind::Pong => {
                        if let Ok(pong) = decode_msg::<PongMsg>(&payload) {
                            let rtt = now_ms().saturating_sub(pong.ts_ms) as u32;
                            let _ = tx.send(ClientEvent::Latency(rtt));
                        }
                    }
                    FrameKind::TestDelay => {
                        // 被控端发来的延迟探针立即原样回显，使其能测量视频帧之前的队列延迟。
                        if let Ok(probe) = decode_msg::<TestDelayMsg>(&payload) {
                            if !probe.from_client {
                                // 探针携带被控端最近测得的延迟与目标码率（参照 RustDesk
                                // `handle_test_delay` 更新画质状态），供质量监测面板显示。
                                let _ = tx.send(ClientEvent::QualityStatus {
                                    delay_ms: probe.last_delay,
                                    target_bitrate: probe.target_bitrate,
                                });
                                if let Ok(bytes) = encode_msg(&probe) {
                                    let _ = write_locked(&writer, FrameKind::TestDelay, &bytes);
                                }
                            }
                        }
                    }
                    FrameKind::Privacy => {
                        if let Ok(msg) = decode_msg::<PrivacyMsg>(&payload) {
                            let _ = tx.send(ClientEvent::Privacy(msg.enabled));
                            let _ = tx.send(ClientEvent::PrivacyState {
                                enabled: msg.enabled,
                                input_locked: msg.input_locked,
                                message: msg.message,
                            });
                        }
                    }
                    FrameKind::Display => {
                        if let Ok(msg) = decode_msg::<DisplayMsg>(&payload) {
                            let info = msg.to_info();
                            if info.width > 0 && info.height > 0 {
                                current_display = info.index;
                                current_info = Some(info.clone());
                                let _ = tx.send(ClientEvent::Display(info));
                            }
                        }
                    }
                    FrameKind::FollowCurrentDisplay => {
                        if let Ok(msg) = decode_msg::<FollowCurrentDisplayMsg>(&payload) {
                            if tx
                                .send(ClientEvent::FollowCurrentDisplay(msg.display))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    FrameKind::DisplayList => {
                        if let Ok(msg) = decode_msg::<DisplayListMsg>(&payload) {
                            if !msg.displays.is_empty() {
                                let list = msg.displays;
                                let _ = tx.send(ClientEvent::DisplayList(list.clone()));
                                let mut request_index: Option<u32> = None;
                                if current_display == ALL_DISPLAYS_INDEX {
                                    // 合并视图受任意显示器几何变化影响，需要重建
                                    if current_info.is_some() {
                                        request_index = Some(ALL_DISPLAYS_INDEX);
                                    }
                                } else if let Some(info) =
                                    list.iter().find(|d| d.index == current_display)
                                {
                                    // 当前显示器仍存在：几何/名称变化时刷新采集源
                                    let changed = current_info.as_ref().is_none_or(|old| {
                                        old.width != info.width
                                            || old.height != info.height
                                            || old.origin_x != info.origin_x
                                            || old.origin_y != info.origin_y
                                            || old.name != info.name
                                    });
                                    if changed {
                                        request_index = Some(info.index);
                                    }
                                } else {
                                    // 当前显示器已移除：回退到主显示器或列表首项
                                    let fallback = list
                                        .iter()
                                        .find(|d| d.primary)
                                        .or_else(|| list.first())
                                        .map(|d| d.index);
                                    if let Some(idx) = fallback {
                                        current_display = idx;
                                        request_index = Some(idx);
                                    }
                                }
                                if let Some(idx) = request_index {
                                    if let Ok(bytes) = encode_msg(&DisplayMsg::request(idx)) {
                                        let _ = write_locked(&writer, FrameKind::Display, &bytes);
                                    }
                                }
                            }
                        }
                    }
                    FrameKind::DirResponse => {
                        if let Ok(msg) = decode_msg::<DirResponse>(&payload) {
                            if let Some(tx_reply) = lock_dir_waiters(&dir_waiters).remove(&msg.id) {
                                let _ = tx_reply.send(msg);
                            }
                        }
                    }
                    FrameKind::FileAccept => {
                        if let Ok(msg) = decode_msg::<FileAccept>(&payload) {
                            dispatch_file_reply(
                                &waiters,
                                msg.id,
                                FileReply::Accept {
                                    accepted: msg.accepted,
                                    reason: msg.reason,
                                    offset: msg.offset,
                                },
                            );
                        }
                    }
                    FrameKind::FileResult => {
                        if let Ok(msg) = decode_msg::<FileResult>(&payload) {
                            let reason = msg.reason.clone();
                            let delivered = {
                                let map = lock_waiters(&waiters);
                                if let Some(tx_reply) = map.get(&msg.id) {
                                    let _ = tx_reply.send(FileReply::Result {
                                        ok: msg.ok,
                                        path: msg.path,
                                        reason: msg.reason,
                                    });
                                    true
                                } else {
                                    false
                                }
                            };
                            if !delivered {
                                // 不是上传任务的回执时按下载失败处理
                                if !msg.ok {
                                    dispatch_download(
                                        &download_waiters,
                                        msg.id,
                                        DownloadEvent::Failed(
                                            reason.unwrap_or_else(|| "被控端下载失败".to_string()),
                                        ),
                                    );
                                } else {
                                    dispatch_download(
                                        &download_waiters,
                                        msg.id,
                                        DownloadEvent::Done,
                                    );
                                }
                            }
                        }
                    }
                    FrameKind::DownloadStart => {
                        if let Ok(msg) = decode_msg::<DownloadStart>(&payload) {
                            dispatch_download(
                                &download_waiters,
                                msg.id,
                                DownloadEvent::Start {
                                    ok: msg.ok,
                                    name: msg.name,
                                    size: msg.size,
                                    offset: msg.offset,
                                    relative_path: msg.relative_path,
                                    is_dir: msg.is_dir,
                                    reason: msg.reason,
                                },
                            );
                        }
                    }
                    FrameKind::FileChunk => match decode_file_chunk(&payload) {
                        Ok((id, data)) => {
                            dispatch_download(&download_waiters, id, DownloadEvent::Chunk(data));
                        }
                        Err(e) => log::debug!("收到非法的下载文件块: {e}"),
                    },
                    FrameKind::FileDone => {
                        if let Ok(msg) = decode_msg::<FileDone>(&payload) {
                            dispatch_download(&download_waiters, msg.id, DownloadEvent::Done);
                        }
                    }
                    FrameKind::Bye => {
                        let reason = decode_msg::<ByeMsg>(&payload)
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
            if let Ok(payload) = encode_msg(&ping) {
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
    voice.hangup();
    port_forward.close_all();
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
            ConnectError::Auth(AuthFail::EncryptionMismatch),
            ConnectError::Protocol("x".into()),
        ];
        for c in &cases {
            let msg = c.zh_message();
            assert!(!msg.is_empty());
            assert_eq!(format!("{c}"), msg);
            let _: &dyn std::error::Error = c;
        }
        assert!(
            ConnectError::Auth(AuthFail::Busy)
                .zh_message()
                .contains("其他主控端")
        );
        assert!(
            ConnectError::Auth(AuthFail::EncryptionMismatch)
                .zh_message()
                .contains("加密")
        );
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
    fn 连接参数默认超时与加密模式() {
        let opts = ConnectOptions::new("127.0.0.1:21118".parse().unwrap(), "123456", "测试主控端");
        assert_eq!(opts.connect_timeout, DEFAULT_CONNECT_TIMEOUT);
        assert_eq!(opts.password, "123456");
        assert_eq!(opts.client_name, "测试主控端");
        assert_eq!(opts.encryption, EncryptionMode::Preferred);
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
        assert!(
            matches!(err, ConnectError::Io(_) | ConnectError::Timeout),
            "{err:?}"
        );
    }

    #[test]
    fn 文件传输更新构造与完成状态() {
        let p = FileTransferUpdate::progress(3, "a.bin", 10, 100);
        assert_eq!(
            (p.id, p.transferred, p.total, p.finished, p.ok),
            (3, 10, 100, false, false)
        );
        assert_eq!(p.direction, TransferDirection::Upload);
        assert!(p.error.is_none());
        assert!(p.remote_path.is_none());
        assert!(p.local_path.is_none());

        let s = FileTransferUpdate::success(3, "a.bin", 100, Some(r"D:\recv\a.bin".into()));
        assert!(s.finished && s.ok);
        assert_eq!(s.transferred, 100);
        assert_eq!(s.direction, TransferDirection::Upload);
        assert_eq!(s.remote_path.as_deref(), Some(r"D:\recv\a.bin"));
        assert!(s.error.is_none());

        let f = FileTransferUpdate::failed(3, "a.bin", 40, 100, "连接已断开");
        assert!(f.finished && !f.ok);
        assert_eq!(f.transferred, 40);
        assert_eq!(f.error.as_deref(), Some("连接已断开"));
        assert!(f.remote_path.is_none());

        let dp = FileTransferUpdate::download_progress(4, "b.bin", 5, 50);
        assert_eq!(dp.direction, TransferDirection::Download);
        assert!(!dp.finished && !dp.ok);
        let ds =
            FileTransferUpdate::download_success(4, "b.bin", 50, PathBuf::from(r"D:\dl\b.bin"));
        assert_eq!(ds.direction, TransferDirection::Download);
        assert!(ds.finished && ds.ok);
        assert_eq!(ds.local_path.as_deref(), Some(Path::new(r"D:\dl\b.bin")));
        assert!(ds.remote_path.is_none());
        let df = FileTransferUpdate::download_failed(4, "b.bin", 5, 50, "已取消");
        assert_eq!(df.direction, TransferDirection::Download);
        assert!(df.finished && !df.ok);
        assert_eq!(df.error.as_deref(), Some("已取消"));
        assert!(df.local_path.is_none());

        // 便于日志/界面直接调试输出
        assert!(format!("{p:?}").contains("a.bin"));
    }

    #[test]
    fn 等待文件回复的超时与通道关闭() {
        let (tx, rx) = mpsc::channel::<FileReply>();
        tx.send(FileReply::Accept {
            accepted: true,
            reason: None,
            offset: 7,
        })
        .unwrap();
        match wait_file_reply(&rx, Duration::from_millis(200)) {
            Ok(FileReply::Accept {
                accepted: true,
                offset,
                ..
            }) => assert_eq!(offset, 7),
            other => panic!("意外回复: {other:?}"),
        }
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
        let waiters: Arc<Mutex<HashMap<u32, Sender<FileReply>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();
        lock_waiters(&waiters).insert(9, tx);
        // 未登记的编号不会 panic
        dispatch_file_reply(
            &waiters,
            100,
            FileReply::Accept {
                accepted: false,
                reason: None,
                offset: 0,
            },
        );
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
        dispatch_file_reply(
            &waiters,
            9,
            FileReply::Accept {
                accepted: true,
                reason: None,
                offset: 0,
            },
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn 下载事件分发只在存在等待者时返回真() {
        let waiters: Arc<Mutex<HashMap<u32, Sender<DownloadEvent>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel();
        lock_download_waiters(&waiters).insert(5, tx);
        assert!(dispatch_download(
            &waiters,
            5,
            DownloadEvent::Chunk(vec![1, 2, 3])
        ));
        assert!(!dispatch_download(&waiters, 6, DownloadEvent::Done));
        match rx.try_recv().unwrap() {
            DownloadEvent::Chunk(d) => assert_eq!(d, vec![1, 2, 3]),
            other => panic!("意外事件: {other:?}"),
        }
    }

    #[test]
    fn 展开目录为目录条目与相对路径文件列表() {
        let dir = std::env::temp_dir().join(format!("restdesk-expand-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sub = dir.join("folder").join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(dir.join("folder").join("empty")).unwrap();
        fs::write(dir.join("folder").join("a.txt"), b"hello").unwrap();
        fs::write(sub.join("b.txt"), b"world!").unwrap();
        fs::write(dir.join("top.bin"), b"123").unwrap();

        let next = AtomicU32::new(1);
        let mut jobs = Vec::new();
        expand_send_path(&dir.join("folder"), "folder", 0, &mut jobs, &next).unwrap();
        expand_send_path(&dir.join("top.bin"), "top.bin", 0, &mut jobs, &next).unwrap();

        let rels: Vec<_> = jobs.iter().map(|j| j.relative_path.as_str()).collect();
        assert_eq!(
            rels,
            vec![
                "folder",
                "folder/a.txt",
                "folder/empty",
                "folder/sub",
                "folder/sub/b.txt",
                "top.bin"
            ]
        );
        let dirs: Vec<_> = jobs
            .iter()
            .filter(|j| j.is_dir)
            .map(|j| j.relative_path.as_str())
            .collect();
        assert_eq!(dirs, vec!["folder", "folder/empty", "folder/sub"]);
        let file_job = jobs
            .iter()
            .find(|j| j.relative_path == "folder/sub/b.txt")
            .unwrap();
        assert_eq!(file_job.name, "b.txt");
        assert_eq!(file_job.size, 6);
        assert!(!file_job.fingerprint.is_empty());
        assert!(jobs.iter().map(|j| j.id).collect::<HashSet<_>>().len() == jobs.len());

        // 不存在的路径报错
        let mut bad = Vec::new();
        assert!(expand_send_path(&dir.join("missing"), "missing", 0, &mut bad, &next).is_err());
        // 超过层级限制报错
        let mut deep = Vec::new();
        assert!(
            expand_send_path(
                &dir.join("folder"),
                "folder",
                MAX_RELATIVE_DEPTH + 1,
                &mut deep,
                &next
            )
            .is_err()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn 文件指纹随内容大小与路径变化() {
        let dir = std::env::temp_dir().join(format!("restdesk-fp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"abc").unwrap();
        fs::write(&b, b"abc").unwrap();
        let fa = file_fingerprint(&a, 3);
        assert_eq!(fa, file_fingerprint(&a, 3));
        assert_ne!(fa, file_fingerprint(&b, 3));
        assert_ne!(fa, file_fingerprint(&a, 4));
        assert_eq!(fa.len(), 16);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn 取消标记可查询且清理后消失() {
        let cancelled = Mutex::new(HashSet::new());
        assert!(!is_cancelled(&cancelled, 1));
        lock_mutex(&cancelled).insert(1);
        assert!(is_cancelled(&cancelled, 1));
        lock_mutex(&cancelled).remove(&1);
        assert!(!is_cancelled(&cancelled, 1));
    }

    #[test]
    fn 软件视频vp8_vp9_av1帧可经主控端解码回填rgb() {
        use restdesk_platform::{VideoCodec, create_video_encoder};
        use restdesk_protocol::{decode_video_payload, encode_video_payload};

        let width = 64u32;
        let height = 48u32;
        let mut rgb = vec![0u8; (width * height * 3) as usize];
        for y in 0..height {
            for x in 0..width {
                let idx = ((y * width + x) * 3) as usize;
                rgb[idx] = (x * 4) as u8;
                rgb[idx + 1] = (y * 5) as u8;
                rgb[idx + 2] = 120;
            }
        }
        for codec in [VideoCodec::Vp8, VideoCodec::Vp9, VideoCodec::Av1] {
            let kind = platform_codec_to_kind(codec);
            assert_eq!(kind_to_platform_codec(kind), codec);
            let mut encoder = create_video_encoder(codec, width, height, 30, 800, false)
                .unwrap_or_else(|e| panic!("创建 {} 编码器失败: {e}", codec.name()));
            let encoded = encoder
                .encode_rgb(&rgb, width, height, 0, true)
                .unwrap_or_else(|e| panic!("{} 编码失败: {e}", codec.name()));
            assert!(!encoded.is_empty(), "{} 首帧应输出码流", codec.name());
            let payload = encode_video_payload(kind, 1, 0, width as u16, height as u16, &encoded);
            let frame = decode_video_payload(&payload).unwrap();
            let mut slot = None;
            let decoded = decode_incoming_frame(frame, &mut slot)
                .unwrap_or_else(|e| panic!("{} 主控端解码失败: {e}", codec.name()))
                .unwrap_or_else(|| panic!("{} 主控端未输出解码帧", codec.name()));
            assert_eq!(decoded.codec, kind);
            assert_eq!(
                (decoded.width, decoded.height),
                (width as u16, height as u16)
            );
            assert!(decoded.jpeg().is_none());
            let decoded_rgb = decoded.rgb.as_ref().expect("软件解码帧应带 RGB");
            assert_eq!(decoded_rgb.len(), (width * height * 3) as usize);
            // 解码后不应是纯黑帧
            assert!(decoded_rgb.iter().any(|&v| v > 20));
            assert!(slot.is_some(), "解码槽应缓存软件解码器以便复用");
        }
    }

    #[test]
    fn 编解码器偏好与硬件开关决定候选与通告顺序() {
        use restdesk_platform::VideoCodec;
        use restdesk_protocol::VideoCodecPreference;

        let auto_all = vec![
            VideoCodec::Hevc,
            VideoCodec::H264,
            VideoCodec::Av1,
            VideoCodec::Vp9,
            VideoCodec::Vp8,
        ];
        assert_eq!(
            preferred_video_codecs(VideoCodecPreference::Auto, true),
            auto_all,
            "自动偏好应与 RustDesk 一致：H.265 > H.264 > AV1 > VP9 > VP8"
        );
        let software = vec![VideoCodec::Av1, VideoCodec::Vp9, VideoCodec::Vp8];
        assert_eq!(
            preferred_video_codecs(VideoCodecPreference::Auto, false),
            software,
            "关闭硬件编解码后应使用软件 AV1/VP9/VP8"
        );
        assert_eq!(
            preferred_video_codecs(VideoCodecPreference::H264, true),
            vec![
                VideoCodec::H264,
                VideoCodec::Av1,
                VideoCodec::Vp9,
                VideoCodec::Vp8
            ],
            "指定 H.264 时硬件格式优先，随后回退软件格式"
        );
        assert_eq!(
            preferred_video_codecs(VideoCodecPreference::Hevc, true),
            vec![
                VideoCodec::Hevc,
                VideoCodec::H264,
                VideoCodec::Av1,
                VideoCodec::Vp9,
                VideoCodec::Vp8
            ],
            "指定 H.265 时硬件格式优先，随后回退 H.264 与软件格式"
        );
        assert_eq!(
            preferred_video_codecs(VideoCodecPreference::H264, false),
            software,
            "关闭硬件后指定 H.264 应回退自动软件格式"
        );
        assert_eq!(
            preferred_video_codecs(VideoCodecPreference::Hevc, false),
            software,
            "关闭硬件后指定 H.265 应回退自动软件格式"
        );
        for (pref, expected) in [
            (VideoCodecPreference::Av1, VideoCodec::Av1),
            (VideoCodecPreference::Vp9, VideoCodec::Vp9),
            (VideoCodecPreference::Vp8, VideoCodec::Vp8),
        ] {
            assert_eq!(preferred_video_codecs(pref, true), vec![expected]);
            assert_eq!(preferred_video_codecs(pref, false), vec![expected]);
        }

        // 仅保留本机实际可解码的格式，顺序沿用候选顺序
        let supported = vec![VideoCodec::H264, VideoCodec::Vp8];
        assert_eq!(
            build_advertised_video_codecs(VideoCodecPreference::Auto, true, &supported),
            vec![VideoCodecKind::H264, VideoCodecKind::Vp8]
        );
        assert_eq!(
            build_advertised_video_codecs(VideoCodecPreference::Auto, false, &supported),
            vec![VideoCodecKind::Vp8],
            "关闭硬件后不应通告硬件 H.264"
        );
        assert!(
            build_advertised_video_codecs(
                VideoCodecPreference::Av1,
                true,
                &[VideoCodec::H264, VideoCodec::Vp8]
            )
            .is_empty(),
            "指定格式不在本机能力中时通告列表为空，由被控端回退 JPEG"
        );

        let opts = ConnectOptions::new("127.0.0.1:21118".parse().unwrap(), "pwd", "client");
        assert!(!opts.video_codecs_enabled, "默认关闭视频编解码协商");
        assert!(opts.hardware_codec_enabled, "默认启用硬件编解码");
        assert_eq!(opts.video_codec_preference, VideoCodecPreference::Auto);
    }

    #[test]
    fn 会话内视频编码切换过渡期保留旧编码并接受新编码() {
        let mut rt = VideoCodecRuntime::new(
            true,
            true,
            VideoCodecPreference::Auto,
            false,
            vec![VideoCodecKind::H264, VideoCodecKind::Vp8],
            VideoCodecKind::H264,
        );
        assert!(rt.accepts(VideoCodecKind::H264));
        assert!(rt.accepts(VideoCodecKind::Vp8));
        assert!(!rt.accepts(VideoCodecKind::Av1));

        // 模拟主控端切换到「仅 VP8」：过渡期允许旧 H264 与目标 VP8，拒绝其它编码
        rt.preference = VideoCodecPreference::Vp8;
        rt.advertised = vec![VideoCodecKind::Vp8];
        rt.allowed = vec![VideoCodecKind::Vp8, VideoCodecKind::H264];
        rt.generation += 1;
        assert!(rt.accepts(VideoCodecKind::H264));
        assert!(rt.accepts(VideoCodecKind::Vp8));
        assert!(!rt.accepts(VideoCodecKind::Vp9));

        // 收到 VP8 帧后生效编码切换，过渡期结束：旧 H264 不再允许
        assert!(rt.on_frame_codec(VideoCodecKind::Vp8));
        assert_eq!(rt.active, VideoCodecKind::Vp8);
        assert_eq!(rt.allowed, vec![VideoCodecKind::Vp8]);
        assert!(!rt.accepts(VideoCodecKind::H264));
        assert!(!rt.on_frame_codec(VideoCodecKind::Vp8));

        // JPEG 始终允许作为回退；收到 JPEG 后当前编码更新为 JPEG
        assert!(rt.accepts(VideoCodecKind::Jpeg));
        assert!(rt.on_frame_codec(VideoCodecKind::Jpeg));
        assert_eq!(rt.active, VideoCodecKind::Jpeg);
        assert!(rt.accepts(VideoCodecKind::Vp8));

        // 关闭编解码协商时只接受 JPEG
        let rt = VideoCodecRuntime::new(
            false,
            true,
            VideoCodecPreference::Auto,
            false,
            Vec::new(),
            VideoCodecKind::Jpeg,
        );
        assert!(rt.accepts(VideoCodecKind::Jpeg));
        assert!(!rt.accepts(VideoCodecKind::H264));
    }
}
