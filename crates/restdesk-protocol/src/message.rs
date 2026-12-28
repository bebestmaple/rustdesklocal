//! 控制消息结构（除视频帧外均以 JSON 承载）以及视频帧二进制负载的编解码。

use serde::{Deserialize, Serialize};

use crate::crypto::EncryptionMode;
use crate::frame::ProtocolError;
use crate::key::KeyCode;

/// 将消息结构序列化为 JSON 字节。
pub fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtocolError> {
    serde_json::to_vec(value).map_err(ProtocolError::from)
}

/// 从 JSON 字节反序列化消息结构。
pub fn decode_json<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, ProtocolError> {
    serde_json::from_slice(bytes).map_err(ProtocolError::from)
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnType {
    /// 远程桌面控制
    #[default]
    Desktop,
    /// 查看被控端摄像头画面（参照 RustDesk 的 View Camera）
    ViewCamera,
    /// 仅传输文件（参照 RustDesk 的 File Transfer 独立连接，不采集屏幕也不接受键鼠输入）
    FileTransfer,
}

/// 单次连接授予被控端能力的细项权限（参照 RustDesk 的 `enable-*` 权限开关）。
///
/// 缺省全部为 `true`，以兼容未携带权限字段的旧版报文。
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
}

impl PermissionKind {
    /// 全部权限细项（界面按固定顺序展示）。
    pub const ALL: [Self; 7] = [
        Self::KeyboardMouse,
        Self::Clipboard,
        Self::FileTransfer,
        Self::PrivacyMode,
        Self::Audio,
        Self::Recording,
        Self::Camera,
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
        }
    }
}

/// 服务端 -> 客户端：认证挑战。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
    #[serde(default)]
    pub encryption: EncryptionMode,
    /// 被控端的连接审批方式；旧版报文缺省按密码验证处理
    #[serde(default)]
    pub approval_mode: ApprovalMode,
}

/// 客户端 -> 服务端：认证请求。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthRequest {
    /// 主控端设备名（用于被控端界面展示）
    pub client_name: String,
    /// HMAC-SHA256(password, nonce) 的小写十六进制
    pub hmac: String,
    /// 是否请求控制权（本期全部连接均为控制会话，字段预留）
    #[serde(default)]
    pub want_control: bool,
    /// 主控端随机数（十六进制字符串），参与会话密钥派生
    #[serde(default)]
    pub client_nonce: String,
    /// 主控端的传输加密设置
    #[serde(default)]
    pub encryption: EncryptionMode,
    /// 双重认证（2FA）动态验证码；未启用的被控端可忽略
    #[serde(default)]
    pub totp_code: String,
    /// 主控端本机设备码（用于受信任设备识别）
    #[serde(default)]
    pub client_device_id: String,
    /// 受信任设备令牌（此前通过双重认证并勾选记住设备时获得）
    #[serde(default)]
    pub trust_token: String,
    /// 本次通过双重认证后是否请求记住此设备（30 天）
    #[serde(default)]
    pub remember_device: bool,
    /// 切换控制端回连时携带的一次性 UUID；普通密码连接为空
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub switch_uuid: String,
    /// 连接类型：远程桌面或查看摄像头（参照 RustDesk 的 ConnType）
    #[serde(default)]
    pub conn_type: ConnType,
}

/// 受信任设备令牌（被控端通过双重认证后下发给主控端，后续连接可跳过 2FA）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustGrant {
    /// 随机令牌明文，仅返回给主控端一次
    pub token: String,
    /// 过期时间（Unix 秒）
    pub expires_at: u64,
}

/// 被控端保存的受信任设备记录（仅保存令牌 SHA-256 摘要，不保存明文令牌）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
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
            Self::ApprovalDenied => "被控端拒绝了本次连接请求",
            Self::ApprovalTimeout => "等待被控端点击接受超时",
            Self::TotpRequired => "被控端已启用双重认证，请输入动态验证码",
            Self::BadTotp => "双重认证验证码错误",
            Self::SwitchRejected => "切换控制端授权无效、已使用或已过期",
            Self::CameraNotAllowed => "被控端未允许查看摄像头",
            Self::CameraUnavailable => "被控端没有可用的摄像头",
            Self::FileTransferNotAllowed => "被控端未允许文件传输",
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

/// 单个显示器的信息（多显示器切换使用）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayInfo {
    /// 显示器序号（0 起，按虚拟桌面坐标排序）
    pub index: u32,
    /// 显示器名称（如 `\\.\DISPLAY1`）
    #[serde(default)]
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// 左上角在虚拟桌面中的坐标（可为负）
    pub origin_x: i32,
    pub origin_y: i32,
    /// 是否为主显示器
    #[serde(default)]
    pub primary: bool,
}

/// 认证通过后下发的会话信息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInfo {
    pub device_id: String,
    pub hostname: String,
    pub screen_width: u32,
    pub screen_height: u32,
    /// 当前目标帧率
    pub fps: u8,
    /// 当前 JPEG 质量（1-100）
    pub quality: u8,
    /// 握手协商后当前使用的显示器序号
    #[serde(default)]
    pub display_index: u32,
    /// 被控端全部显示器列表
    #[serde(default)]
    pub displays: Vec<DisplayInfo>,
    /// 本次会话连接类型（桌面或摄像头）
    #[serde(default)]
    pub conn_type: ConnType,
}

/// 服务端 -> 客户端：认证结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AuthFail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<SessionInfo>,
    /// 是否启用了帧级加密传输（握手完成后生效）
    #[serde(default)]
    pub encryption: bool,
    /// 被控端授予本次会话的权限（旧版报文缺省全部允许）
    #[serde(default)]
    pub permissions: Permissions,
    /// 通过双重认证后新授予的受信任设备令牌
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_grant: Option<TrustGrant>,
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
        }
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
        }
    }
}

/// 双向：显示器切换请求 / 当前显示器信息。
///
/// 主控端请求时只需填 `index`；被控端回发时填充完整的当前显示器信息。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayMsg {
    pub index: u32,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default)]
    pub origin_x: i32,
    #[serde(default)]
    pub origin_y: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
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
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayListMsg {
    #[serde(default)]
    pub displays: Vec<DisplayInfo>,
}

/// 剪贴板图片负载头长度：`width(4,BE) + height(4,BE)`。
pub const IMAGE_PAYLOAD_HEADER_LEN: usize = 8;

/// 剪贴板图片负载只读视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImagePayloadData<'a> {
    pub width: u32,
    pub height: u32,
    /// PNG 图片数据
    pub png: &'a [u8],
}

/// 拥有所有权的剪贴板图片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedClipboardImage {
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

impl ImagePayloadData<'_> {
    pub fn to_owned_image(&self) -> OwnedClipboardImage {
        OwnedClipboardImage {
            width: self.width,
            height: self.height,
            png: self.png.to_vec(),
        }
    }
}

/// 编码剪贴板图片负载：`width(4,BE) + height(4,BE) + PNG`。
/// 宽高未知时允许传 0（平台层会按 PNG 实际尺寸处理）。
pub fn encode_image_payload(width: u32, height: u32, png: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(IMAGE_PAYLOAD_HEADER_LEN + png.len());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(png);
    out
}

/// 解析剪贴板图片负载。
pub fn decode_image_payload(payload: &[u8]) -> Result<ImagePayloadData<'_>, ProtocolError> {
    if payload.len() <= IMAGE_PAYLOAD_HEADER_LEN {
        return Err(ProtocolError::InvalidImagePayload);
    }
    let width = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let height = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    let png = &payload[IMAGE_PAYLOAD_HEADER_LEN..];
    if png.is_empty() {
        return Err(ProtocolError::InvalidImagePayload);
    }
    Ok(ImagePayloadData { width, height, png })
}

/// 视频帧二进制负载头长度：
/// `seq(4) + ts_ms(4) + width(2) + height(2)`。
pub const VIDEO_HEADER_LEN: usize = 12;

