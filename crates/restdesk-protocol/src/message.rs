//! 控制消息结构（线协议负载统一使用 protobuf 二进制编码）以及视频帧二进制负载的编解码。

// 线协议消息只通过 protobuf 编解码；serde 仅用于本地配置与 IPC 共用的少数类型。
use serde::{Deserialize, Serialize};

use crate::crypto::EncryptionMode;
use crate::frame::ProtocolError;
use crate::key::KeyCode;

/// 线协议消息的 protobuf 编解码接口。
pub trait WireMessage: Sized {
    /// 将消息编码为 protobuf 字节。
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError>;
    /// 从 protobuf 字节解码消息。
    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError>;
}

/// 将消息结构序列化为 protobuf 字节。
pub fn encode_msg<T: WireMessage>(value: &T) -> Result<Vec<u8>, ProtocolError> {
    value.encode_protobuf()
}

/// 从 protobuf 字节反序列化消息结构。
pub fn decode_msg<T: WireMessage>(bytes: &[u8]) -> Result<T, ProtocolError> {
    T::decode_protobuf(bytes)
}

/// 连接审批方式（参照 RustDesk 的 `approve-mode`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// 仅密码验证，密码正确即建立连接
    #[default]
    Password,
    /// 仅点击同意：主控端无需密码，被控端界面弹出请求后手动接受
    Click,
    /// 密码 + 点击同意：先通过密码验证，再等待被控端点击接受
    Both,
}

impl ApprovalMode {
    /// 握手 transcript 中使用的稳定编号。
    pub fn code(self) -> u8 {
        match self {
            Self::Password => 0,
            Self::Click => 1,
            Self::Both => 2,
        }
    }

    /// 是否必须先通过密码校验。
    pub fn requires_password(self) -> bool {
        !matches!(self, Self::Click)
    }

    /// 是否必须由被控端操作者点击接受。
    pub fn requires_click(self) -> bool {
        matches!(self, Self::Click | Self::Both)
    }

    /// 面向用户的中文名称。
    pub fn zh_name(self) -> &'static str {
        match self {
            Self::Password => "密码验证",
            Self::Click => "点击同意",
            Self::Both => "密码 + 点击同意",
        }
    }
}

/// 访问密码验证方式（参照 RustDesk 的 `verification-method`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationMethod {
    /// 仅接受一次性密码
    OneTime,
    /// 仅接受永久密码
    Permanent,
    /// 一次性密码与永久密码均可接受
    #[default]
    Both,
}

impl VerificationMethod {
    /// 是否允许一次性密码。
    pub fn allows_one_time(self) -> bool {
        matches!(self, Self::OneTime | Self::Both)
    }

    /// 是否允许永久密码。
    pub fn allows_permanent(self) -> bool {
        matches!(self, Self::Permanent | Self::Both)
    }

    /// 面向用户的中文名称。
    pub fn zh_name(self) -> &'static str {
        match self {
            Self::OneTime => "仅一次性密码",
            Self::Permanent => "仅永久密码",
            Self::Both => "一次性密码或永久密码",
        }
    }
}

/// 连接类型（参照 RustDesk 的 `ConnType`，用于区分远程桌面、查看摄像头与独立文件传输会话）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnType {
    /// 远程桌面控制
    #[default]
    Desktop,
    /// 查看被控端摄像头画面（参照 RustDesk 的 View Camera）
    ViewCamera,
    /// 仅传输文件（参照 RustDesk 的 File Transfer 独立连接，不采集屏幕也不接受键鼠输入）
    FileTransfer,
    /// 远程终端（参照 RustDesk 的 Terminal 独立连接，仅收发终端数据与窗口尺寸）
    Terminal,
    /// 端口转发（参照 RustDesk 的 Port Forward 独立连接，登录时绑定唯一远端目标）
    PortForward,
    /// RDP 转发（参照 RustDesk 的 RDP 独立连接：复用端口转发隧道并转发到被控端 RDP 端口）
    Rdp,
}

impl ConnType {
    /// 握手 transcript 中使用的稳定编号。
    pub fn code(self) -> u8 {
        match self {
            Self::Desktop => 0,
            Self::ViewCamera => 1,
            Self::FileTransfer => 2,
            Self::Terminal => 3,
            Self::PortForward => 4,
            Self::Rdp => 5,
        }
    }
}

/// 单次连接授予被控端能力的细项权限（参照 RustDesk 的 `enable-*` 权限开关）。
///
/// 缺省全部为 `true`；本地配置与 IPC 的 JSON 缺省展开同样按全部允许处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    /// 允许主控端转发键盘/鼠标输入
    #[serde(default = "default_true")]
    pub keyboard_mouse: bool,
    /// 允许双向同步剪贴板（文本/图片/文件）
    #[serde(default = "default_true")]
    pub clipboard: bool,
    /// 允许上传/下载文件与目录
    #[serde(default = "default_true")]
    pub file_transfer: bool,
    /// 允许开启隐私屏
    #[serde(default = "default_true")]
    pub privacy_mode: bool,
    /// 允许接收被控端系统音频（参照 RustDesk 的 enable-audio 权限）
    #[serde(default = "default_true")]
    pub audio: bool,
    /// 允许主控端本地录制会话（参照 RustDesk 的 enable-record-session 权限）
    #[serde(default = "default_true")]
    pub recording: bool,
    /// 允许主控端查看被控端摄像头（参照 RustDesk 的 enable-camera 权限）
    #[serde(default = "default_true")]
    pub camera: bool,
    /// 允许主控端打开远程终端（参照 RustDesk 的 enable-terminal 权限）
    #[serde(default = "default_true")]
    pub terminal: bool,
    /// 允许主控端建立端口转发隧道（参照 RustDesk 的 enable-tunnel 权限）
    #[serde(default = "default_true")]
    pub tunnel: bool,
    /// 允许主控端临时阻止被控端本机用户输入（参照 RustDesk 的 enable-block-input 权限）
    #[serde(default = "default_true")]
    pub block_input: bool,
}

/// 会话期间被控端实时下发的权限快照（参照 RustDesk 的 `PermissionInfo`）。
///
/// 被控端切换任意权限开关后主动推送，主控端据此立即更新界面状态并收回已失效的能力
/// （例如回收录制权限时立即停止正在进行的本地录制）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionInfoMsg {
    /// 当前生效的完整权限集合
    pub permissions: Permissions,
}

fn default_true() -> bool {
    true
}

impl Default for Permissions {
    fn default() -> Self {
        Self::all()
    }
}

/// 权限细项标识（用于界面勾选与运行时切换）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PermissionKind {
    KeyboardMouse,
    Clipboard,
    FileTransfer,
    PrivacyMode,
    /// 远程音频（被控端系统声音）
    Audio,
    /// 会话录制（主控端本地保存录像）
    Recording,
    /// 查看摄像头（参照 RustDesk 的 enable-camera 权限）
    Camera,
    /// 远程终端（参照 RustDesk 的 enable-terminal 权限）
    Terminal,
    /// 端口转发（参照 RustDesk 的 enable-tunnel 权限）
    Tunnel,
    /// 阻止被控端本机用户输入（参照 RustDesk 的 enable-block-input 权限）
    BlockInput,
}

impl PermissionKind {
    /// 全部权限细项（界面按固定顺序展示）。
    pub const ALL: [Self; 10] = [
        Self::KeyboardMouse,
        Self::Clipboard,
        Self::FileTransfer,
        Self::PrivacyMode,
        Self::Audio,
        Self::Recording,
        Self::Camera,
        Self::Terminal,
        Self::Tunnel,
        Self::BlockInput,
    ];

    /// 中文名称。
    pub fn zh_name(self) -> &'static str {
        match self {
            Self::KeyboardMouse => "键盘/鼠标控制",
            Self::Clipboard => "剪贴板同步",
            Self::FileTransfer => "文件传输",
            Self::PrivacyMode => "隐私屏",
            Self::Audio => "远程音频",
            Self::Recording => "会话录制",
            Self::Camera => "查看摄像头",
            Self::Terminal => "远程终端",
            Self::Tunnel => "端口转发",
            Self::BlockInput => "阻止用户输入",
        }
    }
}

impl Permissions {
    /// 全部允许。
    pub fn all() -> Self {
        Self {
            keyboard_mouse: true,
            clipboard: true,
            file_transfer: true,
            privacy_mode: true,
            audio: true,
            recording: true,
            camera: true,
            terminal: true,
            tunnel: true,
            block_input: true,
        }
    }

    /// 读取某一项权限。
    pub fn get(&self, kind: PermissionKind) -> bool {
        match kind {
            PermissionKind::KeyboardMouse => self.keyboard_mouse,
            PermissionKind::Clipboard => self.clipboard,
            PermissionKind::FileTransfer => self.file_transfer,
            PermissionKind::PrivacyMode => self.privacy_mode,
            PermissionKind::Audio => self.audio,
            PermissionKind::Recording => self.recording,
            PermissionKind::Camera => self.camera,
            PermissionKind::Terminal => self.terminal,
            PermissionKind::Tunnel => self.tunnel,
            PermissionKind::BlockInput => self.block_input,
        }
    }

