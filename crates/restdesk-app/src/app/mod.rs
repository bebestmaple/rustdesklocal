//! 主应用：本机被控页、局域网设备页、设置页、连接对话框与远程会话切换。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Frame, Id, Margin, RichText, Stroke};
use restdesk_client::{ClientSession, ConnectError, ConnectOptions, MultiClipboardsContent};
use restdesk_host::{HostService, SystemBackend};
use restdesk_protocol::{
    ApprovalMode, AuthFail, DEFAULT_CONTROL_PORT, EncryptionMode, KeyboardMode, PermissionKind,
    Permissions, VerificationMethod, VideoCodecPreference,
};
use restdesk_transport::discovery::{
    self, DeviceBook, DiscoveryConfig, DiscoveryHandle, start_discovery,
};

use crate::config::{AppConfig, PeerToolbarState, TerminalClipboardWritePermission, ToolbarEdge};
use crate::hard_config::ConnectionMode;
use crate::infra::secret::SecretScope;
use crate::infra::service::{self, ChatEntryView, HostSnapshot, ServiceHostClient, ServiceState};
use crate::infra::system_integration::{self, Tray, TrayCommand};
use crate::infra::updater::{self, UpdateInfo};
use crate::ui::session_view::{SessionAction, SessionView};
use crate::ui::theme::{self, colors};

mod connect;
mod host_link;
mod lifecycle;
mod pages_local;
mod pages_settings;
mod pages_shortcuts;
mod tabs;
mod util;
mod windows;

use tabs::SessionTab;
use util::error_banner;
pub use util::{
    firewall_commands, format_ago, normalize_unlock_pin, parse_id_whitelist_text, parse_rule_text,
    parse_target, validate_target_not_self,
};

/// 自动更新后台线程发回的结果。
enum UpdateMessage {
    /// 检查更新结果：Some 表示有新版本
    Checked(Result<Option<UpdateInfo>, String>),
    /// 下载并校验结果：成功时为新版可执行文件路径
    Downloaded(Result<PathBuf, String>),
}

/// 侧边栏导航项（仿 RustDesk 布局）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    /// 本机：设备码、访问密码、被控开关、连接地址
    Local,
    /// 局域网设备：自动发现的设备列表
    Devices,
    /// 收藏的设备
    Favorites,
    /// 最近连接
    Recent,
    /// 设置：端口、帧率、质量、固定密码、加密、系统集成
    Settings,
}

/// 连接对话框状态。
struct ConnectDialog {
    /// 对话框副标题（目标设备名称或“手动输入”）
    title: String,
    /// 目标地址文本（`IP` 或 `IP:端口`）
    addr: String,
    /// 访问密码
    password: String,
    /// 双重认证（2FA）动态验证码
    totp_code: String,
    /// 被控端是否提示需要双重认证
    totp_required: bool,
    /// 通过双重认证后是否让被控端记住本机（30 天免验证码）
    remember_device: bool,
    /// 本次连接的加密要求
    encryption: EncryptionMode,
    /// 是否仅查看被控端摄像头（参照 RustDesk View Camera）
    view_camera: bool,
    /// 是否仅传输文件（参照 RustDesk File Transfer 独立连接）
    file_transfer: bool,
    /// 是否仅打开远程终端（参照 RustDesk Terminal 独立连接）
    terminal: bool,
    /// 远程终端断线后是否保留会话、重连时恢复 shell（对应 RustDesk terminal-persistent）
    terminal_persistent: bool,
    /// 是否仅端口转发（参照 RustDesk Port Forward 独立连接）
    port_forward: bool,
    /// 端口转发登录绑定的远端目标主机
    port_forward_host: String,
    /// 端口转发登录绑定的远端目标端口文本
    port_forward_port: String,
    /// 是否通过被控端转发并用本机 mstsc 打开 RDP（参照 RustDesk RDP 连接）
    rdp: bool,
    /// 被控端 RDP 端口文本（默认 3389）
    rdp_port: String,
    /// RDP 登录用户名（可选，写入本机 localhost 凭据）
    rdp_username: String,
    /// RDP 登录密码（可选，写入本机 localhost 凭据）
    rdp_password: String,
    /// 上次连接失败的原因
    error: Option<String>,
    /// 是否正在后台连接中
    busy: bool,
}

