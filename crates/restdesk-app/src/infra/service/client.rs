//! 桌面端访问服务 worker 的本地 IPC 客户端。

use super::HOST_CONTROL_PIPE;
use super::ipc::{
    HostCommand, HostReply, HostSnapshot, PermissionIpc, read_json_msg, write_json_msg,
};
use super::win;
use restdesk_protocol::PermissionKind;

/// 服务模式桌面端客户端：每个命令一条短连接，避免跨界面线程共享连接状态。
#[derive(Debug, Clone)]
pub struct ServiceHostClient {
    pipe_name: String,
}

impl Default for ServiceHostClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ServiceHostClient {
    /// 使用默认控制管道名创建客户端。
    pub fn new() -> Self {
        Self {
            pipe_name: HOST_CONTROL_PIPE.to_string(),
        }
    }

    /// 发送一条命令并等待回复。
    pub fn request(&self, cmd: HostCommand) -> Result<HostReply, String> {
        let mut file = win::connect_pipe(&self.pipe_name)?;
        write_json_msg(&mut file, &cmd).map_err(|e| format!("发送控制命令失败: {e}"))?;
        read_json_msg(&mut file).map_err(|e| format!("读取控制回复失败: {e}"))
    }

    /// 拉取一次被控端状态快照。
    pub fn poll(&self) -> Result<HostSnapshot, String> {
        match self.request(HostCommand::Poll)? {
            HostReply::Snapshot { snapshot } => Ok(*snapshot),
            HostReply::Error { message } => Err(message),
            _ => Err("被控端返回了意外回复".to_string()),
        }
    }

    /// 轮换一次性密码。
    pub fn refresh_password(&self) -> Result<(), String> {
        self.request(HostCommand::RefreshPassword)?.into_result()
    }

    /// 暂停/恢复接受新连接。
    pub fn set_paused(&self, paused: bool) -> Result<(), String> {
        self.request(HostCommand::SetPaused { paused })?
            .into_result()
    }

    /// 响应连接审批请求，返回请求是否仍有效。
    pub fn respond_approval(&self, token: u64, accept: bool) -> Result<bool, String> {
        match self.request(HostCommand::RespondApproval { token, accept })? {
            HostReply::Bool { value } => Ok(value),
            HostReply::Error { message } => Err(message),
            _ => Err("被控端返回了意外回复".to_string()),
        }
    }

    /// 接听/拒绝主控端语音通话请求，返回请求是否仍有效。
    pub fn respond_voice_call(&self, accept: bool) -> Result<bool, String> {
        match self.request(HostCommand::RespondVoiceCall { accept })? {
            HostReply::Bool { value } => Ok(value),
            HostReply::Error { message } => Err(message),
            _ => Err("被控端返回了意外回复".to_string()),
        }
    }

    /// 实时切换当前会话的某项权限，返回当前是否有活动会话。
    pub fn set_active_permission(
        &self,
        kind: PermissionKind,
        enabled: bool,
    ) -> Result<bool, String> {
        let kind = match kind {
            PermissionKind::KeyboardMouse => PermissionIpc::KeyboardMouse,
            PermissionKind::Clipboard => PermissionIpc::Clipboard,
            PermissionKind::FileTransfer => PermissionIpc::FileTransfer,
            PermissionKind::PrivacyMode => PermissionIpc::PrivacyMode,
            PermissionKind::Audio => PermissionIpc::Audio,
            PermissionKind::Recording => PermissionIpc::Recording,
            PermissionKind::Camera => PermissionIpc::Camera,
            PermissionKind::Terminal => PermissionIpc::Terminal,
            PermissionKind::Tunnel => PermissionIpc::Tunnel,
            PermissionKind::BlockInput => PermissionIpc::BlockInput,
        };
        match self.request(HostCommand::SetActivePermission { kind, enabled })? {
            HostReply::Bool { value } => Ok(value),
            HostReply::Error { message } => Err(message),
            _ => Err("被控端返回了意外回复".to_string()),
        }
    }

    /// 向当前会话发送聊天消息。
    pub fn send_chat(&self, text: &str) -> Result<(), String> {
        self.request(HostCommand::SendChat {
            text: text.to_string(),
        })?
        .into_result()
    }

    /// 通知 worker 重新加载共享配置。
    pub fn reload_config(&self) -> Result<(), String> {
        self.request(HostCommand::ReloadConfig)?.into_result()
    }

    /// 向局域网发送一次发现查询，返回广播目标数。
    pub fn discover_refresh(&self) -> Result<usize, String> {
        match self.request(HostCommand::DiscoverRefresh)? {
            HostReply::Count { value } => Ok(value),
            HostReply::Error { message } => Err(message),
            _ => Err("被控端返回了意外回复".to_string()),
        }
    }

    /// 追加单播发现目标。
    pub fn discover_add_target(&self, addr: &str) -> Result<(), String> {
        self.request(HostCommand::DiscoverAddTarget {
            addr: addr.to_string(),
        })?
        .into_result()
    }

    /// 登记切换控制端期望（等待指定设备码携带一次性 UUID 回连）。
    pub fn register_switch_expect(&self, peer_device_id: &str, uuid: &str) -> Result<(), String> {
        self.request(HostCommand::RegisterSwitchExpect {
            peer_device_id: peer_device_id.to_string(),
            uuid: uuid.to_string(),
        })?
        .into_result()
    }

    /// 向当前切换回连会话发送切回控制端请求。
    pub fn send_switch_back(&self) -> Result<(), String> {
        self.request(HostCommand::SendSwitchBack)?.into_result()
    }
}