    /// 设置某一项权限。
    pub fn set(&mut self, kind: PermissionKind, enabled: bool) {
        match kind {
            PermissionKind::KeyboardMouse => self.keyboard_mouse = enabled,
            PermissionKind::Clipboard => self.clipboard = enabled,
            PermissionKind::FileTransfer => self.file_transfer = enabled,
            PermissionKind::PrivacyMode => self.privacy_mode = enabled,
            PermissionKind::Audio => self.audio = enabled,
            PermissionKind::Recording => self.recording = enabled,
            PermissionKind::Camera => self.camera = enabled,
            PermissionKind::Terminal => self.terminal = enabled,
            PermissionKind::Tunnel => self.tunnel = enabled,
            PermissionKind::BlockInput => self.block_input = enabled,
        }
    }
}

/// 服务端 -> 客户端：认证挑战。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    /// 协议版本号
    pub protocol: u32,
    /// 被控端设备码
    pub device_id: String,
    /// 被控端主机名
    pub hostname: String,
    /// 随机数（十六进制字符串），用于挑战响应，防止重放与明文密码传输
    pub nonce: String,
    /// 被控端的传输加密设置（用于主控端提前展示/协商）
    pub encryption: EncryptionMode,
    /// 被控端的连接审批方式；缺省按密码验证处理
    pub approval_mode: ApprovalMode,
    /// 本次连接临时生成的 X25519 公钥（十六进制，前向保密）
    pub host_ephemeral_pub: String,
    /// 被控端长期 Ed25519 签名身份公钥（十六进制，用于主控端身份固定）
    pub host_identity_pub: String,
}

/// 客户端 -> 服务端：认证请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthRequest {
    /// 主控端设备名（用于被控端界面展示）
    pub client_name: String,
    /// HMAC-SHA256(password, nonce) 的小写十六进制
    pub hmac: String,
    /// 是否请求控制权（本期全部连接均为控制会话，字段预留）
    pub want_control: bool,
    /// 主控端随机数（十六进制字符串），参与会话密钥派生
    pub client_nonce: String,
    /// 主控端的传输加密设置
    pub encryption: EncryptionMode,
    /// 双重认证（2FA）动态验证码；未启用的被控端可忽略
    pub totp_code: String,
    /// 主控端本机设备码（用于受信任设备识别）
    pub client_device_id: String,
    /// 受信任设备令牌（此前通过双重认证并勾选记住设备时获得）
    pub trust_token: String,
    /// 本次通过双重认证后是否请求记住此设备（30 天）
    pub remember_device: bool,
    /// 切换控制端回连时携带的一次性 UUID；普通密码连接为空
    pub switch_uuid: String,
    /// 连接类型：远程桌面或查看摄像头（参照 RustDesk 的 ConnType）
    pub conn_type: ConnType,
    /// 主控端本次连接临时生成的 X25519 公钥（十六进制，前向保密）
    pub client_ephemeral_pub: String,
    /// 主控端支持的视频编码格式（按偏好排序；JPEG 始终作为回退，无需列出）
    pub video_codecs: Vec<VideoCodecKind>,
    /// 主控端是否请求并支持 4:4:4 真彩色（对应 RustDesk `i444` 选项；仅 VP9/AV1 生效）
    pub video_i444: bool,
    /// 远程终端持久服务编号（重连时携带上次 `TerminalOpened.service_id`，普通连接留空）
    pub terminal_service_id: String,
    /// 远程终端是否请求断线后保留会话（参照 RustDesk 的 terminal_persistent 选项）
    pub terminal_persistent: bool,
    /// 端口转发登录时绑定的远端目标主机（对应 RustDesk `PortForward.host`，空表示 localhost）
    pub port_forward_host: String,
    /// 端口转发登录时绑定的远端目标端口（对应 RustDesk `PortForward.port`）
    pub port_forward_port: u32,
}

/// 受信任设备令牌（被控端通过双重认证后下发给主控端，后续连接可跳过 2FA）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustGrant {
    /// 随机令牌明文，仅返回给主控端一次
    pub token: String,
    /// 过期时间（Unix 秒）
    pub expires_at: u64,
}

/// 被控端保存的受信任设备记录（仅保存令牌 SHA-256 摘要，不保存明文令牌）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedClient {
    /// 主控端设备码
    pub device_id: String,
    /// 主控端设备名
    #[serde(default)]
    pub name: String,
    /// 令牌 SHA-256 十六进制摘要
    pub token_hash: String,
    /// 过期时间（Unix 秒）
    pub expires_at: u64,
}

/// 认证失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFail {
    /// 访问密码错误
    BadPassword,
    /// 已有其他主控端正在控制
    Busy,
    /// 被控端已暂停接受连接
    Paused,
    /// 来源地址不是局域网私有地址
    NotLan,
    /// 协议版本不一致
    ProtocolMismatch,
    /// 双方加密要求冲突（一方强制加密，另一方关闭）
    EncryptionMismatch,
    /// 被控端内部错误（例如无法创建屏幕采集源）
    Internal,
    /// 来源 IP 被黑名单拦截或不在白名单内
    NotAllowed,
    /// 主控端设备码不在被控端 ID 白名单内
    IdNotAllowed,
    /// 登录失败次数过多，被被控端暂时限流
    TooManyAttempts,
    /// 被控端操作者拒绝了本次连接
    ApprovalDenied,
    /// 等待被控端操作者点击接受超时
    ApprovalTimeout,
    /// 被控端启用了双重认证，需要提供动态验证码
    TotpRequired,
    /// 双重认证验证码错误
    BadTotp,
    /// 切换控制端授权无效、已使用或已过期
    SwitchRejected,
    /// 被控端未授予查看摄像头权限
    CameraNotAllowed,
    /// 被控端没有可用摄像头
    CameraUnavailable,
    /// 被控端未授予文件传输权限
    FileTransferNotAllowed,
    /// 被控端未授予远程终端权限
    TerminalNotAllowed,
    /// 被控端未授予端口转发（隧道）权限
    TunnelNotAllowed,
    /// 端口转发登录目标非法（主机为空或端口超出 1-65535）
    InvalidPortForwardTarget,
    /// 握手密钥参数非法或 transcript 签名失败
    HandshakeFailed,
}

impl AuthFail {
    /// 面向用户的中文说明。
    pub fn zh_message(&self) -> &'static str {
        match self {
            Self::BadPassword => "访问密码错误",
            Self::Busy => "该设备正在被其他主控端控制",
            Self::Paused => "该设备已暂停接受远程控制",
            Self::NotLan => "仅允许局域网内设备连接",
            Self::ProtocolMismatch => "协议版本不一致，请使用相同版本的 RustDeskLocal",
            Self::EncryptionMismatch => "传输加密要求不一致：一方要求强制加密，另一方已关闭加密",
            Self::Internal => "被控端内部错误（例如无法采集屏幕）",
            Self::NotAllowed => "本机 IP 不在被控端允许范围内（被黑名单拦截或不在白名单中）",
            Self::IdNotAllowed => "本机设备码不在被控端 ID 白名单内",
            Self::TooManyAttempts => "登录失败次数过多，请稍后重试",
            Self::ApprovalDenied => "被控端拒绝了本次连接请求",
            Self::ApprovalTimeout => "等待被控端点击接受超时",
            Self::TotpRequired => "被控端已启用双重认证，请输入动态验证码",
            Self::BadTotp => "双重认证验证码错误",
            Self::SwitchRejected => "切换控制端授权无效、已使用或已过期",
            Self::CameraNotAllowed => "被控端未允许查看摄像头",
            Self::CameraUnavailable => "被控端没有可用的摄像头",
            Self::FileTransferNotAllowed => "被控端未允许文件传输",
            Self::TerminalNotAllowed => "被控端未允许远程终端",
            Self::TunnelNotAllowed => "被控端未允许端口转发",
            Self::InvalidPortForwardTarget => "端口转发目标地址无效",
            Self::HandshakeFailed => "握手密钥参数非法或身份签名校验失败",
        }
    }
}

/// 特殊显示器序号：请求被控端把所有显示器合并为一张虚拟桌面画面（参照 RustDesk 的“显示全部显示器”）。
pub const ALL_DISPLAYS_INDEX: u32 = u32::MAX;

/// 根据全部显示器信息计算合并视图的虚拟桌面边界。
///
/// 坐标可为负（副屏位于主屏左侧/上方）；任一显示器宽高为 0 或结果溢出时返回 `None`。
pub fn merged_display_info(displays: &[DisplayInfo]) -> Option<DisplayInfo> {
    if displays.is_empty() {
        return None;
    }
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    for d in displays {
        if d.width == 0 || d.height == 0 {
            return None;
        }
        let x0 = d.origin_x as i64;
        let y0 = d.origin_y as i64;
        let x1 = x0.checked_add(d.width as i64)?;
        let y1 = y0.checked_add(d.height as i64)?;
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
    }
    let width = u32::try_from(max_x.checked_sub(min_x)?).ok()?;
    let height = u32::try_from(max_y.checked_sub(min_y)?).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(DisplayInfo {
        index: ALL_DISPLAYS_INDEX,
        name: "全部显示器".to_string(),
        width,
        height,
        origin_x: i32::try_from(min_x).ok()?,
        origin_y: i32::try_from(min_y).ok()?,
        primary: false,
    })
}