/// 独立的 RDP 设置对话框状态（参照 RustDesk peer 卡片右键菜单的「RDP Settings」）。
struct RdpSettingsDialog {
    /// 目标设备展示名称
    title: String,
    /// 目标设备地址（配置保存键）
    addr: String,
    /// 被控端 RDP 端口文本
    port: String,
    /// RDP 用户名
    username: String,
    /// RDP 密码
    password: String,
    /// 是否明文显示密码
    password_visible: bool,
    /// 校验错误
    error: Option<String>,
}

/// 一次 RDP 连接所需的本机启动参数（连接成功后用于转发与启动 mstsc）。
#[derive(Debug, Clone)]
struct RdpConnectInfo {
    /// 被控端 RDP 端口
    port: u16,
    /// RDP 用户名
    username: String,
    /// RDP 密码
    password: String,
}

/// 后台连接线程的接收端。
struct PendingConnect {
    rx: Receiver<Result<ClientSession, ConnectError>>,
    /// 本次连接的目标地址（成功后写入最近连接）
    addr: String,
    /// 本次是 RDP 连接时的启动信息；非 RDP 为 None
    rdp: Option<RdpConnectInfo>,
    /// 端口转发会话用于创建跨目标映射独立登录的参数模板
    port_forward_auth: Option<crate::session::port_forward::PortForwardAuthTemplate>,
    /// 本次连接的完整参数副本（成功后挂在会话标签上用于 Windows 会话切换自动重连）
    reconnect_options: ConnectOptions,
}

/// 切换控制端后反向回连的后台线程接收端。
struct PendingSwitchConnect {
    rx: Receiver<Result<ClientSession, ConnectError>>,
    /// 发起切换的一方名称（提示用）
    peer_name: String,
}

/// 安装/卸载后台服务完成后需要切换的运行模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceOutcome {
    /// 已安装并启动后台服务：切换到服务模式
    Installed,
    /// 已卸载后台服务：切回本地模式
    Uninstalled,
}

/// 多 Windows 登录会话选择对话框状态。
struct WindowsSessionDialog {
    /// 目标会话标签页 ID
    tab_id: u64,
    /// 可共享的会话列表
    sessions: Vec<restdesk_protocol::WindowsSession>,
    /// 被控端当前进程所在会话
    current_sid: u32,
}

/// 选择非当前 Windows 会话后的自动重连阶段（参照 RustDesk 重连时沿用同一会话
/// `selected_windows_session_id`，切换完成后自动回到所选会话，无需用户手动再连）。
enum WindowsReconnectState {
    /// 等待原会话因服务切换 worker 而断开
    WaitingDisconnect {
        tab_id: u64,
        disconnected_at: Option<Instant>,
        deadline: Instant,
    },
    /// 断开后等待服务切换完成再发起重连
    WaitingDelay { ready_at: Instant },
    /// 后台重连线程进行中
    Connecting {
        rx: Receiver<Result<ClientSession, ConnectError>>,
    },
}

/// 自动重连上下文：保留首次连接参数与目标会话编号（仅内存保存，关闭会话即释放）。
struct WindowsSessionReconnect {
    options: ConnectOptions,
    target_sid: u32,
    attempts: u8,
    /// 原会话是否位于独立窗口（重连后保持同样的窗口位置）
    detached_window: bool,
    state: WindowsReconnectState,
}

/// 底部短暂提示。
struct Toast {
    text: String,
    is_error: bool,
    until: Instant,
}