/// 视频帧负载的只读视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameData<'a> {
    /// 帧序号（从 1 开始递增）
    pub seq: u32,
    /// 被控端时间戳（毫秒，相对会话开始）
    pub ts_ms: u32,
    pub width: u16,
    pub height: u16,
    /// JPEG 压缩数据
    pub jpeg: &'a [u8],
}

impl<'a> VideoFrameData<'a> {
    /// 复制为拥有所有权的帧（用于跨线程传递）。
    pub fn to_owned_frame(&self) -> OwnedVideoFrame {
        OwnedVideoFrame {
            seq: self.seq,
            ts_ms: self.ts_ms,
            width: self.width,
            height: self.height,
            jpeg: self.jpeg.to_vec(),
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
    pub jpeg: Vec<u8>,
}

/// 编码视频帧负载：
/// `seq(4,BE) + ts_ms(4,BE) + width(2,BE) + height(2,BE) + jpeg`。
pub fn encode_video_payload(seq: u32, ts_ms: u32, width: u16, height: u16, jpeg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(VIDEO_HEADER_LEN + jpeg.len());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ts_ms.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(jpeg);
    out
}

/// 解析视频帧负载。
pub fn decode_video_payload(payload: &[u8]) -> Result<VideoFrameData<'_>, ProtocolError> {
    if payload.len() < VIDEO_HEADER_LEN {
        return Err(ProtocolError::InvalidVideoPayload);
    }
    let seq = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let ts_ms = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    let width = u16::from_be_bytes([payload[8], payload[9]]);
    let height = u16::from_be_bytes([payload[10], payload[11]]);
    let jpeg = &payload[VIDEO_HEADER_LEN..];
    if width == 0 || height == 0 || jpeg.is_empty() {
        return Err(ProtocolError::InvalidVideoPayload);
    }
    Ok(VideoFrameData {
        seq,
        ts_ms,
        width,
        height,
        jpeg,
    })
}

/// 鼠标按键。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// 键盘输入模式（参照 RustDesk 的键盘模式：1:1 传输 / 翻译模式 / 传统模式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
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
        /// 键盘输入模式；旧版本报文缺省时为翻译模式
        #[serde(default)]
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
        #[serde(default)]
        alt_right: bool,
    },
    /// 主控端本机光标位置（参照 RustDesk show_my_cursor / 白板叠加层）：
    /// 仅在被控端画面上叠加主控端指针，不注入本机输入；只读模式下也可发送。
    PeerCursor { x: i32, y: i32, visible: bool },
}

/// 双向：剪贴板文本。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardMsg {
    pub text: String,
}

/// 会话内文字聊天消息（参照 RustDesk 的 `ChatMessage`，双向同格式）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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

/// 端口转发单个数据帧的最大负载字节数。
pub const MAX_PORT_FORWARD_CHUNK: usize = 64 * 1024;

/// 客户端 -> 服务端：请求建立一条 TCP 端口转发（参照 RustDesk 端口转发）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortForwardOpen {
    /// 转发连接编号，由主控端分配
    pub id: u32,
    /// 被控端要连接的目标地址（`主机:端口`）
    pub target: String,
}

/// 服务端 -> 客户端：端口转发建立结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortForwardResult {
    pub id: u32,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 双向：关闭一条端口转发。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortForwardClose {
    pub id: u32,
}

/// 编码端口转发数据帧负载：`id(4,BE) + 数据`。
pub fn encode_port_forward_data(id: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// 解码端口转发数据帧负载；长度不足或数据超过上限返回 `None`。
pub fn decode_port_forward_data(payload: &[u8]) -> Option<(u32, &[u8])> {
    if payload.len() < 4 || payload.len() - 4 > MAX_PORT_FORWARD_CHUNK {
        return None;
    }
    let id = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    Some((id, &payload[4..]))
}

/// 独立远程文件管理器支持的操作类型（参照 RustDesk 文件传输界面）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirRequest {
    /// 请求编号，用于匹配响应
    pub id: u32,
    pub op: DirOp,
    #[serde(default)]
    pub path: String,
    /// 附加参数：重命名操作为新名称（不含路径）
    #[serde(default, skip_serializing_if = "String::is_empty")]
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    /// 完整路径
    pub path: String,
    pub is_dir: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub modified_ms: u64,
    #[serde(default)]
    pub hidden: bool,
}

/// 服务端 -> 客户端：文件管理器响应。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirResponse {
    pub id: u32,
    pub ok: bool,
    /// 当前列出的目录（列表/主页操作）或操作目标路径
    #[serde(default)]
    pub path: String,
    /// 被控端用户主目录
    #[serde(default)]
    pub home: String,
    /// 上级目录；已是根目录时为 `None`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default)]
    pub entries: Vec<DirEntryInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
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

/// 双向：剪贴板富文本（参照 RustDesk 同时同步 HTML 与 RTF 剪贴板格式）。
///
/// 三种字段均可选，通常 HTML 与 RTF 会附带纯文本回退；空字段不参与序列化。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardRichMsg {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// SVG 矢量图文本（参照 RustDesk 的 ImageSvg 剪贴板格式）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub svg: Option<String>,
    /// Excel 专用 `XML Spreadsheet` 数据（保留单元格格式/公式）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excel_xml: Option<String>,
}

impl ClipboardRichMsg {
    /// 是否没有携带任何有效内容。
    pub fn is_empty(&self) -> bool {
        let empty = |v: &Option<String>| v.as_deref().is_none_or(str::is_empty);
        empty(&self.html)
            && empty(&self.rtf)
            && empty(&self.text)
            && empty(&self.svg)
            && empty(&self.excel_xml)
    }
}

/// 客户端 -> 服务端：心跳探测。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PingMsg {
    /// 客户端发送时刻（毫秒时间戳，由客户端自定义时钟）
    pub ts_ms: u64,
}

/// 服务端 -> 客户端：心跳应答。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct TestDelayMsg {
    /// 探针发起时间（仅作透传字段，兼容 RustDesk 消息结构）
    #[serde(default)]
    pub time: i64,
    /// 是否由主控端发起；被控端发起的为 false，主控端只回显 `false` 的探针
    #[serde(default)]
    pub from_client: bool,
    /// 最近一次测得的延迟（毫秒）
    #[serde(default)]
    pub last_delay: u32,
    /// 当前码率（kbps）
    #[serde(default)]
    pub target_bitrate: u32,
}

/// 双向：主动断开通知。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ByeMsg {
    #[serde(default)]
    pub reason: String,
}

/// 客户端 -> 服务端：动态调整推流参数。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QualityMsg {
    /// 目标帧率（1-60）
    pub fps: u8,
    /// JPEG 质量（1-100）
    pub quality: u8,
    /// 采集后缩放比例（百分比 25-100，100 表示原始分辨率）
    #[serde(default = "default_quality_scale")]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrivacyMsg {
    pub enabled: bool,
    /// 是否同时锁定被控端本机键盘鼠标（远程注入的输入不受影响；被控端可按 Ctrl+P 退出）
    #[serde(default)]
    pub lock_input: bool,
    /// 隐私屏实现方式
    #[serde(default)]
    pub mode: PrivacyMode,
    /// 被控端回发：本机键鼠实际是否已被锁定
    #[serde(default)]
    pub input_locked: bool,
    /// 被控端回发：说明或失败原因
    #[serde(default)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemActionMsg {
    pub action: SystemActionKind,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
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

/// 文件块负载头长度：`id(4, BE)`。
pub const FILE_CHUNK_HEADER_LEN: usize = 4;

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioControlMsg {
    /// 是否开启远端音频
    pub enabled: bool,
}

/// 客户端 -> 服务端：会话选项更新（可随会话中途切换，未携带的字段保持不变）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOptionMsg {
    /// 会话结束后是否锁定被控端桌面（对应 RustDesk 的 `lock-after-session-end`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_after_session_end: Option<bool>,
}

/// 客户端 <-> 服务端：语音通话请求/关闭（参照 RustDesk `VoiceCallRequest`）。
///
/// `is_connect=true` 发起语音通话，`is_connect=false` 关闭当前语音通话。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceCallRequestMsg {
    /// 是否发起语音通话
    pub is_connect: bool,
    /// 请求时间戳（毫秒）
    #[serde(default)]
    pub req_timestamp: i64,
}