/// 一个可共享的 Windows 登录会话（参照 RustDesk `WindowsSession`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsSession {
    /// Windows 会话 ID
    pub sid: u32,
    /// 会话名称（如 `Console:用户`、`RDP-Tcp:用户`）
    pub name: String,
}

/// 被控端可切换的 Windows 会话列表与当前进程所在会话（参照 RustDesk `WindowsSessions`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsSessions {
    pub sessions: Vec<WindowsSession>,
    pub current_sid: u32,
}

/// 主控端 -> 被控端：选择要共享的 Windows 会话（参照 RustDesk `Misc.selected_sid`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedSidMsg {
    pub sid: u32,
}

/// 单个显示器的信息（多显示器切换使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    /// 显示器序号（0 起，按虚拟桌面坐标排序）
    pub index: u32,
    /// 显示器名称（如 `\\.\DISPLAY1`）
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// 左上角在虚拟桌面中的坐标（可为负）
    pub origin_x: i32,
    pub origin_y: i32,
    /// 是否为主显示器
    pub primary: bool,
}

/// 认证通过后下发的会话信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    /// 被控端可选的 Windows 登录会话（参照 RustDesk `PeerInfo.windows_sessions`，仅多会话时下发）
    pub windows_sessions: Option<WindowsSessions>,
    pub device_id: String,
    pub hostname: String,
    pub screen_width: u32,
    pub screen_height: u32,
    /// 当前目标帧率
    pub fps: u8,
    /// 当前 JPEG 质量（1-100）
    pub quality: u8,
    /// 握手协商后当前使用的显示器序号
    pub display_index: u32,
    /// 被控端全部显示器列表
    pub displays: Vec<DisplayInfo>,
    /// 本次会话连接类型（桌面或摄像头）
    pub conn_type: ConnType,
}

/// 服务端 -> 客户端：认证结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthResult {
    pub ok: bool,
    pub reason: Option<AuthFail>,
    pub info: Option<SessionInfo>,
    /// 是否启用了帧级加密传输（握手完成后生效）
    pub encryption: bool,
    /// 被控端授予本次会话的权限（缺省全部允许）
    pub permissions: Permissions,
    /// 通过双重认证后新授予的受信任设备令牌
    pub trust_grant: Option<TrustGrant>,
    /// 被控端长期身份对握手 transcript 的 Ed25519 签名（十六进制，64 字节）
    pub host_signature: String,
    /// 本次会话协商使用的视频编码格式（JPEG 表示回退软件编码）
    pub video_codec: VideoCodecKind,
    /// 被控端是否支持切换虚拟显示器（参照 RustDesk `platform_additions.idd_impl`：
    /// 仅在 Windows 后台服务模式运行时上报，本地直连模式为 false）
    pub virtual_display_supported: bool,
    /// 被控端当前活动的虚拟显示器数量（对应 RustDesk `amyuni_virtual_displays`）
    pub virtual_display_count: u32,
}

impl AuthResult {
    /// 构造成功结果（未启用加密）。
    pub fn success(info: SessionInfo) -> Self {
        Self::success_with_encryption(info, false)
    }

    /// 构造成功结果并指定是否启用加密。
    pub fn success_with_encryption(info: SessionInfo, encryption: bool) -> Self {
        Self::success_with(info, encryption, Permissions::all())
    }

    /// 构造成功结果并指定是否启用加密与授予的权限。
    pub fn success_with(info: SessionInfo, encryption: bool, permissions: Permissions) -> Self {
        Self {
            ok: true,
            reason: None,
            info: Some(info),
            encryption,
            permissions,
            trust_grant: None,
            host_signature: String::new(),
            video_codec: VideoCodecKind::Jpeg,
            virtual_display_supported: false,
            virtual_display_count: 0,
        }
    }

    /// 附带被控端虚拟显示器能力与当前数量（参照 RustDesk platform_additions）。
    pub fn with_virtual_display(mut self, supported: bool, count: u32) -> Self {
        self.virtual_display_supported = supported;
        self.virtual_display_count = count;
        self
    }

    /// 附带被控端握手签名。
    pub fn with_host_signature(mut self, signature: impl Into<String>) -> Self {
        self.host_signature = signature.into();
        self
    }

    /// 附带协商确定的视频编码格式。
    pub fn with_video_codec(mut self, codec: VideoCodecKind) -> Self {
        self.video_codec = codec;
        self
    }

    /// 附带新授予的受信任设备令牌。
    pub fn with_trust_grant(mut self, grant: Option<TrustGrant>) -> Self {
        self.trust_grant = grant;
        self
    }

    /// 构造失败结果。
    pub fn failure(reason: AuthFail) -> Self {
        Self {
            ok: false,
            reason: Some(reason),
            info: None,
            encryption: false,
            permissions: Permissions::all(),
            trust_grant: None,
            host_signature: String::new(),
            video_codec: VideoCodecKind::Jpeg,
            virtual_display_supported: false,
            virtual_display_count: 0,
        }
    }
}

/// 视频帧编码格式（参照 RustDesk：优先硬件 H.264/H.265，其次软件 AV1/VP9/VP8，
/// 全部不可用时回退 JPEG）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum VideoCodecKind {
    /// 软件 JPEG（兼容回退路径）
    #[default]
    Jpeg = 0,
    /// H.264（Windows Media Foundation 硬件编解码）
    H264 = 1,
    /// H.265 / HEVC（Windows Media Foundation 硬件编解码）
    Hevc = 2,
    /// VP8（libvpx 软件编解码）
    Vp8 = 3,
    /// VP9（libvpx 软件编解码）
    Vp9 = 4,
    /// AV1（libaom 软件编解码）
    Av1 = 5,
}

/// 主控端视频编解码器偏好（参照 RustDesk 的 `codec-preference` 选项：
/// 自动 / H.265 / H.264 / AV1 / VP9 / VP8）。
///
/// 该选项仅用于主控端连接协商时决定向被控端通告的编码能力顺序，不改变线协议字段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodecPreference {
    /// 自动：按 RustDesk 顺序 H.265 > H.264 > AV1 > VP9 > VP8 选择共同格式
    #[default]
    Auto,
    /// 优先 H.264（硬件不可用时回退自动软件格式）
    #[serde(rename = "h264")]
    H264,
    /// 优先 H.265 / HEVC（硬件不可用时回退自动软件格式）
    #[serde(rename = "h265")]
    Hevc,
    /// 指定 AV1
    #[serde(rename = "av1")]
    Av1,
    /// 指定 VP9
    #[serde(rename = "vp9")]
    Vp9,
    /// 指定 VP8
    #[serde(rename = "vp8")]
    Vp8,
}

impl VideoCodecPreference {
    /// 全部偏好选项（用于设置页下拉框）。
    pub const ALL: [Self; 6] = [
        Self::Auto,
        Self::Hevc,
        Self::H264,
        Self::Av1,
        Self::Vp9,
        Self::Vp8,
    ];

    /// 设置页展示名称。
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::H264 => "H.264",
            Self::Hevc => "H.265",
            Self::Av1 => "AV1",
            Self::Vp9 => "VP9",
            Self::Vp8 => "VP8",
        }
    }
}

impl VideoCodecKind {
    /// 转为协议中传递的编码编号。
    pub fn code(self) -> u8 {
        self as u8
    }

    /// 从编码编号解析，未知值返回错误。
    pub fn from_code(code: u8) -> Result<Self, ProtocolError> {
        match code {
            0 => Ok(Self::Jpeg),
            1 => Ok(Self::H264),
            2 => Ok(Self::Hevc),
            3 => Ok(Self::Vp8),
            4 => Ok(Self::Vp9),
            5 => Ok(Self::Av1),
            _ => Err(ProtocolError::InvalidVideoPayload),
        }
    }

    /// 从编码编号解析，未知值返回 None（用于握手能力列表的向前兼容）。
    pub fn from_code_opt(code: u8) -> Option<Self> {
        Self::from_code(code).ok()
    }

    /// 人类可读名称。
    pub fn name(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::H264 => "H.264",
            Self::Hevc => "H.265",
            Self::Vp8 => "VP8",
            Self::Vp9 => "VP9",
            Self::Av1 => "AV1",
        }
    }
}

/// 客户端 -> 服务端：会话内更新视频编解码器候选顺序（参照 RustDesk 的 `codec-preference`
/// 会话内切换）。
///
/// 列表按主控端优先级排列，仅包含主控端可解码且本次允许被控端选择的非 JPEG 格式；
/// 空列表表示请求回退 JPEG。被控端按自身实际编码能力选择首个共同格式并立即重建编码器。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoCodecUpdateMsg {
    pub codecs: Vec<VideoCodecKind>,
    /// 是否启用 4:4:4 真彩色（与 RustDesk `i444` 会话选项一致，可热切换）
    pub prefer_i444: bool,
}

