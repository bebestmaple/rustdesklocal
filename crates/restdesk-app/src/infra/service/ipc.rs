//! 后台服务、会话 worker 与桌面端之间的本地 IPC 协议与命名管道读写。
//!
//! 所有消息统一采用 `u32 大端长度 + JSON` 帧格式；管道本身按字节流读写。
//! 该模块不含 Windows API 调用，便于在单元测试中直接验证协议编解码。

use std::io::{self, Read, Write};

use restdesk_protocol::{ApprovalMode, Permissions, TrustedClient, VerificationMethod};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// 单条本地 IPC 消息的最大字节数（防止异常长度导致内存耗尽）。
pub const MAX_IPC_MESSAGE_LEN: usize = 8 * 1024 * 1024;

/// 本地 IPC 帧错误。
#[derive(Debug)]
pub enum IpcError {
    Io(io::Error),
    MessageTooLarge(usize),
    Codec(String),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IPC IO 错误: {e}"),
            Self::MessageTooLarge(n) => write!(f, "IPC 消息过大: {n} 字节"),
            Self::Codec(e) => write!(f, "IPC 编解码失败: {e}"),
        }
    }
}

impl std::error::Error for IpcError {}

impl From<io::Error> for IpcError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// 写入一条长度前缀 JSON 消息。
pub fn write_json_msg<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), IpcError> {
    let bytes = serde_json::to_vec(msg).map_err(|e| IpcError::Codec(e.to_string()))?;
    if bytes.len() > MAX_IPC_MESSAGE_LEN {
        return Err(IpcError::MessageTooLarge(bytes.len()));
    }
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// 读取一条长度前缀 JSON 消息。
pub fn read_json_msg<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<T, IpcError> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IPC_MESSAGE_LEN {
        return Err(IpcError::MessageTooLarge(len));
    }
    let mut bytes = vec![0u8; len];
    reader.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(|e| IpcError::Codec(e.to_string()))
}

// ============================== 会话 worker <-> 服务 ==============================

/// worker 启动后向服务登记的握手消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerHello {
    /// 服务拉起 worker 时通过命令行传入的一次性随机令牌
    pub token: String,
}

/// 服务发给 worker 的控制消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ServiceToWorker {
    /// 握手结果
    HelloAck { ok: bool, error: Option<String> },
    /// 立即停止并退出（会话切换/服务停止）
    Stop,
}

/// worker 请求服务代为执行需要 LocalSystem 权限的操作。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ServiceWorkerRequest {
    /// 请求发送 Ctrl+Alt+Del（SendSAS）
    SendSas { token: String },
    /// 请求服务把被控端 worker 切换到指定 Windows 登录会话
    /// （参照 RustDesk `ipc::connect_to_user_session` 的 `Data::UserSid`）
    SwitchSession { token: String, sid: u32 },
}

/// 服务对 [`ServiceWorkerRequest`] 的回复。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceWorkerReply {
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

// ============================== 桌面端 <-> 会话 worker ==============================

/// 会话权限细项（IPC 序列化版本）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionIpc {
    KeyboardMouse,
    Clipboard,
    FileTransfer,
    PrivacyMode,
    Audio,
    Recording,
    Camera,
    Terminal,
    Tunnel,
    BlockInput,
}

impl PermissionIpc {
    /// 转为协议层权限标识。
    pub fn to_permission(self) -> restdesk_protocol::PermissionKind {
        match self {
            Self::KeyboardMouse => restdesk_protocol::PermissionKind::KeyboardMouse,
            Self::Clipboard => restdesk_protocol::PermissionKind::Clipboard,
            Self::FileTransfer => restdesk_protocol::PermissionKind::FileTransfer,
            Self::PrivacyMode => restdesk_protocol::PermissionKind::PrivacyMode,
            Self::Audio => restdesk_protocol::PermissionKind::Audio,
            Self::Recording => restdesk_protocol::PermissionKind::Recording,
            Self::Camera => restdesk_protocol::PermissionKind::Camera,
            Self::Terminal => restdesk_protocol::PermissionKind::Terminal,
            Self::Tunnel => restdesk_protocol::PermissionKind::Tunnel,
            Self::BlockInput => restdesk_protocol::PermissionKind::BlockInput,
        }
    }
}