/// RustDeskLocal 主应用。
pub struct RustDeskLocalApp {
    cfg: AppConfig,
    /// 定制版本连接方向限制（来自可执行文件同目录的 hard_config.toml）
    conn_mode: ConnectionMode,
    cfg_path: PathBuf,
    /// 当前配置文件的加密作用域（本地模式为用户作用域，服务模式为本机作用域）
    cfg_scope: SecretScope,
    hostname: String,
    /// 本地模式下的本机被控端服务（服务模式下为 None）
    host: Option<HostService>,
    /// 本地模式下被控端启动失败原因
    host_error: Option<String>,
    /// 服务模式下的 worker 控制客户端
    service_client: Option<ServiceHostClient>,
    /// 后台服务是否已安装
    service_installed: bool,
    /// 最近一次查询到的后台服务状态
    service_state: ServiceState,
    /// 后台服务安装/卸载（UAC 提权）进行中
    service_busy: bool,
    /// 后台服务安装/卸载结果通道
    service_action_rx: Option<Receiver<Result<ServiceOutcome, String>>>,
    /// 最近一次查询服务状态的时间
    service_state_checked_at: Instant,
    /// 统一的被控端状态快照（本地模式由内存构建，服务模式由 IPC 拉取）
    host_snapshot: HostSnapshot,
    /// 最近一次拉取快照的时间
    last_host_poll: Instant,
    /// 局域网发现服务（仅本地模式）
    discovery: Option<DiscoveryHandle>,
    /// 发现到的设备簿（仅本地模式，与发现服务共享）
    book: Arc<DeviceBook>,
    tab: Tab,
    /// 已打开的远程会话标签页（参照 RustDesk 多会话标签页）
    sessions: Vec<SessionTab>,
    /// 当前选中的远程会话 id；`None` 表示显示主页（独立窗口会话不会成为活动标签）
    active_session: Option<u64>,
    /// 最近获得焦点的独立会话窗口（用于多窗口时决定哪个会话同步本机剪贴板）
    focused_detached_session: Option<u64>,
    /// 已隐藏、可被新独立会话窗口复用的窗口槽位（参照 RustDesk `_inactiveWindows`）
    inactive_detached_windows: Vec<u64>,
    /// 下一个远程会话标签 id
    next_session_id: u64,
    connect_dialog: Option<ConnectDialog>,
    /// 多 Windows 登录会话选择对话框（参照 RustDesk “Multiple Windows sessions found”）
    windows_session_dialog: Option<WindowsSessionDialog>,
    /// 选择非当前 Windows 会话后的自动重连状态
    windows_reconnect: Option<WindowsSessionReconnect>,
    /// 独立的 RDP 设置对话框（设备卡片右键菜单打开）
    rdp_settings_dialog: Option<RdpSettingsDialog>,
    connecting: Option<PendingConnect>,
    /// 切换控制端反向回连中的后台连接
    switch_connecting: Option<PendingSwitchConnect>,
    /// “添加发现目标”输入框
    manual_addr: String,
    /// 本机密码是否明文显示
    password_visible: bool,
    /// 用于复制文本到系统剪贴板
    clipboard: Box<dyn restdesk_platform::ClipboardAccess>,
    toast: Option<Toast>,
    // ---- 设置页编辑副本 ----
    settings_port: String,
    settings_fps: u8,
    settings_quality: u8,
    /// 设置页：优先使用 DirectX（DXGI）捕获屏幕
    settings_dxgi_capture: bool,
    /// 设置页：启用自适应码率（视频 QoS）
    settings_adaptive_bitrate: bool,
    /// 设置页：主控端视频编解码器偏好（参照 RustDesk 的 `codec-preference`）
    settings_video_codec_preference: VideoCodecPreference,
    /// 设置页：启用硬件 H.264/H.265 编解码（关闭后使用软件 AV1/VP9/VP8）
    settings_hardware_codec: bool,
    /// 设置页：被控端音频输入设备（空字符串表示系统声音环回）
    settings_audio_input: String,
    /// 设置页：可选音频输入设备列表（进入设置页时刷新）
    audio_input_devices: Vec<String>,
    /// 设置页：传入会话（本机被控）自动录制到被控端本机录像目录
    settings_auto_record_incoming: bool,
    /// 设置页：传入会话期间移除桌面壁纸（对应 RustDesk `allow-remove-wallpaper`）
    settings_remove_wallpaper_incoming: bool,
    /// 设置页：自动关闭不活跃的会话（对应 RustDesk `allow-auto-disconnect`）
    settings_auto_disconnect: bool,
    /// 设置页：自动断开不活跃会话的超时分钟数（对应 RustDesk `auto-disconnect-timeout`）
    settings_auto_disconnect_timeout: u64,
    /// 设置页：仅当主窗口打开时允许连接（对应 RustDesk `allow-only-conn-window-open`）
    settings_only_allow_conn_window_open: bool,
    /// 设置页：关闭多个远程标签前确认（对应 RustDesk `enable-confirm-closing-tabs`）
    settings_confirm_closing_tabs: bool,
    /// 设置页：在新标签页中打开新连接（关闭后桌面连接使用独立窗口）
    settings_enable_open_new_connections_in_tabs: bool,
    /// 设置页：会话间同步剪贴板（对应 RustDesk `allow-sync-clipboard-between-sessions`）
    settings_sync_clipboard_between_sessions: bool,
    /// 设置页：允许终端应用通过 OSC 52 复制到剪贴板（对应 RustDesk `allow-terminal-clipboard-write`）
    settings_terminal_clipboard_write: bool,
    /// 设置页：主工具栏显示显示器切换按钮（对应 RustDesk `allow-monitor-switch-main-toolbar`）
    settings_allow_monitor_switch_main_toolbar: bool,
    /// 设置页：允许工具栏停靠任意边缘（对应 RustDesk `allow-multi-edge-toolbar-dock`）
    settings_allow_multi_edge_toolbar_dock: bool,
    /// 设置页：折叠后的最小化工具栏显示显示器切换按钮（对应 RustDesk `allow-monitor-switch-min-toolbar`）
    settings_allow_monitor_switch_min_toolbar: bool,
    /// 设置页：默认折叠工具栏（对应 RustDesk `collapse_toolbar`）
    settings_collapse_toolbar: bool,
    /// 设置页：新远程会话默认显示样式（对应 RustDesk `view_style`）
    settings_view_style: crate::config::RemoteViewStyle,
    /// 设置页：新远程会话默认滚动方式（对应 RustDesk `scroll_style`）
    settings_scroll_style: crate::config::RemoteScrollStyle,
    /// 设置页：新远程会话默认边缘滚动触发厚度（像素）
    settings_edge_scroll_edge_thickness: u16,
    /// 设置页“启用 RDP 会话共享”开关
    settings_share_rdp: bool,
    /// 设置页：传出会话连接成功后自动录制
    settings_auto_record_outgoing: bool,
    /// 设置页：录像保存目录（空串表示使用默认 `Videos\RustDeskLocal`）
    settings_recording_dir: String,
    /// 设置页：后台服务模式传入录像保存目录（空串表示使用默认 ProgramData 目录）
    settings_service_recording_dir: String,
    settings_fixed_pwd: String,
    /// 设置页：是否启用双重认证（2FA）
    settings_totp_enabled: bool,
    /// 设置页：是否启用受信任设备（对应 RustDesk `enable-trusted-devices`）
    settings_enable_trusted_devices: bool,
    /// 设置页：双重认证 Base32 密钥
    settings_totp_secret: String,
    /// 设置页：一次性密码长度（6/8/10）
    settings_one_time_len: u8,
    /// 设置页：一次性密码是否仅使用数字（对应 RustDesk `allow-numeric-one-time-password`）
    settings_allow_numeric_otp: bool,
    /// 设置页：密码验证方式
    settings_verification: VerificationMethod,
    /// 设置页：连接审批方式
    settings_approval: ApprovalMode,
    /// 设置页：新会话默认权限
    settings_permissions: Permissions,
    /// 设置页：IP 白名单/黑名单文本（每行一条）
    settings_ip_whitelist: String,
    settings_ip_blacklist: String,
    /// 设置页：ID 白名单文本（每行一条，支持通配符）
    settings_id_whitelist: String,
    settings_encryption: EncryptionMode,
    settings_privacy_lock: bool,
    settings_keyboard_mode: KeyboardMode,
    /// 设置页：传出会话期间保持屏幕常亮
    settings_keep_awake_outgoing: bool,
    /// 设置页：传入会话期间保持屏幕常亮
    settings_keep_awake_incoming: bool,
    settings_minimize_tray: bool,
    settings_start_minimized: bool,
    settings_autostart: bool,
    /// 当前系统里实际生效的开机自启状态
    autostart_current: bool,
    /// 设置页：是否已通过 PIN 码解锁（仅本次运行有效）
    settings_unlocked: bool,
    /// 设置页锁定状态：PIN 码输入与错误
    settings_unlock_pin_input: String,
    settings_unlock_pin_error: Option<String>,
    /// 设置/清除解锁 PIN 的对话框
    pin_dialog_open: bool,
    pin_dialog_input: String,
    pin_dialog_confirm: String,
    pin_dialog_error: Option<String>,
    settings_message: Option<(String, bool)>,
    /// 设置页：诊断包导出结果（文案，是否失败）
    diagnostics_message: Option<(String, bool)>,
    /// 系统托盘图标（创建失败时为 None，关闭窗口即退出）
    tray: Option<Tray>,
    /// 是否已由用户选择“退出 RustDeskLocal”（区分关闭到托盘）
    quitting: bool,
    /// 自动更新重启、提权重启等程序发起的退出无需“关闭多个标签确认”
    skip_close_confirm: bool,
    /// 关闭窗口确认断开多个远程标签的对话框
    close_tabs_confirm_open: bool,
    /// 对话框中“关闭多个标签前确认”复选框值
    close_tabs_confirm_keep: bool,
    /// 启动隐藏到托盘是否已执行
    startup_hidden: bool,
    /// 当前是否已向系统申请会话期间保持常亮
    keep_awake_active: bool,
    /// 设置页：启动时自动检查更新
    settings_auto_update: bool,
    /// 已发现的新版本
    available_update: Option<UpdateInfo>,
    /// 是否正在检查或下载更新
    update_busy: bool,
    /// 更新状态栏（文案，是否成功）
    update_status: Option<(String, bool)>,
    /// 更新后台线程结果通道
    update_rx: Option<Receiver<UpdateMessage>>,
    /// 本次启动是否已执行过自动检查更新
    startup_update_checked: bool,
    /// 被控端文字聊天窗口是否打开（参照 RustDesk 文字聊天）
    host_chat_open: bool,
    /// 被控端聊天输入框
    host_chat_input: String,
    /// 被控端聊天记录
    host_chat_log: Vec<ChatEntryView>,
    /// 设置页是否正在显示“键盘快捷键”子页
    shortcuts_page: bool,
    /// 快捷键录制对话框状态
    shortcut_dialog: Option<pages_shortcuts::ShortcutDialogState>,
    /// 恢复默认快捷键确认框
    shortcut_reset_confirm: bool,
}