impl VideoCodecUpdateMsg {
    /// 候选列表最多包含的格式数量（JPEG/H.264/H.265 之外还有 VP8/VP9/AV1 等格式）。
    pub const MAX_CODECS: usize = 6;

    /// 构造更新请求，自动过滤 JPEG、重复项并限制长度。
    pub fn new(codecs: Vec<VideoCodecKind>, prefer_i444: bool) -> Self {
        Self {
            codecs: Self::sanitize_codecs(codecs),
            prefer_i444,
        }
    }

    /// 规范化候选列表：去除 JPEG 与重复项，保持原有优先级顺序。
    pub fn sanitize_codecs(codecs: Vec<VideoCodecKind>) -> Vec<VideoCodecKind> {
        let mut out = Vec::new();
        for codec in codecs {
            if codec != VideoCodecKind::Jpeg && !out.contains(&codec) {
                out.push(codec);
            }
        }
        out.truncate(Self::MAX_CODECS);
        out
    }

    /// 结构是否合法：不超过上限、不含 JPEG 且无重复。
    pub fn is_valid(&self) -> bool {
        if self.codecs.len() > Self::MAX_CODECS {
            return false;
        }
        let mut seen = Vec::with_capacity(self.codecs.len());
        for codec in &self.codecs {
            if *codec == VideoCodecKind::Jpeg || seen.contains(codec) {
                return false;
            }
            seen.push(*codec);
        }
        true
    }
}

/// 双向：显示器切换请求 / 当前显示器信息。
///
/// 主控端请求时只需填 `index`；被控端回发时填充完整的当前显示器信息。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayMsg {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub origin_x: i32,
    pub origin_y: i32,
    pub name: String,
    pub primary: bool,
}

impl DisplayMsg {
    /// 主控端发起切换请求。
    pub fn request(index: u32) -> Self {
        Self {
            index,
            ..Self::default()
        }
    }

    /// 被控端回发当前显示器信息。
    pub fn from_info(info: &DisplayInfo) -> Self {
        Self {
            index: info.index,
            width: info.width,
            height: info.height,
            origin_x: info.origin_x,
            origin_y: info.origin_y,
            name: info.name.clone(),
            primary: info.primary,
        }
    }

    /// 转为显示器信息（仅当包含有效宽高时）。
    pub fn to_info(&self) -> DisplayInfo {
        DisplayInfo {
            index: self.index,
            name: self.name.clone(),
            width: self.width,
            height: self.height,
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            primary: self.primary,
        }
    }
}

/// 被控端 -> 主控端：显示器/摄像头列表变化推送（热插拔后自动刷新）。
///
/// 仅包含当前可用显示器/摄像头，不包含“全部显示器”合并项；主控端自行计算合并项。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DisplayListMsg {
    pub displays: Vec<DisplayInfo>,
}

/// 视频帧二进制负载头长度：
/// `seq(4) + ts_ms(4) + width(2) + height(2) + codec(1)`。
pub const VIDEO_HEADER_LEN: usize = 13;

/// 视频帧负载的只读视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameData<'a> {
    /// 帧序号（从 1 开始递增）
    pub seq: u32,
    /// 被控端时间戳（毫秒，相对会话开始）
    pub ts_ms: u32,
    pub width: u16,
    pub height: u16,
    /// 本帧压缩数据采用的编码格式
    pub codec: VideoCodecKind,
    /// 压缩视频数据（JPEG 字节流或 H.264/H.265 Annex B 码流）
    pub data: &'a [u8],
}

impl<'a> VideoFrameData<'a> {
    /// 复制为拥有所有权的帧（用于跨线程传递）。
    pub fn to_owned_frame(&self) -> OwnedVideoFrame {
        OwnedVideoFrame {
            seq: self.seq,
            ts_ms: self.ts_ms,
            width: self.width,
            height: self.height,
            codec: self.codec,
            data: self.data.to_vec(),
            rgb: None,
            chroma_444: false,
        }
    }
}

/// 拥有所有权的视频帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedVideoFrame {
    pub seq: u32,
    pub ts_ms: u32,
    pub width: u16,
    pub height: u16,
    /// 原始压缩编码格式
    pub codec: VideoCodecKind,
    /// 原始压缩负载（JPEG 或 H.264/H.265 码流）
    pub data: Vec<u8>,
    /// 主控端解码后的 RGB 像素（非 JPEG 帧由主控端回填）
    pub rgb: Option<Vec<u8>>,
    /// 解码帧是否为 4:4:4 真彩色（主控端解码后回填，用于质量监测显示色度）
    pub chroma_444: bool,
}

impl OwnedVideoFrame {
    /// 若为 JPEG 帧则返回 JPEG 字节流。
    pub fn jpeg(&self) -> Option<&[u8]> {
        (self.codec == VideoCodecKind::Jpeg).then_some(self.data.as_slice())
    }

    /// 帧负载字节数（优先使用压缩数据大小，回退到解码后 RGB 大小）。
    pub fn payload_len(&self) -> usize {
        if self.data.is_empty() {
            self.rgb.as_ref().map_or(0, Vec::len)
        } else {
            self.data.len()
        }
    }
}

/// 编码视频帧负载：
/// `seq(4,BE) + ts_ms(4,BE) + width(2,BE) + height(2,BE) + codec(1) + data`。
pub fn encode_video_payload(
    codec: VideoCodecKind,
    seq: u32,
    ts_ms: u32,
    width: u16,
    height: u16,
    data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(VIDEO_HEADER_LEN + data.len());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ts_ms.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.push(codec.code());
    out.extend_from_slice(data);
    out
}

/// 解析视频帧负载。
pub fn decode_video_payload(payload: &[u8]) -> Result<VideoFrameData<'_>, ProtocolError> {
    if payload.len() <= VIDEO_HEADER_LEN {
        return Err(ProtocolError::InvalidVideoPayload);
    }
    let seq = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let ts_ms = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    let width = u16::from_be_bytes([payload[8], payload[9]]);
    let height = u16::from_be_bytes([payload[10], payload[11]]);
    let codec = VideoCodecKind::from_code(payload[12])?;
    let data = &payload[VIDEO_HEADER_LEN..];
    if width == 0 || height == 0 || data.is_empty() {
        return Err(ProtocolError::InvalidVideoPayload);
    }
    Ok(VideoFrameData {
        seq,
        ts_ms,
        width,
        height,
        codec,
        data,
    })
}

/// 鼠标按键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// 键盘输入模式（参照 RustDesk 的键盘模式：1:1 传输 / 翻译模式 / 传统模式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyboardMode {
    /// 1:1 传输：发送物理键位，由被控端按自身键盘布局映射（扫描码注入）
    Map,
    /// 翻译模式：主控端按本地布局生成字符并以 Unicode 直传
    #[default]
    Translate,
    /// 传统模式：直接发送虚拟键码，由被控端按传统方式注入
    Legacy,
}

impl KeyboardMode {
    /// 界面显示名称。
    pub fn zh_name(self) -> &'static str {
        match self {
            Self::Map => "1:1 传输",
            Self::Translate => "翻译模式",
            Self::Legacy => "传统模式",
        }
    }

    /// 全部模式（用于下拉选择）。
    pub const ALL: [KeyboardMode; 3] = [Self::Map, Self::Translate, Self::Legacy];
}

/// 主控端 -> 被控端：键鼠输入事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    /// 鼠标移动（坐标为目标屏幕像素，基于被控端主屏左上角）
    MouseMove { x: i32, y: i32 },
    /// 鼠标按键按下/抬起
    MouseButton {
        button: MouseButton,
        pressed: bool,
        x: i32,
        y: i32,
    },
    /// 滚轮滚动（delta 为 Windows WHEEL_DELTA 的倍数，通常 ±120）
    MouseWheel { delta: i32, x: i32, y: i32 },
    /// 键盘按键按下/抬起
    Key {
        code: KeyCode,
        pressed: bool,
        /// 键盘输入模式；缺省时为翻译模式
        mode: KeyboardMode,
    },
    /// Unicode 文本直传（绕过键盘布局与输入法，按 UTF-16 码元注入；用于中文/表情等）
    Text { text: String },
    /// 修饰键同步（主控端硬件键盘状态变化时发送，保证组合键与 Win/Meta 键可靠转发）
    Modifiers {
        ctrl: bool,
        shift: bool,
        alt: bool,
        meta: bool,
        /// Alt 是否为右侧 AltGr 键（参照 RustDesk RAlt，用于输入法/符号键）
        alt_right: bool,
    },
}

/// 会话内文字聊天消息（参照 RustDesk 的 `ChatMessage`，双向同格式）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMsg {
    pub text: String,
}

impl ChatMsg {
    /// 聊天消息最大字符数（防止超长文本占满界面）。
    pub const MAX_CHARS: usize = 4000;

    /// 清洗并校验聊天文本：去除首尾空白，空文本或超长文本返回错误。
    pub fn sanitize(text: &str) -> Result<String, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("聊天消息不能为空".to_string());
        }
        if trimmed.chars().count() > Self::MAX_CHARS {
            return Err(format!("聊天消息不能超过 {} 个字符", Self::MAX_CHARS));
        }
        Ok(trimmed.to_string())
    }
}