/// 桌面端发给服务 worker 的控制命令。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum HostCommand {
    /// 拉取状态快照（同时取出聊天记录与待保存的受信任设备事件）
    Poll,
    /// 轮换一次性密码
    RefreshPassword,
    /// 暂停/恢复接受新连接
    SetPaused { paused: bool },
    /// 响应连接审批请求
    RespondApproval { token: u64, accept: bool },
    /// 接听/拒绝主控端发起的语音通话请求
    RespondVoiceCall { accept: bool },
    /// 实时切换当前会话权限
    SetActivePermission { kind: PermissionIpc, enabled: bool },
    /// 向当前会话发送文字聊天
    SendChat { text: String },
    /// 桌面端已保存共享配置，worker 重新加载应用
    ReloadConfig,
    /// 向局域网发送一次发现查询
    DiscoverRefresh,
    /// 追加一个发现目标地址（`IP:端口`）
    DiscoverAddTarget { addr: String },
    /// 登记切换控制端期望（等待指定设备码携带一次性 UUID 回连）
    RegisterSwitchExpect {
        peer_device_id: String,
        uuid: String,
    },
    /// 向当前切换回连会话发送切回控制端请求
    SendSwitchBack,
}

/// worker 对桌面端命令的回复。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostReply {
    /// 状态快照
    Snapshot { snapshot: Box<HostSnapshot> },
    /// 操作成功
    Ok,
    /// 返回布尔结果
    Bool { value: bool },
    /// 返回计数结果（刷新查询发送目标数等）
    Count { value: usize },
    /// 操作失败
    Error { message: String },
}

impl HostReply {
    /// 将回复按成功/失败拆分，成功时忽略附带数据。
    pub fn into_result(self) -> Result<(), String> {
        match self {
            Self::Ok => Ok(()),
            Self::Error { message } => Err(message),
            Self::Bool { .. } | Self::Count { .. } | Self::Snapshot { .. } => Ok(()),
        }
    }
}

/// 当前远程会话快照（不含 `Instant` 等不可序列化字段）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveClientView {
    pub name: String,
    pub addr: String,
    pub elapsed_secs: u64,
    pub frames: u64,
    pub bytes: u64,
    pub fps: f32,
    pub privacy_on: bool,
    pub privacy_locked: bool,
    pub encrypted: bool,
    pub permissions: Permissions,
    /// 本次会话是否通过切换控制端回连建立
    pub from_switch: bool,
    /// 是否为查看摄像头会话（参照 RustDesk View Camera）
    #[serde(default)]
    pub view_camera: bool,
    /// 是否为独立文件传输会话（参照 RustDesk File Transfer）
    #[serde(default)]
    pub file_transfer: bool,
    /// 是否为远程终端会话（参照 RustDesk Terminal）
    #[serde(default)]
    pub terminal: bool,
    /// 是否为独立端口转发会话（参照 RustDesk Port Forward）
    #[serde(default)]
    pub port_forward: bool,
}

/// 被控端收到切换控制端请求后，待桌面端取出并发起反向连接的任务。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSwitchView {
    pub uuid: String,
    /// 回连目标地址（`IP:端口`）
    pub target_addr: String,
    pub peer_device_id: String,
    pub peer_name: String,
}

/// 待本机确认的连接请求快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalView {
    pub token: u64,
    pub client_name: String,
    pub addr: String,
    pub waited_secs: u64,
}

/// 待本机确认的语音通话请求快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceCallView {
    pub req_timestamp: i64,
    pub waited_secs: u64,
}

/// 会话聊天记录条目快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatEntryView {
    pub from_controller: bool,
    pub text: String,
    pub time_ms: u64,
}

/// 局域网发现到的设备快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceView {
    pub device_id: String,
    pub hostname: String,
    pub ip: [u8; 4],
    pub port: u16,
    pub version: String,
    pub busy: bool,
    pub paused: bool,
}

impl DeviceView {
    /// 展示与连接使用的 `IP:端口`。
    pub fn socket_addr(&self) -> std::net::SocketAddr {
        std::net::SocketAddr::from((self.ip, self.port))
    }
}