impl RustDeskLocalApp {
    /// 创建主应用：加载主题、按配置启动本地被控端或接入后台服务、系统托盘。
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        cfg: AppConfig,
        cfg_path: PathBuf,
        cfg_scope: SecretScope,
        service_installed: bool,
    ) -> Self {
        theme::apply(&cc.egui_ctx);
        let hostname = restdesk_platform::system::hostname();
        let autostart_current = system_integration::autostart_enabled();
        let tray = match Tray::new(cc.egui_ctx.clone()) {
            Ok(t) => Some(t),
            Err(e) => {
                log::warn!("系统托盘不可用: {e}");
                None
            }
        };
        let service_state = service::query_state();
        let conn_mode = crate::hard_config::connection_mode();
        let service_mode = cfg_scope == SecretScope::Machine && !conn_mode.is_outgoing_only();
        let initial_tab = if conn_mode.is_outgoing_only() {
            Tab::Devices
        } else {
            Tab::Local
        };
        let mut app = Self {
            conn_mode,
            settings_port: cfg.control_port.to_string(),
            settings_fps: cfg.fps,
            settings_quality: cfg.quality,
            settings_fixed_pwd: cfg.fixed_password.clone(),
            settings_totp_enabled: !cfg.totp_secret.is_empty(),
            settings_enable_trusted_devices: cfg.enable_trusted_devices,
            settings_totp_secret: cfg.totp_secret.clone(),
            settings_one_time_len: cfg.one_time_password_len,
            settings_allow_numeric_otp: cfg.allow_numeric_one_time_password,
            settings_verification: cfg.verification_method,
            settings_approval: cfg.approval_mode,
            settings_permissions: cfg.host_permissions,
            settings_ip_whitelist: cfg.ip_whitelist.join("\n"),
            settings_ip_blacklist: cfg.ip_blacklist.join("\n"),
            settings_id_whitelist: cfg.id_whitelist.join("\n"),
            settings_encryption: cfg.encryption_mode,
            settings_privacy_lock: cfg.privacy_lock_input,
            settings_keyboard_mode: cfg.keyboard_mode,
            settings_dxgi_capture: cfg.dxgi_capture,
            settings_adaptive_bitrate: cfg.adaptive_bitrate,
            settings_video_codec_preference: cfg.video_codec_preference,
            settings_hardware_codec: cfg.hardware_codec,
            settings_audio_input: cfg.audio_input.clone(),
            audio_input_devices: restdesk_platform::list_audio_input_devices(),
            settings_auto_record_outgoing: cfg.auto_record_outgoing,
            settings_auto_record_incoming: cfg.auto_record_incoming,
            settings_remove_wallpaper_incoming: cfg.remove_wallpaper_incoming,
            settings_auto_disconnect: cfg.auto_disconnect,
            settings_auto_disconnect_timeout: if cfg.auto_disconnect_timeout_minutes == 0 {
                10
            } else {
                cfg.auto_disconnect_timeout_minutes
            },
            settings_only_allow_conn_window_open: cfg.only_allow_conn_window_open,
            settings_confirm_closing_tabs: cfg.confirm_closing_tabs,
            settings_enable_open_new_connections_in_tabs: cfg.enable_open_new_connections_in_tabs,
            settings_sync_clipboard_between_sessions: cfg.sync_clipboard_between_sessions,
            settings_terminal_clipboard_write: matches!(
                cfg.terminal_clipboard_write,
                TerminalClipboardWritePermission::Allowed
            ),
            settings_allow_monitor_switch_main_toolbar: cfg.allow_monitor_switch_main_toolbar,
            settings_allow_multi_edge_toolbar_dock: cfg.allow_multi_edge_toolbar_dock,
            settings_allow_monitor_switch_min_toolbar: cfg.allow_monitor_switch_min_toolbar,
            settings_collapse_toolbar: cfg.collapse_toolbar,
            settings_view_style: cfg.view_style,
            settings_scroll_style: cfg.scroll_style,
            settings_edge_scroll_edge_thickness: cfg.edge_scroll_edge_thickness,
            settings_share_rdp: cfg.share_rdp,
            settings_recording_dir: cfg.recording_dir.clone(),
            settings_service_recording_dir: cfg.service_recording_dir.clone(),
            settings_keep_awake_outgoing: cfg.keep_awake_outgoing,
            settings_keep_awake_incoming: cfg.keep_awake_incoming,
            settings_minimize_tray: cfg.minimize_to_tray,
            settings_start_minimized: cfg.start_minimized,
            settings_autostart: autostart_current,
            autostart_current,
            settings_unlocked: false,
            settings_unlock_pin_input: String::new(),
            settings_unlock_pin_error: None,
            pin_dialog_open: false,
            pin_dialog_input: String::new(),
            pin_dialog_confirm: String::new(),
            pin_dialog_error: None,
            settings_message: None,
            diagnostics_message: None,
            tray,
            quitting: false,
            skip_close_confirm: false,
            close_tabs_confirm_open: false,
            close_tabs_confirm_keep: true,
            startup_hidden: false,
            keep_awake_active: false,
            settings_auto_update: cfg.auto_update_check,
            available_update: None,
            update_busy: false,
            update_status: None,
            update_rx: None,
            startup_update_checked: false,
            host_chat_open: false,
            host_chat_input: String::new(),
            host_chat_log: Vec::new(),
            shortcuts_page: false,
            shortcut_dialog: None,
            shortcut_reset_confirm: false,
            cfg,
            cfg_path,
            cfg_scope,
            hostname,
            host: None,
            host_error: None,
            service_client: if service_mode {
                Some(ServiceHostClient::new())
            } else {
                None
            },
            service_installed,
            service_state,
            service_busy: false,
            service_action_rx: None,
            service_state_checked_at: Instant::now(),
            host_snapshot: HostSnapshot::default(),
            last_host_poll: Instant::now() - Duration::from_secs(1),
            discovery: None,
            book: Arc::new(DeviceBook::new()),
            tab: initial_tab,
            sessions: Vec::new(),
            active_session: None,
            focused_detached_session: None,
            inactive_detached_windows: Vec::new(),
            next_session_id: 1,
            connect_dialog: None,
            windows_session_dialog: None,
            windows_reconnect: None,
            rdp_settings_dialog: None,
            connecting: None,
            switch_connecting: None,
            manual_addr: String::new(),
            password_visible: false,
            clipboard: restdesk_platform::create_clipboard(),
            toast: None,
        };
        if service_mode {
            log::info!("后台服务模式：通过本地控制管道接入被控端 worker");
        } else {
            if app.conn_mode.is_outgoing_only() {
                // 仅主控模式不监听控制端口、不接受其他设备连接
                log::info!("仅主控模式：已跳过本机被控端启动");
                app.host = None;
                app.host_error = None;
            } else {
                app.start_host();
            }
            if app.cfg.discovery_enabled {
                app.start_discovery();
            } else {
                log::info!("局域网自动发现已在配置中关闭，启动时不监听 UDP 发现端口");
            }
        }
        app.refresh_host_snapshot(true);
        app
    }
}