/// 端口转发多路复用通道消息（参照 RustDesk `PortForwardChannel` 的 oneof 结构）。
///
/// 同一会话连接上可同时承载多条转发通道，每条通道以 `channel_id` 区分，并通过
/// 窗口更新做端到端流量控制。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortForwardChannel {
    /// 主控端 -> 被控端：请求建立一条通道（带初始接收窗口）
    Open(PortForwardOpen),
    /// 被控端 -> 主控端：通道建立结果（成功时携带对端接收窗口）
    Opened(PortForwardOpened),
    /// 双向：通道数据
    Data(PortForwardData),
    /// 双向：关闭通道
    Close(PortForwardClose),
    /// 双向：扩大发送窗口
    WindowUpdate(PortForwardWindowUpdate),
}

/// 请求建立一条端口转发通道（字段编号与 RustDesk `PortForwardOpen` 一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForwardOpen {
    /// 通道编号，由主控端分配
    pub channel_id: i32,
    /// 被控端要连接的目标主机
    pub host: String,
    /// 被控端要连接的目标端口
    pub port: i32,
    /// 主控端通告的接收窗口
    pub window: u32,
}

/// 通道建立结果（字段编号与 RustDesk `PortForwardOpened` 一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForwardOpened {
    pub channel_id: i32,
    pub success: bool,
    pub message: String,
    /// 被控端通告的接收窗口
    pub window: u32,
}

/// 通道数据（字段编号与 RustDesk `PortForwardData` 一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForwardData {
    pub channel_id: i32,
    pub data: Vec<u8>,
}

/// 关闭通道（字段编号与 RustDesk `PortForwardClose` 一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForwardClose {
    pub channel_id: i32,
}

/// 扩大通道发送窗口（字段编号与 RustDesk `PortForwardWindowUpdate` 一致）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortForwardWindowUpdate {
    pub channel_id: i32,
    pub add: u32,
}

/// 独立远程文件管理器支持的操作类型（参照 RustDesk 文件传输界面）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirOp {
    /// 获取被控端用户主目录并列出内容
    Home,
    /// 列出指定目录
    List,
    /// 创建目录（`path` 为完整目标路径）
    CreateDir,
    /// 删除文件或目录（`path` 为完整目标路径）
    Delete,
    /// 重命名文件或目录（`path` 为原完整路径，`target` 为新名称，不含路径分隔符）
    Rename,
}

/// 客户端 -> 服务端：文件管理器请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirRequest {
    /// 请求编号，用于匹配响应
    pub id: u32,
    pub op: DirOp,
    pub path: String,
    /// 附加参数：重命名操作为新名称（不含路径）
    pub target: String,
}

impl DirRequest {
    /// 构造请求。
    pub fn new(id: u32, op: DirOp, path: impl Into<String>) -> Self {
        Self {
            id,
            op,
            path: path.into(),
            target: String::new(),
        }
    }

    /// 构造带附加参数的请求（如重命名的新名称）。
    pub fn with_target(
        id: u32,
        op: DirOp,
        path: impl Into<String>,
        target: impl Into<String>,
    ) -> Self {
        Self {
            id,
            op,
            path: path.into(),
            target: target.into(),
        }
    }
}

/// 远端目录中的单个条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    /// 完整路径
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_ms: u64,
    pub hidden: bool,
}

/// 服务端 -> 客户端：文件管理器响应。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirResponse {
    pub id: u32,
    pub ok: bool,
    /// 当前列出的目录（列表/主页操作）或操作目标路径
    pub path: String,
    /// 被控端用户主目录
    pub home: String,
    /// 上级目录；已是根目录时为 `None`
    pub parent: Option<String>,
    pub entries: Vec<DirEntryInfo>,
    pub error: Option<String>,
}

impl DirResponse {
    /// 构造失败响应。
    pub fn failure(id: u32, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            error: Some(error.into()),
            ..Self::default()
        }
    }
}

/// 剪贴板中可同时携带的格式（参照 RustDesk 的 `ClipboardFormat`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipboardFormat {
    /// 纯文本（UTF-8）
    #[default]
    Text,
    /// RTF 富文本（UTF-8）
    Rtf,
    /// HTML 片段（UTF-8，不含 CF_HTML 头）
    Html,
    /// 原始 RGBA 像素（`width * height * 4` 字节）
    ImageRgba,
    /// PNG 图片字节
    ImagePng,
    /// SVG 矢量图文本（UTF-8）
    ImageSvg,
    /// 平台专有格式，名称见 `ClipboardEntry::special_name`
    Special,
}

/// Excel 专用 `XML Spreadsheet` 剪贴板格式名（参照 RustDesk 的 `CLIPBOARD_FORMAT_EXCEL_XML_SPREADSHEET`）。
pub const CLIPBOARD_FORMAT_EXCEL_XML: &str = "XML Spreadsheet";
/// 一次 MultiClipboards 最多携带的格式条目数。
pub const MAX_MULTI_CLIPBOARD_ENTRIES: usize = 32;
/// 单条剪贴板格式解压后允许的最大字节数。
pub const MAX_MULTI_CLIPBOARD_ENTRY_BYTES: usize = 64 * 1024 * 1024;
/// 一次 MultiClipboards 全部格式解压后的总字节上限。
pub const MAX_MULTI_CLIPBOARD_TOTAL_BYTES: usize = 64 * 1024 * 1024;

/// 单条剪贴板格式内容（参照 RustDesk 的 `Clipboard` 消息）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipboardEntry {
    pub format: ClipboardFormat,
    /// 线上内容；`compress=true` 时为 zlib 压缩后的数据，解压后才是原始内容
    pub content: Vec<u8>,
    /// 内容是否经过压缩（仅在压缩后严格更小时启用，与 RustDesk 一致）
    pub compress: bool,
    /// 图片宽度（仅 ImageRgba/ImagePng）
    pub width: u32,
    /// 图片高度（仅 ImageRgba/ImagePng）
    pub height: u32,
    /// 平台专有格式名（仅 Special，例如 `XML Spreadsheet`）
    pub special_name: String,
}

impl ClipboardEntry {
    /// 构造文本类条目；内容压缩后更小时自动启用压缩。
    pub fn text(format: ClipboardFormat, text: &str) -> Self {
        let (content, compress) = compress_if_smaller(text.as_bytes().to_vec());
        Self {
            format,
            content,
            compress,
            width: 0,
            height: 0,
            special_name: String::new(),
        }
    }

    /// 构造自定义字节条目（Special / ImageSvg / RTF 等）；自动尝试压缩。
    pub fn bytes(format: ClipboardFormat, data: Vec<u8>, special_name: impl Into<String>) -> Self {
        let (content, compress) = compress_if_smaller(data);
        Self {
            format,
            content,
            compress,
            width: 0,
            height: 0,
            special_name: special_name.into(),
        }
    }

    /// 构造 PNG 图片条目（PNG 已压缩，不再二次压缩，与 RustDesk 一致）。
    pub fn png(png: Vec<u8>, width: u32, height: u32) -> Self {
        Self {
            format: ClipboardFormat::ImagePng,
            content: png,
            compress: false,
            width,
            height,
            special_name: String::new(),
        }
    }

    /// 构造原始 RGBA 像素条目（自动尝试压缩，与 RustDesk 一致）。
    pub fn rgba(rgba: Vec<u8>, width: u32, height: u32) -> Self {
        let (content, compress) = compress_if_smaller(rgba);
        Self {
            format: ClipboardFormat::ImageRgba,
            content,
            compress,
            width,
            height,
            special_name: String::new(),
        }
    }

    /// 结构是否合法（不含解压校验）。
    pub fn is_valid(&self) -> bool {
        if self.content.is_empty() || self.content.len() > MAX_MULTI_CLIPBOARD_ENTRY_BYTES {
            return false;
        }
        match self.format {
            ClipboardFormat::Special => !self.special_name.is_empty(),
            ClipboardFormat::ImageRgba => {
                let Some(pixels) = (self.width as usize)
                    .checked_mul(self.height as usize)
                    .and_then(|n| n.checked_mul(4))
                else {
                    return false;
                };
                if self.compress {
                    self.width > 0 && self.height > 0 && pixels <= MAX_MULTI_CLIPBOARD_ENTRY_BYTES
                } else {
                    pixels == self.content.len() && pixels > 0
                }
            }
            _ => true,
        }
    }

    /// 解码出未压缩的原始内容，并限制解压后的单条大小。
    pub fn decoded_content(&self) -> Result<Vec<u8>, ProtocolError> {
        if self.content.is_empty() || self.content.len() > MAX_MULTI_CLIPBOARD_ENTRY_BYTES {
            return Err(ProtocolError::Protobuf(
                "剪贴板条目内容长度非法".to_string(),
            ));
        }
        if !self.compress {
            return Ok(self.content.clone());
        }
        use std::io::Read;
        let mut decoder = flate2::read::ZlibDecoder::new(self.content.as_slice());
        let mut out = Vec::new();
        decoder
            .by_ref()
            .take(MAX_MULTI_CLIPBOARD_ENTRY_BYTES as u64 + 1)
            .read_to_end(&mut out)
            .map_err(|_| ProtocolError::Protobuf("剪贴板条目压缩数据损坏".to_string()))?;
        if out.is_empty() || out.len() > MAX_MULTI_CLIPBOARD_ENTRY_BYTES {
            return Err(ProtocolError::Protobuf(
                "剪贴板条目解压后大小非法".to_string(),
            ));
        }
        if self.format == ClipboardFormat::ImageRgba
            && out.len()
                != (self.width as usize)
                    .saturating_mul(self.height as usize)
                    .saturating_mul(4)
        {
            return Err(ProtocolError::Protobuf(
                "RGBA 剪贴板图片尺寸不匹配".to_string(),
            ));
        }
        Ok(out)
    }
}