/// 服务端 <-> 客户端：语音通话应答（参照 RustDesk `VoiceCallResponse`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceCallResponseMsg {
    /// 是否接受本次语音通话
    pub accepted: bool,
    /// 对应请求的时间戳（毫秒）
    #[serde(default)]
    pub req_timestamp: i64,
    /// 应答时间戳（毫秒）
    #[serde(default)]
    pub ack_timestamp: i64,
}

/// 远端光标形状允许的最大边长（像素），用于拒绝异常大的光标负载。
pub const MAX_CURSOR_DIMENSION: u32 = 256;

/// 服务端 -> 客户端：远端鼠标光标位置与可见性。
///
/// 坐标使用被控端虚拟桌面绝对像素坐标（与 `DisplayInfo.origin_x/origin_y` 同坐标系），
/// 主控端按当前显示区域换算到画面内位置；对应 RustDesk 的 `CursorPosition`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorPositionMsg {
    pub x: i32,
    pub y: i32,
    /// 被控端当前是否显示鼠标光标（如密码框、全屏应用可能隐藏）
    #[serde(default = "default_true")]
    pub visible: bool,
}

/// 服务端 -> 客户端：远端鼠标光标形状。
///
/// `id` 为形状内容标识，同一形状只发送一次，主控端按 `id` 缓存纹理；
/// `rgba` 为紧凑的 RGBA8888 像素（长度必须等于 `width * height * 4`），
/// `hot_x/hot_y` 为热点像素坐标；对应 RustDesk 的 `CursorData`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorDataMsg {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub hot_x: u32,
    #[serde(default)]
    pub hot_y: u32,
    #[serde(default)]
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

/// 单个文件块的最大数据长度（256 KiB），用于拒绝异常大的块。
pub const MAX_FILE_CHUNK_DATA: usize = 256 * 1024;

/// 编码一个文件块负载：`id(4, BE) + data`。
pub fn encode_file_chunk(id: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FILE_CHUNK_HEADER_LEN + data.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// 解码文件块负载，返回 `(文件 id, 数据切片)`。
pub fn decode_file_chunk(payload: &[u8]) -> Result<(u32, &[u8]), ProtocolError> {
    if payload.len() < FILE_CHUNK_HEADER_LEN {
        return Err(ProtocolError::InvalidFileChunk);
    }
    let id = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let data = &payload[FILE_CHUNK_HEADER_LEN..];
    if data.len() > MAX_FILE_CHUNK_DATA {
        return Err(ProtocolError::InvalidFileChunk);
    }
    Ok((id, data))
}

/// 客户端 -> 服务端：发送文件前的元数据。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileOffer {
    /// 本次文件传输的编号（同一次会话内唯一）
    pub id: u32,
    /// 文件名（不含路径）
    pub name: String,
    /// 文件字节数（目录为 0）
    pub size: u64,
    /// 传输完成后是否把该文件放入被控端剪贴板（供被控端 Ctrl+V 粘贴）
    #[serde(default)]
    pub to_clipboard: bool,
    /// 相对路径（支持文件夹递归传输，使用 `/` 分隔，如 `docs/sub/a.txt`）；
    /// 为空时等同于 `name`
    #[serde(default)]
    pub relative_path: String,
    /// 是否为目录（目录仅创建文件夹，不传数据）
    #[serde(default)]
    pub is_dir: bool,
    /// 文件指纹（大小+修改时间+路径哈希），用于断点续传时确认是同一文件
    #[serde(default)]
    pub fingerprint: String,
    /// 目标目录（文件管理器上传时指定被控端的当前目录；为空表示被控端默认接收目录）
    #[serde(default)]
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
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileAccept {
    pub id: u32,
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 服务端已存在的临时文件字节数（断点续传起点），主控端从此偏移继续发送
    #[serde(default)]
    pub offset: u64,
}

/// 双向：取消正在进行的文件传输。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileCancel {
    pub id: u32,
    #[serde(default)]
    pub reason: String,
}

/// 被控端剪贴板文件列表中的一项。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteFileEntry {
    /// 相对名称（目录内条目使用 `/` 分隔，不带末尾斜杠）
    pub name: String,
    pub size: u64,
    /// 是否为目录条目（用于保留空目录与目录级剪贴板结构）
    #[serde(default)]
    pub is_dir: bool,
}

/// 服务端 -> 客户端：被控端剪贴板中出现文件列表（主控端可拉取同步）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteClipboardFiles {
    /// 剪贴板文件批次号（每次变化递增）
    #[serde(default)]
    pub batch: u32,
    pub files: Vec<RemoteFileEntry>,
}

/// 客户端 -> 服务端：请求下载被控端文件。
///
/// - `batch > 0`：按 [`RemoteClipboardFiles`] 批次中的 `index` 拉取；
/// - `path = Some(...)`：按绝对路径下载（会话内“下载远端文件”）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FilePullRequest {
    /// 下载任务编号（由主控端分配，用于 Chunk/Cancel 关联）
    pub id: u32,
    #[serde(default)]
    pub batch: u32,
    #[serde(default)]
    pub index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 从被控端文件的哪个偏移开始传输（断点续传）
    #[serde(default)]
    pub offset: u64,
    /// 下载完成后是否加入主控端剪贴板（远端剪贴板文件同步）
    #[serde(default)]
    pub to_clipboard: bool,
}

/// 服务端 -> 客户端：开始下载（成功时含文件大小与起始偏移）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DownloadStart {
    pub id: u32,
    pub ok: bool,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: u64,
    /// 被控端实际采用的起始偏移（断点续传位置）
    #[serde(default)]
    pub offset: u64,
    /// 远端剪贴板批次中的相对路径（用于在主控端保留目录结构）；按路径下载时为空
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub relative_path: String,
    /// 本次下载条目是否为目录（目录条目只创建本地目录，没有数据块）
    #[serde(default)]
    pub is_dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 客户端 -> 服务端：文件数据已全部发送完毕。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileDone {
    pub id: u32,
}