impl Drop for RustDeskLocalApp {
    fn drop(&mut self) {
        // 先断开全部远程会话，再停止本地被控端与发现服务，释放端口
        self.sessions.clear();
        self.active_session = None;
        self.focused_detached_session = None;
        self.switch_connecting = None;
        self.stop_local_discovery();
        self.stop_local_host();
        // 退出时恢复系统电源/屏幕空闲策略
        if self.keep_awake_active {
            system_integration::set_keep_awake(false);
        }
    }
}

impl eframe::App for RustDeskLocalApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_close_request(&ctx);
        // 配置为“启动后隐藏到托盘”且托盘可用时，首帧隐藏窗口
        if self.cfg.start_minimized && !self.startup_hidden && self.tray.is_some() {
            self.startup_hidden = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            log::info!("已按配置在启动后隐藏到系统托盘");
        }
        self.tick(&ctx);
        // 被控端文字聊天窗口在主界面与远程会话界面均可显示
        self.show_host_chat(&ctx);
        // 新建连接对话框打开时暂停主窗口标签会话的键鼠转发；独立窗口会话保持独立交互
        let input_blocked = self.connect_dialog.is_some();
        for tab in &mut self.sessions {
            if !tab.detached_window {
                tab.view.set_input_blocked(input_blocked);
            }
        }

        // 多会话标签栏：主窗口全屏时隐藏标签栏，退出全屏后恢复
        let active_id = self.active_session;
        let active_fullscreen = active_id
            .and_then(|id| self.sessions.iter().find(|t| t.id == id))
            .is_some_and(|tab| tab.view.is_main_fullscreen());
        let attached_tab_count = self.sessions.iter().filter(|t| !t.detached_window).count();
        if attached_tab_count > 0 && !active_fullscreen {
            self.show_session_tabs(ui, &ctx);
        }

        // 有选中会话时显示该会话视图；否则显示主页（本机 / 设备 / 收藏 / 最近 / 设置）
        let active_index = active_id.and_then(|id| {
            self.sessions
                .iter()
                .position(|t| t.id == id)
                .map(|index| (id, index))
        });
        let mut session_action: Option<(u64, SessionAction, String)> = None;
        let mut individual_windows_changed = false;
        if let Some((id, index)) = active_index {
            let prev_individual = self.cfg.displays_as_individual_windows;
            let action;
            let host_name;
            {
                let tab = &mut self.sessions[index];
                action = tab.view.show(ui);
                host_name = tab.view.host_name().to_string();
                let individual = tab.view.displays_as_individual_windows();
                if individual != prev_individual {
                    self.cfg.displays_as_individual_windows = individual;
                    individual_windows_changed = true;
                }
            }
            session_action = Some((id, action, host_name));
        } else {
            if self.active_session.is_some() {
                // 活动会话已不存在时回到主页
                self.active_session = None;
            }
            self.show_sidebar(ui);
            self.show_page(ui);
        }

        if let Some((id, action, host_name)) = session_action {
            self.handle_session_action(&ctx, id, action, &host_name);
        }
        if individual_windows_changed {
            if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                log::warn!("保存独立窗口显示设置失败: {e}");
            }
        }

        // 非活动标签页已打开的独立显示器窗口继续渲染，允许同时查看多个远程显示器；
        // 独立窗口会话自身会在下面统一渲染，不再由后台标签循环重复渲染
        for tab in &mut self.sessions {
            if Some(tab.id) != self.active_session && !tab.detached_window {
                tab.view.show_detached_windows(&ctx);
            }
        }
        // 在主窗口之外打开的新连接独立窗口（参照 RustDesk 多窗口模型）
        self.show_detached_session_windows(&ctx);

        self.show_connect_dialog(&ctx);
        self.show_rdp_settings_dialog(&ctx);
        self.show_windows_session_dialog(&ctx);
        self.show_close_tabs_confirm_dialog(&ctx);
        self.show_toast(&ctx);
        // 定期唤醒界面线程：窗口隐藏到托盘期间也能及时同步发现列表、处理会话与托盘事件
        ctx.request_repaint_after(std::time::Duration::from_millis(300));
    }
}