fn compress_if_smaller(data: Vec<u8>) -> (Vec<u8>, bool) {
    if data.is_empty() {
        return (data, false);
    }
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    if encoder.write_all(&data).is_ok()
        && let Ok(compressed) = encoder.finish()
        && compressed.len() < data.len()
    {
        return (compressed, true);
    }
    (data, false)
}

/// 双向：一次同步剪贴板中同时存在的全部格式（参照 RustDesk 的 `MultiClipboards`）。
///
/// 一次复制可能同时提供纯文本、HTML、RTF、SVG、Excel XML 与图片等多种格式，
/// 接收端按自身支持能力一次性写入本机剪贴板，避免只保留其中一种格式。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiClipboardsMsg {
    pub clipboards: Vec<ClipboardEntry>,
}

impl MultiClipboardsMsg {
    /// 结构是否合法：至少一条、条目数不超过上限、每条格式合法。
    pub fn is_valid(&self) -> bool {
        !self.clipboards.is_empty()
            && self.clipboards.len() <= MAX_MULTI_CLIPBOARD_ENTRIES
            && self.clipboards.iter().all(ClipboardEntry::is_valid)
            && self
                .clipboards
                .iter()
                .map(|c| c.content.len())
                .sum::<usize>()
                <= MAX_MULTI_CLIPBOARD_TOTAL_BYTES
    }

    /// 解压全部条目并校验累计大小不超过总上限；返回 `compress=false` 的解压后条目。
    pub fn decoded(&self) -> Result<Vec<ClipboardEntry>, ProtocolError> {
        if !self.is_valid() {
            return Err(ProtocolError::Protobuf(
                "MultiClipboards 内容非法".to_string(),
            ));
        }
        let mut out = Vec::with_capacity(self.clipboards.len());
        let mut total = 0usize;
        for entry in &self.clipboards {
            let content = entry.decoded_content()?;
            total = total.saturating_add(content.len());
            if total > MAX_MULTI_CLIPBOARD_TOTAL_BYTES {
                return Err(ProtocolError::Protobuf(
                    "MultiClipboards 解压后总大小超过上限".to_string(),
                ));
            }
            out.push(ClipboardEntry {
                content,
                compress: false,
                ..entry.clone()
            });
        }
        Ok(out)
    }
}

/// 客户端 -> 服务端：心跳探测。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PingMsg {
    /// 客户端发送时刻（毫秒时间戳，由客户端自定义时钟）
    pub ts_ms: u64,
}

/// 服务端 -> 客户端：心跳应答。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PongMsg {
    /// 原样回传 Ping 中的 ts_ms，用于计算往返延迟
    pub ts_ms: u64,
    /// 被控端当前时间（毫秒时间戳）
    pub host_ts_ms: u64,
}

/// 双向：延迟探针（对应 RustDesk 的 `TestDelay`）。
///
/// 被控端与视频帧走同一条连接发送探针，主控端收到后原样回显；
/// 被控端用“发送到收到回显”的耗时衡量视频帧之前的队列延迟。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TestDelayMsg {
    /// 探针发起时间（仅作透传字段，与 RustDesk 消息结构一致）
    pub time: i64,
    /// 是否由主控端发起；被控端发起的为 false，主控端只回显 `false` 的探针
    pub from_client: bool,
    /// 最近一次测得的延迟（毫秒）
    pub last_delay: u32,
    /// 当前码率（kbps）
    pub target_bitrate: u32,
}

/// 双向：主动断开通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByeMsg {
    pub reason: String,
}

/// 客户端 -> 服务端：动态调整推流参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityMsg {
    /// 目标帧率（1-60）
    pub fps: u8,
    /// JPEG 质量（1-100）
    pub quality: u8,
    /// 采集后缩放比例（百分比 25-100，100 表示原始分辨率）
    pub scale: u8,
}

/// 默认缩放比例（100%）。
pub fn default_quality_scale() -> u8 {
    100
}

impl QualityMsg {
    /// 构造画质参数。
    pub fn new(fps: u8, quality: u8, scale: u8) -> Self {
        Self {
            fps,
            quality,
            scale,
        }
    }

    /// 规范化到协议允许范围（帧率 1..=60，质量 10..=95，缩放 25..=100）。
    pub fn sanitized(&self) -> Self {
        Self {
            fps: self.fps.clamp(1, 60),
            quality: self.quality.clamp(10, 95),
            scale: if self.scale == 0 {
                100
            } else {
                self.scale.clamp(25, 100)
            },
        }
    }
}

/// 隐私屏实现方式（参照 RustDesk：抓屏排除优先，Magnifier / 虚拟显示兼容降级）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrivacyMode {
    /// 自动：优先使用 Win10 2004+ 的抓屏排除（WDA_EXCLUDEFROMCAPTURE），
    /// 不支持时降级为放大镜（Magnification API）采集并排除遮罩窗口，再不可用时降级为虚拟显示
    #[default]
    Auto,
    /// 强制使用抓屏排除（不支持则失败）
    ExcludeFromCapture,
    /// 强制使用放大镜（Magnification API）采集并排除遮罩窗口
    Magnifier,
    /// 强制使用虚拟显示驱动隐私屏（停用物理显示器并切到虚拟显示器）
    VirtualDisplay,
}

/// 双向：隐私屏开关与生效状态。
///
/// 主控端发送 `enabled` 请求开启/关闭被控端的隐私屏（遮蔽被控端物理屏幕、但不出现在抓屏结果中）；
/// 被控端应用后回发实际生效状态（`input_locked` 表示本机键鼠是否已被锁定，`message` 为说明）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrivacyMsg {
    pub enabled: bool,
    /// 是否同时锁定被控端本机键盘鼠标（远程注入的输入不受影响；被控端可按 Ctrl+P 退出）
    pub lock_input: bool,
    /// 隐私屏实现方式
    pub mode: PrivacyMode,
    /// 被控端回发：本机键鼠实际是否已被锁定
    pub input_locked: bool,
    /// 被控端回发：说明或失败原因
    pub message: String,
}

impl PrivacyMsg {
    /// 主控端发起请求。
    pub fn request(enabled: bool, lock_input: bool, mode: PrivacyMode) -> Self {
        Self {
            enabled,
            lock_input,
            mode,
            input_locked: false,
            message: String::new(),
        }
    }

    /// 被控端回发生效状态。
    pub fn state(enabled: bool, input_locked: bool, message: impl Into<String>) -> Self {
        Self {
            enabled,
            lock_input: input_locked,
            mode: PrivacyMode::Auto,
            input_locked,
            message: message.into(),
        }
    }
}

/// 远程系统快捷动作（参照 RustDesk 会话“安全注意序列 / 锁定 / 重启”菜单）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemActionKind {
    /// 发送 Ctrl+Alt+Del（需要被控端安装后台服务）
    CtrlAltDel,
    /// 锁定被控端工作站
    Lock,
    /// 重启被控端
    Restart,
}

impl SystemActionKind {
    /// 动作的中文名称（用于界面与日志）。
    pub fn label(self) -> &'static str {
        match self {
            Self::CtrlAltDel => "Ctrl+Alt+Del",
            Self::Lock => "锁定远端",
            Self::Restart => "重启远端",
        }
    }
}

/// 双向：远程系统快捷动作请求与执行结果。
///
/// 主控端发送 `action`（此时忽略 `ok/error`），被控端执行后回发同一结构的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemActionMsg {
    pub action: SystemActionKind,
    pub ok: bool,
    pub error: Option<String>,
}

impl SystemActionMsg {
    /// 主控端发起的动作请求。
    pub fn request(action: SystemActionKind) -> Self {
        Self {
            action,
            ok: false,
            error: None,
        }
    }

    /// 被控端回发的执行结果。
    pub fn result(action: SystemActionKind, result: Result<(), String>) -> Self {
        match result {
            Ok(()) => Self {
                action,
                ok: true,
                error: None,
            },
            Err(error) => Self {
                action,
                ok: false,
                error: Some(error),
            },
        }
    }
}

/// 文件块分块大小（参照 RustDesk，使用 128 KiB 分块）。
pub const FILE_CHUNK_SIZE: usize = 128 * 1024;

/// 单个文件块压缩前的最大数据长度（128 KiB），用于拒绝异常大的块与解压炸弹。
pub const MAX_FILE_CHUNK_DATA: usize = FILE_CHUNK_SIZE;