/// 服务端 -> 客户端：文件接收结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileResult {
    pub id: u32,
    pub ok: bool,
    /// 成功时文件在被控端的保存路径
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 失败原因
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 挑战消息_json_往返() {
        let msg = Challenge {
            protocol: 1,
            device_id: "123456789".into(),
            hostname: "DESKTOP-ABC".into(),
            nonce: "0a0b".into(),
            encryption: EncryptionMode::Preferred,
            approval_mode: ApprovalMode::Both,
        };
        let bytes = encode_json(&msg).unwrap();
        let back: Challenge = decode_json(&bytes).unwrap();
        assert_eq!(back, msg);
        // encryption 与 approval_mode 缺省时兼容旧报文
        let legacy: Challenge =
            decode_json(br#"{"protocol":1,"device_id":"1","hostname":"h","nonce":"n"}"#).unwrap();
        assert_eq!(legacy.encryption, EncryptionMode::Preferred);
        assert_eq!(legacy.approval_mode, ApprovalMode::Password);
        assert!(!legacy.approval_mode.requires_click());
        assert!(legacy.approval_mode.requires_password());
        // 点击同意模式不需要密码
        assert!(!ApprovalMode::Click.requires_password());
        assert!(ApprovalMode::Click.requires_click());
        assert!(ApprovalMode::Both.requires_click());
    }

    #[test]
    fn 权限与验证方式_json_兼容默认值() {
        let perms = Permissions {
            keyboard_mouse: true,
            clipboard: false,
            file_transfer: true,
            privacy_mode: false,
            audio: true,
            recording: false,
            camera: true,
        };
        let back: Permissions = decode_json(&encode_json(&perms).unwrap()).unwrap();
        assert_eq!(back, perms);
        // 缺省字段全部允许
        let legacy: Permissions = decode_json(b"{}").unwrap();
        assert_eq!(legacy, Permissions::all());
        // 旧 AuthResult 没有 permissions 字段时默认全部允许
        let legacy_result: AuthResult = decode_json(
            br#"{"ok":true,"encryption":false,"info":{"device_id":"1","hostname":"h","screen_width":1,"screen_height":1,"fps":15,"quality":70}}"#,
        )
        .unwrap();
        assert_eq!(legacy_result.permissions, Permissions::all());
        // 权限细项读写
        let mut p = Permissions::all();
        for kind in PermissionKind::ALL {
            assert!(p.get(kind));
            p.set(kind, false);
            assert!(!p.get(kind));
        }
        assert!(
            !p.keyboard_mouse
                && !p.clipboard
                && !p.file_transfer
                && !p.privacy_mode
                && !p.audio
                && !p.recording
                && !p.camera
        );
        // 验证方式属性与序列化
        assert!(VerificationMethod::Both.allows_one_time());
        assert!(VerificationMethod::Both.allows_permanent());
        assert!(VerificationMethod::OneTime.allows_one_time());
        assert!(!VerificationMethod::OneTime.allows_permanent());
        assert!(VerificationMethod::Permanent.allows_permanent());
        assert!(!VerificationMethod::Permanent.allows_one_time());
        for v in [
            VerificationMethod::OneTime,
            VerificationMethod::Permanent,
            VerificationMethod::Both,
        ] {
            let back: VerificationMethod = decode_json(&encode_json(&v).unwrap()).unwrap();
            assert_eq!(back, v);
            assert!(!v.zh_name().is_empty());
        }
        for m in [
            ApprovalMode::Password,
            ApprovalMode::Click,
            ApprovalMode::Both,
        ] {
            let back: ApprovalMode = decode_json(&encode_json(&m).unwrap()).unwrap();
            assert_eq!(back, m);
            assert!(!m.zh_name().is_empty());
        }
    }

    #[test]
    fn 认证请求_json_字段名固定() {
        let req = AuthRequest {
            client_name: "pc".into(),
            hmac: "abcd".into(),
            want_control: true,
            client_nonce: "0f1e".into(),
            encryption: EncryptionMode::Required,
            totp_code: "123456".into(),
            client_device_id: "dev-1".into(),
            trust_token: "tok".into(),
            remember_device: true,
            switch_uuid: "0123456789abcdef0123456789abcdef".into(),
            conn_type: ConnType::Desktop,
        };
        let json = String::from_utf8(encode_json(&req).unwrap()).unwrap();
        assert!(json.contains("\"switch_uuid\":\"0123456789abcdef0123456789abcdef\""));
        assert!(json.contains("\"client_name\""));
        assert!(json.contains("\"hmac\""));
        assert!(json.contains("\"want_control\":true"));
        assert!(json.contains("\"client_nonce\":\"0f1e\""));
        assert!(json.contains("\"encryption\":\"required\""));
        assert!(json.contains("\"conn_type\":\"desktop\""));
        // 旧字段缺省时可反序列化
        let back: AuthRequest = decode_json(br#"{"client_name":"a","hmac":"b"}"#).unwrap();
        assert!(!back.want_control);
        assert_eq!(back.client_nonce, "");
        assert_eq!(back.switch_uuid, "");
        // 切换 UUID 生成与格式校验
        let uuid = generate_switch_uuid();
        assert!(is_valid_switch_uuid(&uuid));
        assert_eq!(uuid.len(), SWITCH_UUID_LEN);
        assert!(!is_valid_switch_uuid("ABCDEF0123456789abcdef0123456789"));
        assert!(!is_valid_switch_uuid("short"));
        assert!(!is_valid_switch_uuid("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"));
        // 切换控制端消息往返与合法性
        let msg = SwitchSidesMsg {
            uuid: uuid.clone(),
            control_port: 21118,
        };
        assert!(msg.is_valid());
        let decoded: SwitchSidesMsg = decode_json(&encode_json(&msg).unwrap()).unwrap();
        assert_eq!(decoded, msg);
        assert!(
            !SwitchSidesMsg {
                uuid,
                control_port: 0
            }
            .is_valid()
        );
        assert_eq!(
            AuthFail::SwitchRejected.zh_message(),
            "切换控制端授权无效、已使用或已过期"
        );
        assert_eq!(back.encryption, EncryptionMode::Preferred);
        assert_eq!(back.client_device_id, "");
        assert_eq!(back.trust_token, "");
        assert!(!back.remember_device);
        assert_eq!(back.conn_type, ConnType::Desktop);
        // 查看摄像头连接类型可往返
        let cam = AuthRequest {
            conn_type: ConnType::ViewCamera,
            ..req.clone()
        };
        let cam_back: AuthRequest = decode_json(&encode_json(&cam).unwrap()).unwrap();
        assert_eq!(cam_back.conn_type, ConnType::ViewCamera);
        // 独立文件传输连接类型可往返，且与摄像头/桌面类型互不混淆
        let ft = AuthRequest {
            conn_type: ConnType::FileTransfer,
            ..req
        };
        let ft_back: AuthRequest = decode_json(&encode_json(&ft).unwrap()).unwrap();
        assert_eq!(ft_back.conn_type, ConnType::FileTransfer);
        assert_eq!(
            AuthFail::FileTransferNotAllowed.zh_message(),
            "被控端未允许文件传输"
        );
    }

    #[test]
    fn 摄像头权限与失败原因() {
        let mut p = Permissions::default();
        assert!(p.camera);
        assert!(p.get(PermissionKind::Camera));
        p.set(PermissionKind::Camera, false);
        assert!(!p.camera);
        assert!(!p.get(PermissionKind::Camera));
        assert_eq!(PermissionKind::Camera.zh_name(), "查看摄像头");
        assert_eq!(
            AuthFail::CameraNotAllowed.zh_message(),
            "被控端未允许查看摄像头"
        );
        assert_eq!(
            AuthFail::CameraUnavailable.zh_message(),
            "被控端没有可用的摄像头"
        );
    }

    #[test]
    fn 认证结果携带受信任设备授权() {
        let r = AuthResult::success_with(
            SessionInfo {
                device_id: "dev".into(),
                hostname: "host".into(),
                screen_width: 1920,
                screen_height: 1080,
                fps: 30,
                quality: 70,
                display_index: 0,
                displays: Vec::new(),
                conn_type: ConnType::Desktop,
            },
            false,
            Permissions::default(),
        )
        .with_trust_grant(Some(TrustGrant {
            token: "abc".into(),
            expires_at: 123,
        }));
        let back: AuthResult = decode_json(&encode_json(&r).unwrap()).unwrap();
        let g = back.trust_grant.unwrap();
        assert_eq!(g.token, "abc");
        assert_eq!(g.expires_at, 123);
        // 旧报文缺省字段可反序列化
        let old: AuthResult = decode_json(br#"{"ok":true}"#).unwrap();
        assert!(old.trust_grant.is_none());
    }

    #[test]
    fn 认证结果成功与失败结构正确() {
        let info = SessionInfo {
            device_id: "111111111".into(),
            hostname: "h".into(),
            screen_width: 1920,
            screen_height: 1080,
            fps: 15,
            quality: 70,
            display_index: 0,
            displays: vec![DisplayInfo {
                index: 0,
                name: r"\\.\DISPLAY1".into(),
                width: 1920,
                height: 1080,
                origin_x: 0,
                origin_y: 0,
                primary: true,
            }],
            conn_type: ConnType::Desktop,
        };
        let ok = AuthResult::success(info.clone());
        assert!(ok.ok && ok.reason.is_none() && ok.info.as_ref() == Some(&info));
        assert!(!ok.encryption);
        let enc = AuthResult::success_with_encryption(info.clone(), true);
        assert!(enc.encryption);
        let json = String::from_utf8(encode_json(&ok).unwrap()).unwrap();
        assert!(!json.contains("reason"));
        // 旧报文缺省 encryption=false，display 字段也有默认值
        let legacy: SessionInfo = decode_json(
            br#"{"device_id":"1","hostname":"h","screen_width":10,"screen_height":20,"fps":15,"quality":70}"#,
        )
        .unwrap();
        assert_eq!(legacy.display_index, 0);
        assert!(legacy.displays.is_empty());

        let fail = AuthResult::failure(AuthFail::BadPassword);
        assert!(!fail.ok && fail.info.is_none());
        let json = String::from_utf8(encode_json(&fail).unwrap()).unwrap();
        assert!(json.contains("\"reason\":\"bad_password\""));
        let back: AuthResult = decode_json(json.as_bytes()).unwrap();
        assert_eq!(back.reason, Some(AuthFail::BadPassword));
    }

    #[test]
    fn 认证失败原因中文说明齐全() {
        for r in [
            AuthFail::BadPassword,
            AuthFail::Busy,
            AuthFail::Paused,
            AuthFail::NotLan,
            AuthFail::ProtocolMismatch,
            AuthFail::EncryptionMismatch,
            AuthFail::Internal,
            AuthFail::NotAllowed,
            AuthFail::ApprovalDenied,
            AuthFail::ApprovalTimeout,
        ] {
            assert!(!r.zh_message().is_empty());
            // snake_case 序列化往返
            let bytes = encode_json(&r).unwrap();
            let back: AuthFail = decode_json(&bytes).unwrap();
            assert_eq!(back, r);
        }
    }

    #[test]
    fn 视频负载往返且头部为大端() {
        let jpeg = vec![0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9];
        let payload = encode_video_payload(42, 1234, 1920, 1080, &jpeg);
        assert_eq!(payload.len(), VIDEO_HEADER_LEN + jpeg.len());
        assert_eq!(&payload[0..4], &42u32.to_be_bytes());
        assert_eq!(&payload[4..8], &1234u32.to_be_bytes());
        assert_eq!(&payload[8..10], &1920u16.to_be_bytes());
        assert_eq!(&payload[10..12], &1080u16.to_be_bytes());

        let data = decode_video_payload(&payload).unwrap();
        assert_eq!(data.seq, 42);
        assert_eq!(data.ts_ms, 1234);
        assert_eq!(data.width, 1920);
        assert_eq!(data.height, 1080);
        assert_eq!(data.jpeg, &jpeg[..]);

        let owned = data.to_owned_frame();
        assert_eq!(owned.jpeg, jpeg);
        assert_eq!(owned.seq, 42);
    }

    #[test]
    fn 视频负载非法输入被拒绝() {
        assert_eq!(
            decode_video_payload(&[0u8; 5]),
            Err(ProtocolError::InvalidVideoPayload)
        );
        // 头部完整但 JPEG 为空
        let mut p = encode_video_payload(1, 1, 10, 10, &[]);
        assert_eq!(
            decode_video_payload(&p),
            Err(ProtocolError::InvalidVideoPayload)
        );
        // 宽高为 0
        p = encode_video_payload(1, 1, 0, 10, &[1]);
        assert_eq!(
            decode_video_payload(&p),
            Err(ProtocolError::InvalidVideoPayload)
        );
        p = encode_video_payload(1, 1, 10, 0, &[1]);
        assert_eq!(
            decode_video_payload(&p),
            Err(ProtocolError::InvalidVideoPayload)
        );
    }

    #[test]
    fn 输入事件_json_往返() {
        let events = vec![
            InputEvent::MouseMove { x: 10, y: -20 },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
                x: 1,
                y: 2,
            },
            InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: false,
                x: 3,
                y: 4,
            },
            InputEvent::MouseButton {
                button: MouseButton::Middle,
                pressed: true,
                x: 5,
                y: 6,
            },
            InputEvent::MouseWheel {
                delta: 120,
                x: 7,
                y: 8,
            },
            InputEvent::Key {
                code: KeyCode::A,
                pressed: true,
                mode: KeyboardMode::Map,
            },
            InputEvent::Key {
                code: KeyCode::F11,
                pressed: false,
                mode: KeyboardMode::Translate,
            },
            InputEvent::Key {
                code: KeyCode::ArrowLeft,
                pressed: true,
                mode: KeyboardMode::Legacy,
            },
            InputEvent::Text {
                text: "你好，RustDeskLocal 😀".into(),
            },
            InputEvent::Modifiers {
                ctrl: false,
                shift: true,
                alt: false,
                meta: true,
                alt_right: false,
            },
            InputEvent::PeerCursor {
                x: 123,
                y: -45,
                visible: true,
            },
            InputEvent::PeerCursor {
                x: 0,
                y: 0,
                visible: false,
            },
        ];
        for ev in events {
            let bytes = encode_json(&ev).unwrap();
            let back: InputEvent = decode_json(&bytes).unwrap();
            assert_eq!(back, ev);
        }
        // 旧版本报文缺少 mode 字段时按翻译模式兼容
        let legacy: InputEvent =
            decode_json(br#"{"kind":"key","code":"A","pressed":true}"#).unwrap();
        assert_eq!(
            legacy,
            InputEvent::Key {
                code: KeyCode::A,
                pressed: true,
                mode: KeyboardMode::Translate,
            }
        );
        // 校验 kind 标签命名
        let json =
            String::from_utf8(encode_json(&InputEvent::MouseMove { x: 1, y: 2 }).unwrap()).unwrap();
        assert!(json.contains("\"kind\":\"mouse_move\""));
        let json = String::from_utf8(
            encode_json(&InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
                x: 0,
                y: 0,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(json.contains("\"kind\":\"mouse_button\""));
        assert!(json.contains("\"button\":\"left\""));
    }

    #[test]
    fn 其他控制消息_json_往返() {
        let clip = ClipboardMsg {
            text: "你好，局域网".into(),
        };
        let back: ClipboardMsg = decode_json(&encode_json(&clip).unwrap()).unwrap();
        assert_eq!(back, clip);

        let ping = PingMsg {
            ts_ms: 1_700_000_000_123,
        };
        let back: PingMsg = decode_json(&encode_json(&ping).unwrap()).unwrap();
        assert_eq!(back, ping);

        let pong = PongMsg {
            ts_ms: 1,
            host_ts_ms: 2,
        };
        let back: PongMsg = decode_json(&encode_json(&pong).unwrap()).unwrap();
        assert_eq!(back, pong);

        let bye = ByeMsg {
            reason: "用户主动断开".into(),
        };
        let back: ByeMsg = decode_json(&encode_json(&bye).unwrap()).unwrap();
        assert_eq!(back, bye);
        // reason 缺省为空串
        let back: ByeMsg = decode_json(b"{}").unwrap();
        assert_eq!(back.reason, "");

        let q = QualityMsg::new(20, 80, 75);
        let back: QualityMsg = decode_json(&encode_json(&q).unwrap()).unwrap();
        assert_eq!(back, q);
        assert_eq!(q.sanitized(), q);
        // scale 缺省为 100，兼容旧报文
        let legacy: QualityMsg = decode_json(br#"{"fps":10,"quality":60}"#).unwrap();
        assert_eq!(legacy.scale, 100);
        // 越界参数被规范化
        let bad = QualityMsg::new(0, 200, 5).sanitized();
        assert_eq!((bad.fps, bad.quality, bad.scale), (1, 95, 25));
        assert_eq!(
            QualityMsg::new(200, 0, 0).sanitized(),
            QualityMsg::new(60, 10, 100)
        );
    }

    #[test]
    fn 非法_json_返回协议错误() {
        let r: Result<Challenge, _> = decode_json(b"{not json");
        assert!(matches!(r, Err(ProtocolError::Json(_))));
    }

    #[test]
    fn 隐私屏与文件传输消息_json_往返() {
        let p = PrivacyMsg::request(true, true, PrivacyMode::ExcludeFromCapture);
        let back: PrivacyMsg = decode_json(&encode_json(&p).unwrap()).unwrap();
        assert_eq!(back, p);
        assert!(back.lock_input);
        // 旧报文只含 enabled 时其余字段取默认值
        let legacy: PrivacyMsg = decode_json(br#"{"enabled":true}"#).unwrap();
        assert!(!legacy.lock_input);
        assert_eq!(legacy.mode, PrivacyMode::Auto);
        let st = PrivacyMsg::state(true, true, "已开启");
        assert!(st.enabled && st.input_locked && st.message == "已开启");
        // Magnifier 兼容模式可按 snake_case 往返
        let mag = PrivacyMsg::request(true, false, PrivacyMode::Magnifier);
        let mag_back: PrivacyMsg = decode_json(&encode_json(&mag).unwrap()).unwrap();
        assert_eq!(mag_back, mag);
        let mag_json = String::from_utf8(encode_json(&mag).unwrap()).unwrap();
        assert!(mag_json.contains("magnifier"));
        // VirtualDisplay 虚拟显示隐私屏模式同样可往返
        let vd = PrivacyMsg::request(true, true, PrivacyMode::VirtualDisplay);
        let vd_back: PrivacyMsg = decode_json(&encode_json(&vd).unwrap()).unwrap();
        assert_eq!(vd_back, vd);
        let vd_json = String::from_utf8(encode_json(&vd).unwrap()).unwrap();
        assert!(vd_json.contains("virtual_display"));

        let offer = FileOffer {
            id: 7,
            name: "年度报告.docx".into(),
            size: 1_234_567_890,
            to_clipboard: true,
            relative_path: "报告/年度报告.docx".into(),
            is_dir: false,
            fingerprint: "abc123".into(),
            dest_dir: r"D:\接收".into(),
        };
        let json = String::from_utf8(encode_json(&offer).unwrap()).unwrap();
        assert!(json.contains("\"to_clipboard\":true"));
        assert!(json.contains("\"relative_path\":\"报告/年度报告.docx\""));
        let back: FileOffer = decode_json(json.as_bytes()).unwrap();
        assert_eq!(back, offer);
        // 旧报文缺省字段兼容
        let back: FileOffer = decode_json(br#"{"id":1,"name":"a.txt","size":3}"#).unwrap();
        assert!(!back.to_clipboard);
        assert!(!back.is_dir);
        assert!(back.relative_path.is_empty());
        assert!(back.fingerprint.is_empty());
        assert_eq!(back.effective_relative_path(), "a.txt");
        assert_eq!(
            FileOffer::new(1, "x.bin", 9, false).effective_relative_path(),
            "x.bin"
        );

        let accept = FileAccept {
            id: 7,
            accepted: true,
            reason: None,
            offset: 4096,
        };
        let json = String::from_utf8(encode_json(&accept).unwrap()).unwrap();
        assert!(!json.contains("reason"));
        let back: FileAccept = decode_json(json.as_bytes()).unwrap();
        assert_eq!(back, accept);
        let legacy: FileAccept = decode_json(br#"{"id":1,"accepted":true}"#).unwrap();
        assert_eq!(legacy.offset, 0);

        let reject = FileAccept {
            id: 7,
            accepted: false,
            reason: Some("已有文件正在传输".into()),
            offset: 0,
        };
        assert_eq!(
            decode_json::<FileAccept>(&encode_json(&reject).unwrap()).unwrap(),
            reject
        );

        let done = FileDone { id: 7 };
        assert_eq!(
            decode_json::<FileDone>(&encode_json(&done).unwrap()).unwrap(),
            done
        );

        let ok = FileResult {
            id: 7,
            ok: true,
            path: Some(r"C:\Users\me\Downloads\RustDeskLocal\年度报告.docx".into()),
            reason: None,
        };
        let json = String::from_utf8(encode_json(&ok).unwrap()).unwrap();
        assert!(!json.contains("reason"));
        assert_eq!(decode_json::<FileResult>(json.as_bytes()).unwrap(), ok);

        let fail = FileResult {
            id: 7,
            ok: false,
            path: None,
            reason: Some("文件大小不匹配".into()),
        };
        let json = String::from_utf8(encode_json(&fail).unwrap()).unwrap();
        assert!(!json.contains("path"));
        assert_eq!(decode_json::<FileResult>(json.as_bytes()).unwrap(), fail);
    }

    #[test]
    fn 文件块负载编解码() {
        let payload = encode_file_chunk(0x0102_0304, b"hello");
        assert_eq!(payload.len(), FILE_CHUNK_HEADER_LEN + 5);
        assert_eq!(&payload[..4], &[1, 2, 3, 4]);
        assert_eq!(
            decode_file_chunk(&payload).unwrap(),
            (0x0102_0304, &b"hello"[..])
        );

        // 空数据块合法
        assert_eq!(decode_file_chunk(&[0, 0, 0, 9]).unwrap(), (9, &[][..]));

        // 头部不完整
        assert_eq!(decode_file_chunk(&[]), Err(ProtocolError::InvalidFileChunk));
        assert_eq!(
            decode_file_chunk(&[0, 0, 0]),
            Err(ProtocolError::InvalidFileChunk)
        );

        // 超过单块上限
        let big = encode_file_chunk(1, &vec![0u8; MAX_FILE_CHUNK_DATA + 1]);
        assert_eq!(
            decode_file_chunk(&big),
            Err(ProtocolError::InvalidFileChunk)
        );
        // 恰好等于上限可通过
        let max = encode_file_chunk(1, &vec![0u8; MAX_FILE_CHUNK_DATA]);
        assert_eq!(
            decode_file_chunk(&max).unwrap().1.len(),
            MAX_FILE_CHUNK_DATA
        );
    }

    #[test]
    fn 多显示器与图片负载编解码() {
        let info = DisplayInfo {
            index: 1,
            name: r"\\.\DISPLAY2".into(),
            width: 2560,
            height: 1440,
            origin_x: -1920,
            origin_y: 0,
            primary: false,
        };
        let msg = DisplayMsg::from_info(&info);
        assert_eq!(msg.to_info(), info);
        let back: DisplayMsg = decode_json(&encode_json(&msg).unwrap()).unwrap();
        assert_eq!(back, msg);
        let req = DisplayMsg::request(2);
        assert_eq!(req.width, 0);
        let back: DisplayMsg = decode_json(&encode_json(&req).unwrap()).unwrap();
        assert_eq!(back, req);
        let list = DisplayListMsg {
            displays: vec![info.clone()],
        };
        let back: DisplayListMsg = decode_json(&encode_json(&list).unwrap()).unwrap();
        assert_eq!(back, list);
        let empty: DisplayListMsg = decode_json(b"{}").unwrap();
        assert!(empty.displays.is_empty());

        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
        let payload = encode_image_payload(1920, 1080, &png);
        assert_eq!(&payload[..8], &[0, 0, 7, 0x80, 0, 0, 4, 0x38]);
        let data = decode_image_payload(&payload).unwrap();
        assert_eq!((data.width, data.height, data.png), (1920, 1080, &png[..]));
        let owned = data.to_owned_image();
        assert_eq!(owned.png, png);
        assert_eq!(
            decode_image_payload(&[]),
            Err(ProtocolError::InvalidImagePayload)
        );
        assert_eq!(
            decode_image_payload(&encode_image_payload(0, 0, &[])),
            Err(ProtocolError::InvalidImagePayload)
        );
        assert!(decode_image_payload(&encode_image_payload(0, 0, &[1, 2])).is_ok());
    }

    #[test]
    fn 双向文件与远端剪贴板消息_json_往返() {
        let cancel = FileCancel {
            id: 5,
            reason: "用户取消".into(),
        };
        assert_eq!(
            decode_json::<FileCancel>(&encode_json(&cancel).unwrap()).unwrap(),
            cancel
        );
        let legacy: FileCancel = decode_json(b"{\"id\":9}").unwrap();
        assert_eq!(legacy.id, 9);
        assert!(legacy.reason.is_empty());

        let remote = RemoteClipboardFiles {
            batch: 3,
            files: vec![
                RemoteFileEntry {
                    name: "a.txt".into(),
                    size: 10,
                    is_dir: false,
                },
                RemoteFileEntry {
                    name: "dir".into(),
                    size: 0,
                    is_dir: true,
                },
                RemoteFileEntry {
                    name: "dir/b.bin".into(),
                    size: 20,
                    is_dir: false,
                },
            ],
        };
        assert_eq!(
            decode_json::<RemoteClipboardFiles>(&encode_json(&remote).unwrap()).unwrap(),
            remote
        );
        let legacy: RemoteClipboardFiles = decode_json(br#"{"files":[]}"#).unwrap();
        assert_eq!(legacy.batch, 0);
        let legacy_entry: RemoteFileEntry = decode_json(br#"{"name":"a.txt","size":1}"#).unwrap();
        assert!(!legacy_entry.is_dir, "旧格式条目默认不是目录");

        let pull = FilePullRequest {
            id: 11,
            batch: 3,
            index: 1,
            path: None,
            offset: 512,
            to_clipboard: true,
        };
        assert_eq!(
            decode_json::<FilePullRequest>(&encode_json(&pull).unwrap()).unwrap(),
            pull
        );
        let by_path: FilePullRequest =
            decode_json(br#"{"id":2,"path":"C:/a.txt","offset":0}"#).unwrap();
        assert_eq!(by_path.path.as_deref(), Some("C:/a.txt"));
        assert_eq!(by_path.batch, 0);
        assert!(!by_path.to_clipboard);

        let start = DownloadStart {
            id: 11,
            ok: true,
            name: "dir/b.bin".into(),
            size: 2048,
            offset: 512,
            relative_path: "folder/dir/b.bin".into(),
            is_dir: false,
            reason: None,
        };
        let json = String::from_utf8(encode_json(&start).unwrap()).unwrap();
        assert!(!json.contains("reason"));
        assert!(json.contains("\"relative_path\":\"folder/dir/b.bin\""));
        assert_eq!(
            decode_json::<DownloadStart>(json.as_bytes()).unwrap(),
            start
        );
        let dir_start = DownloadStart {
            id: 12,
            ok: true,
            name: "empty".into(),
            size: 0,
            offset: 0,
            relative_path: "folder/empty".into(),
            is_dir: true,
            reason: None,
        };
        assert_eq!(
            decode_json::<DownloadStart>(&encode_json(&dir_start).unwrap()).unwrap(),
            dir_start
        );
        // 旧格式缺少相对路径与目录标记时按普通文件、无相对路径处理
        let legacy_start: DownloadStart =
            decode_json(br#"{"id":1,"ok":true,"name":"a.txt"}"#).unwrap();
        assert!(legacy_start.relative_path.is_empty());
        assert!(!legacy_start.is_dir);
        let failed = DownloadStart {
            id: 11,
            ok: false,
            name: String::new(),
            size: 0,
            offset: 0,
            relative_path: String::new(),
            is_dir: false,
            reason: Some("文件不存在".into()),
        };
        let failed_json = String::from_utf8(encode_json(&failed).unwrap()).unwrap();
        assert!(!failed_json.contains("relative_path"));
        assert_eq!(
            decode_json::<DownloadStart>(failed_json.as_bytes()).unwrap(),
            failed
        );
    }

    #[test]
    fn 合并显示器边界支持负坐标与并排布局() {
        let mk = |i, x, y, w, h| DisplayInfo {
            index: i,
            name: format!("D{i}"),
            width: w,
            height: h,
            origin_x: x,
            origin_y: y,
            primary: i == 1,
        };
        // 主屏在右、副屏在左上方：虚拟桌面左上角为负坐标
        let displays = vec![mk(0, -1920, -200, 1920, 1080), mk(1, 0, 0, 2560, 1440)];
        let merged = merged_display_info(&displays).unwrap();
        assert_eq!(merged.index, ALL_DISPLAYS_INDEX);
        assert_eq!(merged.name, "全部显示器");
        assert!(!merged.primary);
        assert_eq!(merged.origin_x, -1920);
        assert_eq!(merged.origin_y, -200);
        assert_eq!(merged.width, 4480);
        assert_eq!(merged.height, 1640);

        assert!(merged_display_info(&[]).is_none());
        assert!(merged_display_info(&[mk(0, 0, 0, 0, 10)]).is_none());
        // 单显示器也允许合并视图
        let single = merged_display_info(&[mk(0, 0, 0, 800, 600)]).unwrap();
        assert_eq!((single.width, single.height), (800, 600));
    }

    #[test]
    fn 富文本剪贴板报文往返并省略空字段() {
        let msg = ClipboardRichMsg {
            html: Some("<b>你好</b>".into()),
            rtf: Some(r"{\rtf1\ansi 你好}".into()),
            text: Some("你好".into()),
            svg: Some("<svg xmlns=\"http://www.w3.org/2000/svg\"/>".into()),
            excel_xml: Some("<?xml version=\"1.0\"?><Workbook/>".into()),
        };
        assert!(!msg.is_empty());
        let back: ClipboardRichMsg = decode_json(&encode_json(&msg).unwrap()).unwrap();
        assert_eq!(back, msg);
        // 仅 Excel XML 或仅 SVG 也算非空
        assert!(
            !ClipboardRichMsg {
                excel_xml: Some("<Workbook/>".into()),
                ..Default::default()
            }
            .is_empty()
        );
        assert!(
            !ClipboardRichMsg {
                svg: Some("<svg/>".into()),
                ..Default::default()
            }
            .is_empty()
        );

        let only_html = ClipboardRichMsg {
            html: Some("<i>x</i>".into()),
            ..Default::default()
        };
        let json = String::from_utf8(encode_json(&only_html).unwrap()).unwrap();
        assert!(!json.contains("rtf"));
        assert!(!json.contains("text"));
        assert!(!json.contains("svg"));
        assert!(!json.contains("excel_xml"));
        // 旧报文缺省字段解析为 None
        let legacy: ClipboardRichMsg = decode_json(br#"{"html":"<p>a</p>"}"#).unwrap();
        assert_eq!(legacy.html.as_deref(), Some("<p>a</p>"));
        assert!(legacy.rtf.is_none() && legacy.text.is_none());
        assert!(legacy.svg.is_none() && legacy.excel_xml.is_none());
        assert!(ClipboardRichMsg::default().is_empty());
        assert!(
            ClipboardRichMsg {
                html: Some(String::new()),
                ..Default::default()
            }
            .is_empty()
        );
    }

    #[test]
    fn 文件管理器请求响应报文往返() {
        let req = DirRequest::new(7, DirOp::List, r"C:\Users\Public");
        let json = String::from_utf8(encode_json(&req).unwrap()).unwrap();
        assert!(json.contains("\"list\""));
        assert_eq!(decode_json::<DirRequest>(json.as_bytes()).unwrap(), req);
        for (op, name) in [
            (DirOp::Home, "home"),
            (DirOp::CreateDir, "create_dir"),
            (DirOp::Delete, "delete"),
        ] {
            let r = DirRequest::new(1, op, "");
            let j = String::from_utf8(encode_json(&r).unwrap()).unwrap();
            assert!(j.contains(name), "{j}");
            assert_eq!(decode_json::<DirRequest>(j.as_bytes()).unwrap().op, op);
        }

        let resp = DirResponse {
            id: 7,
            ok: true,
            path: r"C:\Users\Public".into(),
            home: r"C:\Users\test".into(),
            parent: Some(r"C:\Users".into()),
            entries: vec![DirEntryInfo {
                name: "a.txt".into(),
                path: r"C:\Users\Public\a.txt".into(),
                is_dir: false,
                size: 12,
                modified_ms: 1700000000000,
                hidden: false,
            }],
            error: None,
        };
        let back: DirResponse = decode_json(&encode_json(&resp).unwrap()).unwrap();
        assert_eq!(back, resp);
        let err = DirResponse::failure(9, "没有权限");
        assert!(!err.ok);
        assert!(err.entries.is_empty());
        let json = String::from_utf8(encode_json(&err).unwrap()).unwrap();
        assert!(!json.contains("parent"));
        assert!(
            decode_json::<DirResponse>(json.as_bytes())
                .unwrap()
                .error
                .is_some()
        );
    }

    #[test]
    fn 聊天消息报文与文本校验() {
        let msg = ChatMsg {
            text: "你好，远端".into(),
        };
        let back: ChatMsg = decode_json(&encode_json(&msg).unwrap()).unwrap();
        assert_eq!(back, msg);
        assert_eq!(ChatMsg::sanitize("  hi  ").unwrap(), "hi");
        assert!(ChatMsg::sanitize("   ").is_err());
        assert!(ChatMsg::sanitize(&"字".repeat(ChatMsg::MAX_CHARS)).is_ok());
        assert!(ChatMsg::sanitize(&"字".repeat(ChatMsg::MAX_CHARS + 1)).is_err());
    }

    #[test]
    fn 系统动作报文与结果回传编解码() {
        assert_eq!(
            crate::frame::FrameKind::from_u8(32),
            Some(crate::frame::FrameKind::SystemAction)
        );
        let req = SystemActionMsg::request(SystemActionKind::Restart);
        let back: SystemActionMsg = decode_json(&encode_json(&req).unwrap()).unwrap();
        assert_eq!(back, req);
        let ok = SystemActionMsg::result(SystemActionKind::Lock, Ok(()));
        assert!(ok.ok && ok.error.is_none());
        let err = SystemActionMsg::result(SystemActionKind::CtrlAltDel, Err("需要后台服务".into()));
        let back: SystemActionMsg = decode_json(&encode_json(&err).unwrap()).unwrap();
        assert_eq!(back.error.as_deref(), Some("需要后台服务"));
        assert_eq!(SystemActionKind::CtrlAltDel.label(), "Ctrl+Alt+Del");
    }

    #[test]
    fn 端口转发报文与数据帧编解码() {
        let open = PortForwardOpen {
            id: 7,
            target: "127.0.0.1:3389".into(),
        };
        let back: PortForwardOpen = decode_json(&encode_json(&open).unwrap()).unwrap();
        assert_eq!(back, open);
        let result = PortForwardResult {
            id: 7,
            ok: false,
            error: Some("目标不可达".into()),
        };
        let back: PortForwardResult = decode_json(&encode_json(&result).unwrap()).unwrap();
        assert_eq!(back, result);
        let payload = encode_port_forward_data(7, b"hello");
        assert_eq!(&payload[..4], &[0, 0, 0, 7]);
        assert_eq!(decode_port_forward_data(&payload), Some((7, &b"hello"[..])));
        assert!(decode_port_forward_data(&[0, 1, 2]).is_none());
        let too_big = vec![0u8; 4 + MAX_PORT_FORWARD_CHUNK + 1];
        assert!(decode_port_forward_data(&too_big).is_none());
    }

    #[test]
    fn 音频格式与音频开关报文编解码() {
        for rate in SUPPORTED_AUDIO_SAMPLE_RATES {
            for channels in 1..=2 {
                let fmt = AudioFormatMsg {
                    sample_rate: rate,
                    channels,
                };
                assert!(fmt.is_supported());
                let back: AudioFormatMsg = decode_json(&encode_json(&fmt).unwrap()).unwrap();
                assert_eq!(back, fmt);
            }
        }
        assert!(
            !AudioFormatMsg {
                sample_rate: 44100,
                channels: 2
            }
            .is_supported()
        );
        assert!(
            !AudioFormatMsg {
                sample_rate: 48000,
                channels: 6
            }
            .is_supported()
        );
        for enabled in [true, false] {
            let msg = AudioControlMsg { enabled };
            let back: AudioControlMsg = decode_json(&encode_json(&msg).unwrap()).unwrap();
            assert_eq!(back, msg);
        }
        assert_eq!(PermissionKind::Audio.zh_name(), "远程音频");
        assert_eq!(PermissionKind::Recording.zh_name(), "会话录制");
        assert!(Permissions::all().recording);
        assert_eq!(Permissions::default(), Permissions::all());
    }

    #[test]
    fn 会话选项报文编解码且缺省字段保持未设置() {
        let msg = SessionOptionMsg {
            lock_after_session_end: Some(true),
        };
        let back: SessionOptionMsg = decode_json(&encode_json(&msg).unwrap()).unwrap();
        assert_eq!(back, msg);
        let empty = SessionOptionMsg::default();
        let back: SessionOptionMsg = decode_json(&encode_json(&empty).unwrap()).unwrap();
        assert_eq!(back, empty);
        // 旧端或只带部分字段时，未携带的选项解析为 None（保持原值）。
        let legacy: SessionOptionMsg = decode_json(b"{}").unwrap();
        assert_eq!(legacy.lock_after_session_end, None);
    }

    #[test]
    fn 语音通话请求与应答报文编解码() {
        let req = VoiceCallRequestMsg {
            is_connect: true,
            req_timestamp: 1_700_000_000_000,
        };
        let back: VoiceCallRequestMsg = decode_json(&encode_json(&req).unwrap()).unwrap();
        assert_eq!(back, req);
        let close = VoiceCallRequestMsg {
            is_connect: false,
            req_timestamp: 0,
        };
        assert_eq!(
            decode_json::<VoiceCallRequestMsg>(&encode_json(&close).unwrap()).unwrap(),
            close
        );
        let resp = VoiceCallResponseMsg {
            accepted: true,
            req_timestamp: req.req_timestamp,
            ack_timestamp: req.req_timestamp + 25,
        };
        let back: VoiceCallResponseMsg = decode_json(&encode_json(&resp).unwrap()).unwrap();
        assert_eq!(back, resp);
        // 缺省时间戳字段的旧/精简报文可兼容解析
        let legacy: VoiceCallRequestMsg = decode_json(br#"{"is_connect":true}"#).unwrap();
        assert_eq!(legacy.req_timestamp, 0);
    }

    #[test]
    fn 延迟探针报文编解码且缺省字段可兼容() {
        let msg = TestDelayMsg {
            time: 0,
            from_client: false,
            last_delay: 35,
            target_bitrate: 1200,
        };
        let back: TestDelayMsg = decode_json(&encode_json(&msg).unwrap()).unwrap();
        assert_eq!(back, msg);
        // 旧版或省略字段的探针按默认值解析，不因缺少可选字段失败。
        let legacy: TestDelayMsg = decode_json(br#"{"from_client":false}"#).unwrap();
        assert_eq!(legacy.last_delay, 0);
        assert_eq!(legacy.target_bitrate, 0);
    }
    #[test]
    fn 远端光标位置与形状报文编解码并校验合法性() {
        let pos = CursorPositionMsg {
            x: -120,
            y: 640,
            visible: true,
        };
        let back: CursorPositionMsg = decode_json(&encode_json(&pos).unwrap()).unwrap();
        assert_eq!(back, pos);
        // 缺省 visible 字段按可见处理
        let legacy: CursorPositionMsg = decode_json(br#"{"x":10,"y":20}"#).unwrap();
        assert!(legacy.visible);

        let shape = CursorDataMsg {
            id: 0x1234_5678_9abc_def0,
            width: 2,
            height: 2,
            hot_x: 1,
            hot_y: 0,
            rgba: vec![255; 16],
        };
        assert!(shape.is_valid());
        let back: CursorDataMsg = decode_json(&encode_json(&shape).unwrap()).unwrap();
        assert_eq!(back, shape);
        // 尺寸越界、热点越界与像素长度不匹配均被拒绝
        let mut bad = shape.clone();
        bad.width = 0;
        assert!(!bad.is_valid());
        let mut bad = shape.clone();
        bad.width = MAX_CURSOR_DIMENSION + 1;
        bad.rgba = vec![0; (bad.width as usize) * 4];
        assert!(!bad.is_valid());
        let mut bad = shape.clone();
        bad.hot_x = bad.width + 1;
        assert!(!bad.is_valid());
        let mut bad = shape;
        bad.rgba.pop();
        assert!(!bad.is_valid());

        assert_eq!(
            crate::FrameKind::from_u8(42),
            Some(crate::FrameKind::CursorPosition)
        );
        assert_eq!(
            crate::FrameKind::from_u8(43),
            Some(crate::FrameKind::CursorData)
        );
        assert_eq!(crate::FrameKind::CursorPosition.as_u8(), 42);
        assert_eq!(crate::FrameKind::CursorData.as_u8(), 43);
    }
}