impl RustDeskLocalApp {
    /// 统一处理主窗口标签与独立窗口会话返回的界面动作。
    fn handle_session_action(
        &mut self,
        ctx: &egui::Context,
        id: u64,
        action: SessionAction,
        host_name: &str,
    ) {
        match action {
            SessionAction::None => {}
            SessionAction::Disconnect => {
                self.close_session(ctx, id);
                self.push_toast(
                    if host_name.trim().is_empty() {
                        "已断开远程连接".to_string()
                    } else {
                        format!("已断开与 {host_name} 的连接")
                    },
                    false,
                );
            }
            SessionAction::SwitchSides => self.request_switch_sides_for(ctx, id, false),
            SessionAction::VideoCodecPreference(preference) => {
                self.cfg.video_codec_preference = preference;
                self.settings_video_codec_preference = preference;
                if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                    log::warn!("保存视频编解码器偏好失败: {e}");
                }
            }
            SessionAction::HardwareCodec(enabled) => {
                self.cfg.hardware_codec = enabled;
                self.settings_hardware_codec = enabled;
                if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                    log::warn!("保存硬件编解码开关失败: {e}");
                }
            }
            SessionAction::I444(enabled) => {
                self.cfg.i444 = enabled;
                if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                    log::warn!("保存 4:4:4 真彩色开关失败: {e}");
                }
            }
            SessionAction::CollapseToolbar(collapsed) => {
                // 参照 RustDesk `toggle_option("collapse_toolbar")`：只写当前对端的选项，
                // 不改全局默认折叠设置，也不影响其他会话。
                self.update_peer_toolbar_state(id, |state| {
                    state.collapse_toolbar = Some(collapsed);
                });
            }
            SessionAction::ToolbarDock(edge, fraction_milli) => {
                let edge = if self.cfg.allow_multi_edge_toolbar_dock {
                    edge
                } else {
                    ToolbarEdge::Top
                };
                let fraction_milli = fraction_milli.min(1000);
                self.update_peer_toolbar_state(id, |state| {
                    state.edge = Some(edge);
                    state.fraction_milli = Some(fraction_milli);
                });
            }
            SessionAction::ToolbarVisible(visible) => {
                // 参照 RustDesk `toggle_option("hide-toolbar")`：隐藏时写入选项，恢复时移除。
                self.update_peer_toolbar_state(id, |state| {
                    state.hide_toolbar = if visible { None } else { Some(true) };
                });
            }
            SessionAction::ToolbarPinned(pinned) => {
                self.cfg.remote_menubar_pinned = pinned;
                if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                    log::warn!("保存工具栏固定状态失败: {e}");
                }
            }
            SessionAction::TerminalClipboardWrite(enabled) => {
                let policy = if enabled {
                    TerminalClipboardWritePermission::Allowed
                } else {
                    TerminalClipboardWritePermission::Denied
                };
                self.cfg.terminal_clipboard_write = policy;
                self.settings_terminal_clipboard_write = enabled;
                for tab in &mut self.sessions {
                    tab.view.set_terminal_clipboard_write_policy(policy);
                }
                if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                    log::warn!("保存终端剪贴板写入授权失败: {e}");
                }
            }
            SessionAction::ViewStyle(style) => {
                self.update_peer_display_state(id, |state| {
                    state.view_style = Some(style);
                });
            }
            SessionAction::ScrollStyle(style) => {
                self.update_peer_display_state(id, |state| {
                    state.scroll_style = Some(style);
                });
            }
            SessionAction::EdgeScrollThickness(thickness) => {
                let thickness = thickness.clamp(
                    crate::config::EDGE_SCROLL_THICKNESS_MIN,
                    crate::config::EDGE_SCROLL_THICKNESS_MAX,
                );
                self.update_peer_display_state(id, |state| {
                    state.edge_scroll_edge_thickness = Some(thickness);
                });
            }
            SessionAction::CustomScalePercent(percent) => {
                let percent = crate::ui::session_view::clamp_custom_scale_percent(percent as i32);
                self.update_peer_display_state(id, |state| {
                    state.view_style = Some(crate::config::RemoteViewStyle::Custom);
                    state.custom_scale_percent = Some(percent);
                });
            }
            SessionAction::CloseTab => self.close_session(ctx, id),
            SessionAction::SwitchTabNext => self.switch_tab_by(ctx, id, true),
            SessionAction::SwitchTabPrev => self.switch_tab_by(ctx, id, false),
        }
    }
}

#[cfg(test)]
mod tests;