/// 文件块负载头长度：`id(4, BE) + flags(1)`。
pub const FILE_CHUNK_HEADER_LEN: usize = 5;

/// 文件块标记位：块数据使用 zlib/deflate 压缩。
pub const FILE_CHUNK_FLAG_COMPRESSED: u8 = 0x01;

/// 编码一个文件块负载：`id(4, BE) + flags(1) + data`。
///
/// 参照 RustDesk 的 `FileTransferBlock.compressed` 做法：尝试对块做快速压缩，
/// 仅当压缩后严格小于原始数据时才写入压缩块，否则保持原样。
pub fn encode_file_chunk(id: u32, data: &[u8]) -> Vec<u8> {
    let mut flags = 0u8;
    let mut wire = data.to_vec();
    if !data.is_empty() {
        use std::io::Write;
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        if encoder.write_all(data).is_ok()
            && let Ok(compressed) = encoder.finish()
            && compressed.len() < data.len()
        {
            wire = compressed;
            flags |= FILE_CHUNK_FLAG_COMPRESSED;
        }
    }
    let mut out = Vec::with_capacity(FILE_CHUNK_HEADER_LEN + wire.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.push(flags);
    out.extend_from_slice(&wire);
    out
}

/// 解码文件块负载，返回 `(文件 id, 解压后的数据)`。
pub fn decode_file_chunk(payload: &[u8]) -> Result<(u32, Vec<u8>), ProtocolError> {
    if payload.len() < FILE_CHUNK_HEADER_LEN {
        return Err(ProtocolError::InvalidFileChunk);
    }
    let id = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let flags = payload[4];
    if flags & !FILE_CHUNK_FLAG_COMPRESSED != 0 {
        return Err(ProtocolError::InvalidFileChunk);
    }
    let wire = &payload[FILE_CHUNK_HEADER_LEN..];
    if wire.len() > MAX_FILE_CHUNK_DATA {
        return Err(ProtocolError::InvalidFileChunk);
    }
    if flags & FILE_CHUNK_FLAG_COMPRESSED == 0 {
        return Ok((id, wire.to_vec()));
    }
    use std::io::Read;
    let mut decoder = flate2::read::ZlibDecoder::new(wire);
    let mut out = Vec::new();
    decoder
        .by_ref()
        .take(MAX_FILE_CHUNK_DATA as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| ProtocolError::InvalidFileChunk)?;
    if out.len() > MAX_FILE_CHUNK_DATA {
        return Err(ProtocolError::InvalidFileChunk);
    }
    Ok((id, out))
}

/// 音频帧最大负载长度（字节），用于拒绝异常大的 Opus 包。
pub const MAX_AUDIO_FRAME_DATA: usize = 16 * 1024;

/// Opus 编码支持的采样率（与 RustDesk 捕获端选择保持一致）。
pub const SUPPORTED_AUDIO_SAMPLE_RATES: [u32; 5] = [8000, 12000, 16000, 24000, 48000];

/// 切换控制端一次性 UUID 长度（16 字节随机数的小写十六进制字符数）。
pub const SWITCH_UUID_LEN: usize = 32;

/// 生成一次性的切换控制端 UUID。
pub fn generate_switch_uuid() -> String {
    crate::auth::random_hex(SWITCH_UUID_LEN / 2)
}

/// 校验切换控制端 UUID 格式（固定 32 位小写十六进制）。
pub fn is_valid_switch_uuid(s: &str) -> bool {
    s.len() == SWITCH_UUID_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 客户端 -> 服务端：切换控制端请求。
///
/// 对应 RustDesk 的 `SwitchSidesRequest`；由于局域网版本没有中转服务器解析对端地址，
/// 额外携带发出方本机的控制端口，供被控端按当前 TCP 来源 IP 回连。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchSidesMsg {
    /// 一次性切换 UUID（32 位小写十六进制）
    pub uuid: String,
    /// 发出方本机监听的控制端口
    pub control_port: u16,
}

impl SwitchSidesMsg {
    /// 校验消息内容是否合法。
    pub fn is_valid(&self) -> bool {
        is_valid_switch_uuid(&self.uuid) && self.control_port != 0
    }
}

/// 服务端 -> 客户端：远程音频格式（Opus 编码输出参数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormatMsg {
    /// 采样率（8/12/16/24/48 kHz）
    pub sample_rate: u32,
    /// 声道数（1 或 2）
    pub channels: u16,
}

impl AudioFormatMsg {
    /// 是否为受支持的 Opus 音频格式。
    pub fn is_supported(&self) -> bool {
        SUPPORTED_AUDIO_SAMPLE_RATES.contains(&self.sample_rate) && (1..=2).contains(&self.channels)
    }
}

/// 客户端 -> 服务端：远程音频开关（`enabled=false` 等价于 RustDesk 的 `disable-audio`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioControlMsg {
    /// 是否开启远端音频
    pub enabled: bool,
}

/// 客户端 -> 服务端：会话选项更新（可随会话中途切换，未携带的字段保持不变）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionOptionMsg {
    /// 会话结束后是否锁定被控端桌面（对应 RustDesk 的 `lock-after-session-end`）
    pub lock_after_session_end: Option<bool>,
    /// 是否在被控端本机屏幕叠加显示主控端光标与名称（对应 RustDesk 的 `show-my-cursor` 白板）
    pub show_my_cursor: Option<bool>,
    /// 是否阻止被控端本机用户输入（对应 RustDesk 的 `block-input` 选项）
    pub block_input: Option<bool>,
    /// 是否跟随远端光标自动切换显示器（对应 RustDesk 的 `follow-remote-cursor`）
    pub follow_remote_cursor: Option<bool>,
    /// 是否跟随远端前台窗口自动切换显示器（对应 RustDesk 的 `follow-remote-window`）
    pub follow_remote_window: Option<bool>,
}

/// 服务端 -> 客户端：跟随远端显示器切换。
///
/// 对应 RustDesk 的 `Misc.follow_current_display`：被控端发现远端光标或前台窗口
/// 跨到另一块显示器时，通知主控端切换到 `display`（DisplayInfo.index）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowCurrentDisplayMsg {
    /// 目标显示器序号（DisplayInfo.index）
    pub display: u32,
}

/// 被控端回执：阻止本机用户输入的最终结果（参照 RustDesk `BackNotification.BlockInputState`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum BlockInputState {
    /// 未知/未设置
    #[default]
    Unknown = 0,
    /// 成功阻止本机用户输入
    OnSucceeded = 2,
    /// 阻止本机用户输入失败
    OnFailed = 3,
    /// 成功恢复本机用户输入
    OffSucceeded = 4,
    /// 恢复本机用户输入失败
    OffFailed = 5,
}

impl BlockInputState {
    /// 转为线上枚举值。
    pub fn as_u32(self) -> u32 {
        self as u32
    }

    /// 由线上枚举值还原；未知取值返回 `None`。
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Unknown),
            2 => Some(Self::OnSucceeded),
            3 => Some(Self::OnFailed),
            4 => Some(Self::OffSucceeded),
            5 => Some(Self::OffFailed),
            _ => None,
        }
    }
}

/// 服务端 -> 客户端：后台操作结果通知（当前用于阻止用户输入状态回执）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackNotificationMsg {
    /// 阻止用户输入状态
    pub block_input_state: BlockInputState,
    /// 失败时的补充说明
    pub details: String,
}

/// 主控端 -> 被控端：切换虚拟显示器请求，或服务端回执。
///
/// 参照 RustDesk `ToggleVirtualDisplay`：`display=-1` 表示拔出全部虚拟显示器，
/// Amyuni 方案下 `on=true` 表示增加一块（最多 4 块），`on=false` 且 `display>=0`
/// 表示移除一块。回执额外携带 `ok/error` 与操作后的活动虚拟显示器数量 `count`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VirtualDisplayMsg {
    /// 虚拟显示器序号；`-1` 表示全部拔出
    pub display: i32,
    /// 是否启用（增加/移除）
    pub on: bool,
    /// 被控端回执：本次操作是否成功
    pub ok: bool,
    /// 被控端回执：操作后的活动虚拟显示器数量
    pub count: u32,
    /// 被控端回执：失败原因
    pub error: String,
}

/// 客户端 <-> 服务端：语音通话请求/关闭（参照 RustDesk `VoiceCallRequest`）。
///
/// `is_connect=true` 发起语音通话，`is_connect=false` 关闭当前语音通话。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceCallRequestMsg {
    /// 是否发起语音通话
    pub is_connect: bool,
    /// 请求时间戳（毫秒）
    pub req_timestamp: i64,
}

/// 服务端 <-> 客户端：语音通话应答（参照 RustDesk `VoiceCallResponse`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceCallResponseMsg {
    /// 是否接受本次语音通话
    pub accepted: bool,
    /// 对应请求的时间戳（毫秒）
    pub req_timestamp: i64,
    /// 应答时间戳（毫秒）
    pub ack_timestamp: i64,
}

/// 远端光标形状允许的最大边长（像素），用于拒绝异常大的光标负载。
pub const MAX_CURSOR_DIMENSION: u32 = 256;