/// 被控端完整状态快照：本地模式由内存状态构建，服务模式通过 IPC 从 worker 拉取。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostSnapshot {
    pub running: bool,
    /// 是否由 Windows 后台服务托管
    pub service_mode: bool,
    pub error: Option<String>,
    pub device_id: String,
    pub hostname: String,
    pub control_port: u16,
    pub one_time_password: String,
    pub permanent_password: String,
    pub verification_method: VerificationMethod,
    pub approval_mode: ApprovalMode,
    pub paused: bool,
    pub busy: bool,
    pub sessions_total: u64,
    pub active: Option<ActiveClientView>,
    pub pending_approval: Option<ApprovalView>,
    /// 待本机接听/拒绝的主控端语音通话请求
    #[serde(default)]
    pub pending_voice_call: Option<VoiceCallView>,
    /// 当前会话是否处于语音通话中
    #[serde(default)]
    pub voice_call_active: bool,
    pub receive_dir: String,
    pub last_received_file: Option<String>,
    pub chat_entries: Vec<ChatEntryView>,
    pub pending_trusted_clients: Vec<TrustedClient>,
    /// 待桌面端发起的切换控制端反向回连任务（一次性）
    #[serde(default)]
    pub pending_switch: Option<PendingSwitchView>,
    pub discovery_enabled: bool,
    pub discovery_running: bool,
    pub discovery_udp_port: u16,
    pub devices: Vec<DeviceView>,
}

impl Default for HostSnapshot {
    fn default() -> Self {
        Self {
            running: false,
            service_mode: false,
            error: None,
            device_id: String::new(),
            hostname: String::new(),
            control_port: restdesk_protocol::DEFAULT_CONTROL_PORT,
            one_time_password: String::new(),
            permanent_password: String::new(),
            verification_method: VerificationMethod::Both,
            approval_mode: ApprovalMode::Password,
            paused: false,
            busy: false,
            sessions_total: 0,
            active: None,
            pending_approval: None,
            pending_voice_call: None,
            voice_call_active: false,
            receive_dir: String::new(),
            last_received_file: None,
            chat_entries: Vec::new(),
            pending_trusted_clients: Vec::new(),
            pending_switch: None,
            discovery_enabled: true,
            discovery_running: false,
            discovery_udp_port: restdesk_protocol::DEFAULT_DISCOVERY_PORT,
            devices: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn 长度前缀消息可往返且拒绝超长帧() {
        let mut buf = Vec::new();
        let cmd = HostCommand::RegisterSwitchExpect {
            peer_device_id: "peer-1".into(),
            uuid: "0123456789abcdef0123456789abcdef".into(),
        };
        write_json_msg(&mut buf, &cmd).unwrap();
        assert_eq!(&buf[..4], &(buf.len() as u32 - 4).to_be_bytes());
        let mut cur = Cursor::new(buf.as_slice());
        let back: HostCommand = read_json_msg(&mut cur).unwrap();
        assert_eq!(back, cmd);

        // 超长长度前缀在分配内存前被拒绝
        let mut bad = Cursor::new(((MAX_IPC_MESSAGE_LEN + 1) as u32).to_be_bytes().to_vec());
        assert!(matches!(
            read_json_msg::<_, HostCommand>(&mut bad),
            Err(IpcError::MessageTooLarge(_))
        ));
    }

    #[test]
    fn 快照与回复信封可往返() {
        let snapshot = HostSnapshot {
            running: true,
            service_mode: true,
            device_id: "123456789".into(),
            hostname: "TEST".into(),
            control_port: 21118,
            one_time_password: "123456".into(),
            permanent_password: "abcdef".into(),
            devices: vec![DeviceView {
                device_id: "987654321".into(),
                hostname: "PEER".into(),
                ip: [192, 168, 1, 20],
                port: 21118,
                version: "0.1.0".into(),
                busy: false,
                paused: false,
            }],
            ..HostSnapshot::default()
        };
        let reply = HostReply::Snapshot {
            snapshot: Box::new(snapshot),
        };
        let mut buf = Vec::new();
        write_json_msg(&mut buf, &reply).unwrap();
        let back: HostReply = read_json_msg(&mut Cursor::new(buf.as_slice())).unwrap();
        match back {
            HostReply::Snapshot { snapshot } => {
                assert!(snapshot.service_mode);
                assert_eq!(
                    snapshot.devices[0].socket_addr().to_string(),
                    "192.168.1.20:21118"
                );
            }
            _ => panic!("应返回快照"),
        }
    }

    #[test]
    fn 权限转换与错误回复() {
        assert_eq!(
            PermissionIpc::FileTransfer.to_permission(),
            restdesk_protocol::PermissionKind::FileTransfer
        );
        let err = HostReply::Error {
            message: "失败".into(),
        };
        assert_eq!(err.into_result().unwrap_err(), "失败");
        assert!(HostReply::Ok.into_result().is_ok());
    }
}