/// 服务端 -> 客户端：远端鼠标光标位置与可见性。
///
/// 坐标使用被控端虚拟桌面绝对像素坐标（与 `DisplayInfo.origin_x/origin_y` 同坐标系），
/// 主控端按当前显示区域换算到画面内位置；对应 RustDesk 的 `CursorPosition`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPositionMsg {
    pub x: i32,
    pub y: i32,
    /// 被控端当前是否显示鼠标光标（如密码框、全屏应用可能隐藏）
    pub visible: bool,
}

/// 服务端 -> 客户端：远端鼠标光标形状。
///
/// `id` 为形状内容标识，同一形状只发送一次，主控端按 `id` 缓存纹理；
/// `rgba` 为紧凑的 RGBA8888 像素（长度必须等于 `width * height * 4`），
/// `hot_x/hot_y` 为热点像素坐标；对应 RustDesk 的 `CursorData`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorDataMsg {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    pub rgba: Vec<u8>,
}

impl CursorDataMsg {
    /// 校验尺寸、热点与像素负载是否合法。
    pub fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.width <= MAX_CURSOR_DIMENSION
            && self.height <= MAX_CURSOR_DIMENSION
            && self.hot_x <= self.width
            && self.hot_y <= self.height
            && self.rgba.len() == (self.width as usize) * (self.height as usize) * 4
    }
}

/// 客户端 -> 服务端：发送文件前的元数据。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileOffer {
    /// 本次文件传输的编号（同一次会话内唯一）
    pub id: u32,
    /// 文件名（不含路径）
    pub name: String,
    /// 文件字节数（目录为 0）
    pub size: u64,
    /// 传输完成后是否把该文件放入被控端剪贴板（供被控端 Ctrl+V 粘贴）
    pub to_clipboard: bool,
    /// 相对路径（支持文件夹递归传输，使用 `/` 分隔，如 `docs/sub/a.txt`）；
    /// 为空时等同于 `name`
    pub relative_path: String,
    /// 是否为目录（目录仅创建文件夹，不传数据）
    pub is_dir: bool,
    /// 文件指纹（大小+修改时间+路径哈希），用于断点续传时确认是同一文件
    pub fingerprint: String,
    /// 目标目录（文件管理器上传时指定被控端的当前目录；为空表示被控端默认接收目录）
    pub dest_dir: String,
}

impl FileOffer {
    /// 构造普通文件传输描述（不含目录与续传指纹）。
    pub fn new(id: u32, name: impl Into<String>, size: u64, to_clipboard: bool) -> Self {
        Self {
            id,
            name: name.into(),
            size,
            to_clipboard,
            relative_path: String::new(),
            is_dir: false,
            fingerprint: String::new(),
            dest_dir: String::new(),
        }
    }

    /// 实际使用的相对路径：优先 `relative_path`，否则使用 `name`。
    pub fn effective_relative_path(&self) -> &str {
        if self.relative_path.is_empty() {
            &self.name
        } else {
            &self.relative_path
        }
    }
}

/// 服务端 -> 客户端：是否接受本次文件传输。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileAccept {
    pub id: u32,
    pub accepted: bool,
    pub reason: Option<String>,
    /// 服务端已存在的临时文件字节数（断点续传起点），主控端从此偏移继续发送
    pub offset: u64,
}

/// 双向：取消正在进行的文件传输。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileCancel {
    pub id: u32,
    pub reason: String,
}

/// 被控端剪贴板文件列表中的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFileEntry {
    /// 相对名称（目录内条目使用 `/` 分隔，不带末尾斜杠）
    pub name: String,
    pub size: u64,
    /// 是否为目录条目（用于保留空目录与目录级剪贴板结构）
    pub is_dir: bool,
}

/// 服务端 -> 客户端：被控端剪贴板中出现文件列表（主控端可拉取同步）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteClipboardFiles {
    /// 剪贴板文件批次号（每次变化递增）
    pub batch: u32,
    pub files: Vec<RemoteFileEntry>,
}

/// 客户端 -> 服务端：请求下载被控端文件。
///
/// - `batch > 0`：按 [`RemoteClipboardFiles`] 批次中的 `index` 拉取；
/// - `path = Some(...)`：按绝对路径下载（会话内“下载远端文件”）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilePullRequest {
    /// 下载任务编号（由主控端分配，用于 Chunk/Cancel 关联）
    pub id: u32,
    pub batch: u32,
    pub index: u32,
    pub path: Option<String>,
    /// 从被控端文件的哪个偏移开始传输（断点续传）
    pub offset: u64,
    /// 下载完成后是否加入主控端剪贴板（远端剪贴板文件同步）
    pub to_clipboard: bool,
}

/// 服务端 -> 客户端：开始下载（成功时含文件大小与起始偏移）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadStart {
    pub id: u32,
    pub ok: bool,
    pub name: String,
    pub size: u64,
    /// 被控端实际采用的起始偏移（断点续传位置）
    pub offset: u64,
    /// 远端剪贴板批次中的相对路径（用于在主控端保留目录结构）；按路径下载时为空
    pub relative_path: String,
    /// 本次下载条目是否为目录（目录条目只创建本地目录，没有数据块）
    pub is_dir: bool,
    pub reason: Option<String>,
}

/// 客户端 -> 服务端：文件数据已全部发送完毕。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDone {
    pub id: u32,
}

/// 服务端 -> 客户端：文件接收结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileResult {
    pub id: u32,
    pub ok: bool,
    /// 成功时文件在被控端的保存路径
    pub path: Option<String>,
    /// 失败原因
    pub reason: Option<String>,
}

/// 终端输出压缩阈值（参照 RustDesk terminal_service 的 `COMPRESS_THRESHOLD`）。
pub const TERMINAL_COMPRESS_THRESHOLD: usize = 512;
/// 解压后终端数据的最大字节数，防止恶意压缩帧耗尽内存。
pub const MAX_TERMINAL_DATA: usize = 1024 * 1024;

/// 客户端 -> 服务端（TerminalAction）：关闭终端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloseTerminal {
    pub terminal_id: i32,
}

/// 客户端 -> 服务端：打开终端请求（`terminal_id = 0` 表示由被控端分配）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenTerminal {
    pub terminal_id: i32,
    pub rows: u32,
    pub cols: u32,
}

/// 客户端 -> 服务端：调整终端窗口尺寸。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeTerminal {
    pub terminal_id: i32,
    pub rows: u32,
    pub cols: u32,
}

/// 双向终端数据块（输入或输出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalData {
    pub terminal_id: i32,
    pub data: Vec<u8>,
    /// 数据是否经过 zlib 压缩（接近 RustDesk 在超过阈值时压缩、且压缩后更小才标记的做法）
    pub compressed: bool,
}

/// 客户端 -> 服务端：终端操作（对应 RustDesk 的 TerminalAction oneof）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalActionMsg {
    Open(OpenTerminal),
    Data(TerminalData),
    Resize(ResizeTerminal),
    Close(CloseTerminal),
}

/// 服务端 -> 客户端：终端已打开。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalOpened {
    pub terminal_id: i32,
    pub success: bool,
    pub message: String,
    pub pid: u32,
    /// 持久终端服务 ID（对照 RustDesk 字段保留；当前为空表示随会话结束清理）
    pub service_id: String,
    /// 可恢复的持久会话编号列表
    pub persistent_sessions: Vec<i32>,
    /// 下一条数据响应是否在重放缓存输出
    pub replay_terminal_output: bool,
}

/// 服务端 -> 客户端：终端已关闭。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalClosed {
    pub terminal_id: i32,
    pub exit_code: i32,
}

/// 服务端 -> 客户端：终端错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalError {
    pub terminal_id: i32,
    pub message: String,
}

/// 服务端 -> 客户端：终端响应（对应 RustDesk 的 TerminalResponse oneof）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalResponseMsg {
    Opened(TerminalOpened),
    Data(TerminalData),
    Closed(TerminalClosed),
    Error(TerminalError),
}

/// 按 RustDesk 终端服务的阈值策略压缩输出：仅超过阈值且压缩后确实更小时才采用压缩。
pub fn compress_terminal_data(data: &[u8]) -> (Vec<u8>, bool) {
    use std::io::Write;
    if data.len() <= TERMINAL_COMPRESS_THRESHOLD {
        return (data.to_vec(), false);
    }
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    if encoder.write_all(data).is_ok() {
        if let Ok(compressed) = encoder.finish() {
            if compressed.len() < data.len() {
                return (compressed, true);
            }
        }
    }
    (data.to_vec(), false)
}

/// 解压终端输出（带解压后大小上限）。
pub fn decompress_terminal_data(data: &[u8]) -> Result<Vec<u8>, ProtocolError> {
    use std::io::Read;
    let decoder = flate2::read::ZlibDecoder::new(data);
    let mut limited = decoder.take((MAX_TERMINAL_DATA + 1) as u64);
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| ProtocolError::Protobuf(format!("终端数据解压失败: {e}")))?;
    if out.len() > MAX_TERMINAL_DATA {
        return Err(ProtocolError::FrameTooLarge(out.len()));
    }
    Ok(out)
}

#[cfg(test)]
#[path = "message_tests.rs"]
mod tests;
