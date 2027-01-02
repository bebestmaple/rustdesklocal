//! 应用配置：设备码、端口、自动发现、一次性/永久密码、审批方式、权限矩阵、IP 规则、画质、加密与系统集成选项。
//!
//! 配置文件以 JSON 保存在 `%APPDATA%\restdesk-local\config.json`，
//! 首次启动时自动生成设备码并落盘。

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use restdesk_platform::system::default_recording_dir;
use restdesk_protocol::{
    ApprovalMode, DEFAULT_CONTROL_PORT, DEFAULT_DISCOVERY_PORT, EncryptionMode, KeyboardMode,
    Permissions, TrustGrant, TrustedClient, VerificationMethod, VideoCodecPreference, device,
    normalize_ip_rules, parse_ip_rule,
};
use serde::{Deserialize, Serialize};

use crate::infra::secret::{
    SecretScope, is_protected, protect_secret, secret_key_path, unprotect_secret,
};
use crate::shortcuts::{ShortcutConfig, deserialize_shortcut_config};

/// 单条本地端口转发映射（参照 RustDesk peer 配置中的 `port_forwards` 三元组
/// `(local_port, remote_host, remote_port)`，新软件改用命名结构持久化）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForwardRule {
    /// 本机监听端口（`127.0.0.1:<local_port>`）
    pub local_port: u16,
    /// 被控端目标主机（经统一目标规范化）
    pub remote_host: String,
    /// 被控端目标端口
    pub remote_port: u16,
}

impl PortForwardRule {
    /// 规范化的 `主机:端口` 目标字符串。
    pub fn target(&self) -> String {
        restdesk_protocol::port_forward::normalize_target(
            &self.remote_host,
            u32::from(self.remote_port),
        )
        .map(|(_, _, target)| target)
        .unwrap_or_default()
    }
}

/// 默认 RDP 端口（与 RustDesk `rdp_port` 选项缺省值一致）。
pub const DEFAULT_RDP_PORT: u16 = 3389;

/// 主控端按设备（远端地址）保存的 RDP 转发设置（参照 RustDesk peer option 中的
/// `rdp_port`、`rdp_username`、`rdp_password`；密码仅内存明文，落盘由 `rdp_passwords_protected` 加密）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RdpSettings {
    /// 被控端 RDP 服务端口（默认 3389）
    pub port: u16,
    /// 通过 `cmdkey` 注入的 RDP 用户名（可空）
    pub username: String,
    /// 通过 `cmdkey` 注入的 RDP 密码（可空，不直接写入 JSON）
    #[serde(skip)]
    pub password: String,
}

impl Default for RdpSettings {
    fn default() -> Self {
        Self {
            port: DEFAULT_RDP_PORT,
            username: String::new(),
            password: String::new(),
        }
    }
}

/// 单台设备最多保存的端口转发映射数量（与单条隧道最大通道数一致）。
pub const MAX_PORT_FORWARD_RULES: usize = 256;

/// 去重并规范化端口转发映射：丢弃 0 端口、非法主机/端口，同一本地端口只保留首项。
pub fn normalize_port_forward_rules(rules: Vec<PortForwardRule>) -> Vec<PortForwardRule> {
    let mut out = Vec::new();
    for rule in rules {
        if rule.local_port == 0 || out.len() >= MAX_PORT_FORWARD_RULES {
            continue;
        }
        let Ok((host, port, _)) = restdesk_protocol::port_forward::normalize_target(
            &rule.remote_host,
            u32::from(rule.remote_port),
        ) else {
            continue;
        };
        let Ok(remote_port) = u16::try_from(port) else {
            continue;
        };
        if out
            .iter()
            .any(|r: &PortForwardRule| r.local_port == rule.local_port)
        {
            continue;
        }
        out.push(PortForwardRule {
            local_port: rule.local_port,
            remote_host: host,
            remote_port,
        });
    }
    out
}

/// 最近连接记录（最多保留 [`MAX_RECENT`] 条）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentEntry {
    /// 连接地址（`IP:端口`）
    pub addr: String,
    /// 设备名称（局域网发现的主机名或手动输入的地址）
    pub hostname: String,
    /// 最近连接时间（Unix 毫秒时间戳，仅用于展示与排序）
    #[serde(default)]
    pub last_time_ms: u64,
}

/// 最近连接与收藏的最大条数。
pub const MAX_RECENT: usize = 12;

/// 布尔配置项的默认值 true。
fn default_true() -> bool {
    true
}

/// 自动断开不活跃会话的默认超时分钟数（参照 RustDesk `auto-disconnect-timeout`）。
fn default_auto_disconnect_timeout() -> u64 {
    10
}

/// 终端应用通过 OSC 52 写入剪贴板的本地授权状态（参照 RustDesk 三态本地选项
/// `allow-terminal-clipboard-write`：未配置时首次请求弹出授权横幅，选择后持久化为允许/拒绝）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalClipboardWritePermission {
    /// 尚未选择（首次收到 OSC 52 请求时提示启用/拒绝）
    #[default]
    Unconfigured,
    /// 允许终端应用直接写入剪贴板
    Allowed,
    /// 拒绝终端应用写入剪贴板
    Denied,
}

impl TerminalClipboardWritePermission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::Allowed => "allowed",
            Self::Denied => "denied",
        }
    }
}

/// 远程工具栏停靠边缘（参照 RustDesk `remote-menubar-edge`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolbarEdge {
    #[default]
    Top,
    Right,
    Bottom,
    Left,
}

impl ToolbarEdge {
    pub const ALL: [Self; 4] = [Self::Top, Self::Right, Self::Bottom, Self::Left];

    pub fn is_horizontal(self) -> bool {
        matches!(self, Self::Top | Self::Bottom)
    }
}

/// 按对端设备码保存的远程工具栏会话状态（对应 RustDesk `PeerConfig.options` 中的
/// `collapse_toolbar` / `hide-toolbar` / `remote-menubar-edge` / `remote-menubar-frac`）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerToolbarState {
    /// 手动折叠状态；缺省时回退到全局默认折叠选项
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapse_toolbar: Option<bool>,
    /// 整条工具栏是否隐藏；缺省为显示
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hide_toolbar: Option<bool>,
    /// 停靠边缘；缺省为顶部
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<ToolbarEdge>,
    /// 沿边比例千分比 0..=1000；缺省为 500
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fraction_milli: Option<u16>,
}

/// 远程画面显示样式（参照 RustDesk `view-style` 的 `adaptive` / `original` / `custom`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteViewStyle {
    /// 原始比例：远端一个像素对应本机一个物理像素，超出画布时按滚动设置查看
    Original,
    /// 自适应：整幅画面等比缩放并居中显示在画布内
    #[default]
    Adaptive,
    /// 自定义比例：按会话自定义缩放百分比显示（参照 RustDesk `custom_scale_percent`）
    Custom,
}

impl RemoteViewStyle {
    /// 工具条可选的显示样式（含会话级自定义比例）。
    pub const ALL: [Self; 3] = [Self::Adaptive, Self::Original, Self::Custom];
    /// 设置页作为新会话默认值提供的显示样式（参照 RustDesk 默认设置仅 original/adaptive）。
    pub const DEFAULT_OPTIONS: [Self; 2] = [Self::Adaptive, Self::Original];

    pub fn name(self) -> &'static str {
        match self {
            Self::Adaptive => "自适应",
            Self::Original => "原始比例",
            Self::Custom => "自定义比例",
        }
    }
}

/// 原始比例画面超出画布时的滚动方式（参照 RustDesk `scroll-style`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteScrollStyle {
    /// 自动：画面居中裁切，不显示滚动条也不边缘滚动
    #[default]
    Auto,
    /// 滚动条：在画布右侧/底部显示可拖动滚动条
    Bar,
    /// 边缘滚动：鼠标移到画布边缘时自动滚动画面
    Edge,
}

impl RemoteScrollStyle {
    pub const ALL: [Self; 3] = [Self::Auto, Self::Bar, Self::Edge];

    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Bar => "滚动条",
            Self::Edge => "边缘滚动",
        }
    }
}

/// 边缘滚动触发区域厚度（点击像素）下限、上限与默认值（参照 RustDesk `EdgeThicknessControl`）。
pub const EDGE_SCROLL_THICKNESS_MIN: u16 = 20;
pub const EDGE_SCROLL_THICKNESS_MAX: u16 = 150;
pub const DEFAULT_EDGE_SCROLL_THICKNESS: u16 = 100;

fn default_edge_scroll_thickness() -> u16 {
    DEFAULT_EDGE_SCROLL_THICKNESS
}

/// 按对端保存的远程显示设置（对应 RustDesk `PeerConfig` 的 `view_style` /
/// `scroll_style` / `edge_scroll_edge_thickness`，在会话工具栏修改时写入该对端配置）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerDisplayState {
    /// 显示样式；缺省时回退到全局默认显示样式
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_style: Option<RemoteViewStyle>,
    /// 滚动方式；缺省时回退到全局默认滚动方式
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll_style: Option<RemoteScrollStyle>,
    /// 边缘滚动触发厚度（像素）；缺省时回退到全局默认厚度
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_scroll_edge_thickness: Option<u16>,
    /// 自定义显示比例百分比（5..=1000，参照 RustDesk `ui_flutter.custom_scale_percent`）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_scale_percent: Option<u16>,
}

/// 运行时配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// 本机设备码（9 位数字）
    pub device_id: String,
    /// 控制端口（TCP）
    pub control_port: u16,
    /// 发现端口（UDP）
    pub discovery_port: u16,
    /// 是否启用局域网自动发现（UDP 广播/查询）；关闭后仍可通过输入 IP 直接连接
    pub discovery_enabled: bool,
    /// 永久访问密码（内存中保存明文，不直接落盘；落盘时由 `fixed_password_protected` 加密保存）
    #[serde(skip)]
    pub fixed_password: String,
    /// 加密保护后的永久密码（仅用于落盘，加载时解密到 `fixed_password`）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub fixed_password_protected: String,
    /// 一次性密码长度（6/8/10，参照 RustDesk）
    pub one_time_password_len: u8,
    /// 一次性密码是否仅使用数字（参照 RustDesk `allow-numeric-one-time-password`，默认关闭，
    /// 关闭时使用不含 0/1/l/o 的小写字母与数字）
    pub allow_numeric_one_time_password: bool,
    /// 访问密码验证方式（仅一次性 / 仅永久 / 两者）
    pub verification_method: VerificationMethod,
    /// 连接审批方式（密码 / 点击同意 / 密码+点击同意）
    pub approval_mode: ApprovalMode,
    /// 被控端新会话默认权限
    pub host_permissions: Permissions,
    /// 被控端 IP 白名单（空表示不限制）
    pub ip_whitelist: Vec<String>,
    /// 被控端 IP 黑名单（优先于白名单）
    pub ip_blacklist: Vec<String>,
    /// 被控端 ID 白名单（空表示不限制；支持 `*` / `?` 通配符，对照 RustDesk `id-whitelist`）
    pub id_whitelist: Vec<String>,
    /// 默认推流帧率上限（1..=60）
    pub fps: u8,
    /// 默认 JPEG 质量（10..=95）
    pub quality: u8,
    /// 是否使用 DirectX（DXGI）捕获屏幕；失败自动回退 GDI（参照 RustDesk）
    #[serde(default = "default_true")]
    pub dxgi_capture: bool,
    /// 是否启用自适应码率（参照 RustDesk 的 `enable-abr` 选项，默认开启）
    #[serde(default = "default_true")]
    pub adaptive_bitrate: bool,
    /// 主控端视频编解码器偏好（参照 RustDesk 的 `codec-preference`，默认自动）
    #[serde(default)]
    pub video_codec_preference: VideoCodecPreference,
    /// 是否启用硬件 H.264/H.265 编解码（参照 RustDesk 的 `enable-hwcodec`，默认开启；
    /// 关闭后使用软件 AV1/VP9/VP8 编解码）
    #[serde(default = "default_true")]
    pub hardware_codec: bool,
    /// 是否启用 4:4:4 真彩色（参照 RustDesk 的 `i444` 选项，默认关闭；仅 VP9/AV1 软件编码生效）
    #[serde(default)]
    pub i444: bool,
    /// 被控端音频输入设备名称；空字符串表示系统声音环回（参照 RustDesk 的 `audio-input`）
    #[serde(default)]
    pub audio_input: String,
    /// 传出会话（本机控制其它电脑）连接成功后自动录制到本机（参照 RustDesk 的自动录制传出会话）
    #[serde(default)]
    pub auto_record_outgoing: bool,
    /// 传入会话（本机被控）自动录制到被控端本机录像目录（参照 RustDesk 的自动录制传入会话）
    #[serde(default)]
    pub auto_record_incoming: bool,
    /// 传入会话（本机被控）期间移除桌面壁纸，结束后恢复（参照 RustDesk 的 `allow-remove-wallpaper`）
    #[serde(default)]
    pub remove_wallpaper_incoming: bool,
    /// 自动关闭不活跃的会话（参照 RustDesk 的 `allow-auto-disconnect`）
    #[serde(default)]
    pub auto_disconnect: bool,
    /// 自动断开不活跃会话的超时分钟数（参照 RustDesk 的 `auto-disconnect-timeout`，默认 10）
    #[serde(default = "default_auto_disconnect_timeout")]
    pub auto_disconnect_timeout_minutes: u64,
    /// 仅当主窗口打开时允许连接（参照 RustDesk 的 `allow-only-conn-window-open`，仅后台服务模式生效）
    #[serde(default)]
    pub only_allow_conn_window_open: bool,
    /// 关闭多个远程标签前确认（参照 RustDesk 的 `enable-confirm-closing-tabs`，默认开启）
    #[serde(default = "default_true")]
    pub confirm_closing_tabs: bool,
    /// 在新标签页中打开新连接（参照 RustDesk `enable-open-new-connections-in-tabs`，默认开启；
    /// 关闭后每个新的桌面远程连接在独立窗口中打开，文件传输/摄像头/终端/端口转发仍使用标签页）
    #[serde(default = "default_true")]
    pub enable_open_new_connections_in_tabs: bool,
    /// 终端应用通过 OSC 52 写入剪贴板的本地授权（参照 RustDesk `allow-terminal-clipboard-write`）
    #[serde(default)]
    pub terminal_clipboard_write: TerminalClipboardWritePermission,
    /// 会话间同步剪贴板（参照 RustDesk 的 `allow-sync-clipboard-between-sessions`：
    /// 在一个远程会话中复制的文本或图片也发送到其他已连接会话的剪贴板，默认关闭）
    #[serde(default)]
    pub sync_clipboard_between_sessions: bool,
    /// 启用 RDP 会话共享（参照 RustDesk `share_rdp`：Windows 后台服务模式下允许多个登录会话，
    /// 主控端连接后可选择要共享的会话；默认开启）
    #[serde(default = "default_true")]
    pub share_rdp: bool,
    /// 本机录像保存目录（对应 RustDesk 本地配置项 `video-save-directory`；为空时使用 `Videos\RustDeskLocal`）
    #[serde(default)]
    pub recording_dir: String,
    /// 后台服务模式传入录像保存目录（对应 RustDesk `windows-service-video-save-directory`；
    /// 仅接受绝对路径，为空或非法时回退 `%ProgramData%\RustDeskLocal\recording`）
    #[serde(default)]
    pub service_recording_dir: String,
    /// 被控端传输加密设置（关闭 / 优先 / 强制，默认优先）
    pub encryption_mode: EncryptionMode,
    /// 远程会话开启隐私屏时默认同时锁定被控端本机键鼠
    pub privacy_lock_input: bool,
    /// 远程会话中在每个显示器各自的独立窗口显示（参照 RustDesk 的 `displays-as-individual-windows`）
    #[serde(default)]
    pub displays_as_individual_windows: bool,
    /// 在主工具栏显示显示器循环切换按钮（参照 RustDesk `allow-monitor-switch-main-toolbar`，默认关闭）
    #[serde(default)]
    pub allow_monitor_switch_main_toolbar: bool,
    /// 允许远程工具栏停靠到任意边缘（参照 RustDesk `allow-multi-edge-toolbar-dock`，默认关闭，仅顶部水平拖动）
    #[serde(default)]
    pub allow_multi_edge_toolbar_dock: bool,
    /// 折叠后的最小化工具栏中显示显示器切换按钮（参照 RustDesk `allow-monitor-switch-min-toolbar`，默认关闭）
    #[serde(default)]
    pub allow_monitor_switch_min_toolbar: bool,
    /// 默认折叠远程工具栏（参照 RustDesk `collapse_toolbar`，默认关闭）
    #[serde(default)]
    pub collapse_toolbar: bool,
    /// 远程工具栏是否固定（参照 RustDesk 本地选项 `remoteMenubarState.pin`，全局共享）
    #[serde(default)]
    pub remote_menubar_pinned: bool,
    /// 按对端设备码保存的远程工具栏会话状态（折叠/隐藏/停靠边缘与位置）
    #[serde(default)]
    pub peer_toolbar_states: HashMap<String, PeerToolbarState>,
    /// 按对端设备码保存的远程显示设置（显示样式/滚动方式/边缘滚动厚度）
    #[serde(default)]
    pub peer_display_states: HashMap<String, PeerDisplayState>,
    /// 新远程会话默认显示样式（参照 RustDesk 用户默认选项 `view_style`）
    #[serde(default)]
    pub view_style: RemoteViewStyle,
    /// 新远程会话默认滚动方式（参照 RustDesk 用户默认选项 `scroll_style`）
    #[serde(default)]
    pub scroll_style: RemoteScrollStyle,
    /// 新远程会话默认边缘滚动触发厚度（参照 RustDesk 用户默认选项 `edge-scroll-edge-thickness`）
    #[serde(default = "default_edge_scroll_thickness")]
    pub edge_scroll_edge_thickness: u16,
    /// 远程会话默认键盘输入模式（1:1 传输 / 翻译模式 / 传统模式）
    #[serde(default)]
    pub keyboard_mode: KeyboardMode,
    /// 传出会话（本机控制其它电脑）期间保持本机屏幕常亮（参照 RustDesk）
    #[serde(default = "default_true")]
    pub keep_awake_outgoing: bool,
    /// 传入会话（本机被控）期间保持本机屏幕常亮（参照 RustDesk）
    #[serde(default = "default_true")]
    pub keep_awake_incoming: bool,
    /// 双重认证（2FA）Base32 密钥（内存明文，不直接落盘；落盘经跨平台 AEAD 加密）
    #[serde(skip)]
    pub totp_secret: String,
    /// 加密保护后的双重认证密钥（仅用于落盘）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub totp_secret_protected: String,
    /// 解锁设置页的 PIN 码（内存明文，不直接落盘；留空表示不启用）
    #[serde(skip)]
    pub unlock_pin: String,
    /// 加密保护后的解锁 PIN 码（仅用于落盘）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unlock_pin_protected: String,
    /// 是否启用受信任设备（关闭后已有令牌失效且不再签发新令牌，参照 RustDesk `enable-trusted-devices`）
    #[serde(default = "default_true")]
    pub enable_trusted_devices: bool,
    /// 本机作为被控端时已记住的受信任设备（仅保存令牌摘要）
    #[serde(default)]
    pub trusted_clients: Vec<TrustedClient>,
    /// 本机作为主控端时按被控端设备码保存的受信任设备令牌（内存明文，不直接落盘；落盘经跨平台 AEAD 加密）
    #[serde(skip)]
    pub trust_tokens: HashMap<String, TrustGrant>,
    /// 加密保护后的受信任设备令牌表（仅用于落盘）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub trust_tokens_protected: String,
    /// 启动时自动检查更新（参照 RustDesk 的自动更新）
    #[serde(default)]
    pub auto_update_check: bool,
    /// 关闭主窗口时最小化到系统托盘（后台继续提供被控服务）
    pub minimize_to_tray: bool,
    /// 启动后直接隐藏到系统托盘
    pub start_minimized: bool,
    /// 收藏的设备地址列表（`IP:端口`）
    pub favorites: Vec<String>,
    /// 最近连接记录（最近在前）
    pub recent: Vec<RecentEntry>,
    /// 远程会话键盘快捷键配置；字段损坏时仅回退默认值，不影响其他配置
    #[serde(deserialize_with = "deserialize_shortcut_config")]
    pub keyboard_shortcuts: ShortcutConfig,
    /// 被控端长期 Ed25519 身份私钥种子（十六进制，内存明文，不直接落盘；落盘经跨平台 AEAD 加密）
    #[serde(skip)]
    pub host_identity_secret: String,
    /// 加密保护后的被控端身份私钥（仅用于落盘）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_identity_secret_protected: String,
    /// 主控端按被控端设备码固定的身份公钥（TOFU，设备码 -> 公钥十六进制）
    #[serde(default)]
    pub pinned_host_identities: HashMap<String, String>,
    /// 主控端按被控端地址保存的远程终端持久服务编号（地址 -> 服务编号，断线重连时恢复会话）
    #[serde(default)]
    pub terminal_services: HashMap<String, String>,
    /// 主控端按设备码保存的端口转发映射（对应 RustDesk PeerConfig.port_forwards，
    /// 重连设备时自动重建本地监听；设备码为空时以远端地址作为键）
    #[serde(default)]
    pub port_forwards: HashMap<String, Vec<PortForwardRule>>,
    /// 主控端按远端地址保存的 RDP 转发设置（端口/用户名，密码仅内存保存）
    #[serde(default)]
    pub rdp_settings: HashMap<String, RdpSettings>,
    /// 加密保护后的 RDP 密码表（仅用于落盘）
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rdp_passwords_protected: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            control_port: DEFAULT_CONTROL_PORT,
            discovery_port: DEFAULT_DISCOVERY_PORT,
            discovery_enabled: true,
            fixed_password: String::new(),
            fixed_password_protected: String::new(),
            one_time_password_len: 6,
            allow_numeric_one_time_password: false,
            verification_method: VerificationMethod::Both,
            approval_mode: ApprovalMode::Password,
            host_permissions: Permissions::all(),
            ip_whitelist: Vec::new(),
            ip_blacklist: Vec::new(),
            id_whitelist: Vec::new(),
            fps: 15,
            quality: 70,
            dxgi_capture: true,
            adaptive_bitrate: true,
            video_codec_preference: VideoCodecPreference::Auto,
            hardware_codec: true,
            i444: false,
            audio_input: String::new(),
            auto_record_outgoing: false,
            auto_record_incoming: false,
            remove_wallpaper_incoming: false,
            auto_disconnect: false,
            auto_disconnect_timeout_minutes: 10,
            only_allow_conn_window_open: false,
            confirm_closing_tabs: true,
            enable_open_new_connections_in_tabs: true,
            terminal_clipboard_write: TerminalClipboardWritePermission::Unconfigured,
            sync_clipboard_between_sessions: false,
            share_rdp: true,
            recording_dir: String::new(),
            service_recording_dir: String::new(),
            encryption_mode: EncryptionMode::Preferred,
            privacy_lock_input: false,
            displays_as_individual_windows: false,
            allow_monitor_switch_main_toolbar: false,
            allow_multi_edge_toolbar_dock: false,
            allow_monitor_switch_min_toolbar: false,
            collapse_toolbar: false,
            remote_menubar_pinned: false,
            peer_toolbar_states: HashMap::new(),
            peer_display_states: HashMap::new(),
            view_style: RemoteViewStyle::Adaptive,
            scroll_style: RemoteScrollStyle::Auto,
            edge_scroll_edge_thickness: DEFAULT_EDGE_SCROLL_THICKNESS,
            keyboard_mode: KeyboardMode::Translate,
            keep_awake_outgoing: true,
            keep_awake_incoming: true,
            totp_secret: String::new(),
            totp_secret_protected: String::new(),
            unlock_pin: String::new(),
            unlock_pin_protected: String::new(),
            enable_trusted_devices: true,
            trusted_clients: Vec::new(),
            trust_tokens: HashMap::new(),
            trust_tokens_protected: String::new(),
            auto_update_check: false,
            minimize_to_tray: true,
            start_minimized: false,
            favorites: Vec::new(),
            recent: Vec::new(),
            keyboard_shortcuts: ShortcutConfig::default(),
            host_identity_secret: String::new(),
            host_identity_secret_protected: String::new(),
            pinned_host_identities: HashMap::new(),
            terminal_services: HashMap::new(),
            port_forwards: HashMap::new(),
            rdp_settings: HashMap::new(),
            rdp_passwords_protected: String::new(),
        }
    }
}

impl AppConfig {
    /// 读取某个对端的工具栏状态；未保存过的字段保持 `None`，由调用方回退默认值。
    pub fn peer_toolbar_state(&self, peer_key: &str) -> PeerToolbarState {
        self.peer_toolbar_states
            .get(peer_key.trim())
            .cloned()
            .unwrap_or_default()
    }

    /// 读取某个对端的显示设置；未保存过的字段保持 `None`，由调用方回退默认值。
    pub fn peer_display_state(&self, peer_key: &str) -> PeerDisplayState {
        self.peer_display_states
            .get(peer_key.trim())
            .cloned()
            .unwrap_or_default()
    }

    /// 把某个对端的显示设置写回配置（仅修改对应设备条目，不影响其他对端）。
    pub fn set_peer_display_state(&mut self, peer_key: &str, state: PeerDisplayState) {
        let key = peer_key.trim();
        if key.is_empty() {
            return;
        }
        if state == PeerDisplayState::default() {
            self.peer_display_states.remove(key);
        } else {
            self.peer_display_states.insert(key.to_string(), state);
        }
    }

    /// 把某个对端的工具栏状态写回配置（仅修改对应设备条目，不影响其他对端）。
    pub fn set_peer_toolbar_state(&mut self, peer_key: &str, state: PeerToolbarState) {
        let key = peer_key.trim();
        if key.is_empty() {
            return;
        }
        self.peer_toolbar_states.insert(key.to_string(), state);
    }

    /// 本机录像保存目录：配置非空时使用配置值，否则回退默认 `Videos\RustDeskLocal`。
    ///
    /// 对应 RustDesk `video_save_directory(false)` 的取值规则：只裁剪首尾空白，
    /// 保留相对路径原样（不做 `~` 展开），空值使用用户录像目录。
    pub fn recording_directory(&self) -> PathBuf {
        effective_recording_dir(&self.recording_dir)
    }

    /// 后台服务模式传入录像保存目录。
    pub fn service_recording_directory(&self) -> PathBuf {
        effective_service_recording_dir(&self.service_recording_dir)
    }

    /// 记录一次成功连接：写入最近连接（按地址去重、最近在前、超过上限截断）。
    pub fn record_recent(&mut self, addr: &str, hostname: &str, now_ms: u64) {
        let addr = addr.trim();
        if addr.is_empty() {
            return;
        }
        self.recent.retain(|r| r.addr != addr);
        self.recent.insert(
            0,
            RecentEntry {
                addr: addr.to_string(),
                hostname: hostname.to_string(),
                last_time_ms: now_ms,
            },
        );
        self.recent.truncate(MAX_RECENT);
    }

    /// 切换某个地址的收藏状态，返回切换后是否已收藏。
    pub fn toggle_favorite(&mut self, addr: &str) -> bool {
        let addr = addr.trim();
        if addr.is_empty() {
            return false;
        }
        if let Some(pos) = self.favorites.iter().position(|a| a == addr) {
            self.favorites.remove(pos);
            false
        } else {
            self.favorites.push(addr.to_string());
            true
        }
    }

    /// 是否已收藏某个地址。
    pub fn is_favorite(&self, addr: &str) -> bool {
        self.favorites.iter().any(|a| a == addr)
    }
}

/// 解析录像保存目录：去首尾空白后非空取配置值，否则回退默认用户录像目录。
pub fn effective_recording_dir(value: &str) -> PathBuf {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        default_recording_dir()
    } else {
        PathBuf::from(trimmed)
    }
}

/// 解析后台服务录像保存目录：去首尾空白后必须为绝对路径，否则回退默认服务目录。
/// 对应 RustDesk `validate_windows_service_video_save_directory` 的取值规则。
pub fn effective_service_recording_dir(value: &str) -> PathBuf {
    let trimmed = value.trim();
    if !trimmed.is_empty() && Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else {
        restdesk_platform::system::service_recording_dir()
    }
}

impl AppConfig {
    /// 从文件加载配置；文件不存在或内容损坏时返回默认配置。
    ///
    /// 仅识别跨平台 `aeadv1:` 密文。
    pub fn load(path: &Path) -> Self {
        Self::load_scoped(path, SecretScope::User)
    }

    /// 按指定作用域从文件加载配置。
    pub fn load_scoped(path: &Path, _scope: SecretScope) -> Self {
        let key_path = secret_key_path(path);
        match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<AppConfig>(&text) {
                Ok(mut cfg) => {
                    // 解密受保护字段；任何非法或非密文格式均清空对应字段
                    if !cfg.fixed_password_protected.is_empty() {
                        if is_protected(&cfg.fixed_password_protected) {
                            match unprotect_secret(&cfg.fixed_password_protected, &key_path) {
                                Some(p) => cfg.fixed_password = p,
                                None => {
                                    log::warn!(
                                        "配置文件 {} 中的永久密码无法解密（密钥文件缺失、损坏或配置来自其他设备），已清空",
                                        path.display()
                                    );
                                    cfg.fixed_password.clear();
                                }
                            }
                        } else {
                            log::warn!("配置文件中的永久密码保护格式非法，已清空");
                            cfg.fixed_password.clear();
                        }
                        cfg.fixed_password_protected.clear();
                    }
                    if !cfg.totp_secret_protected.is_empty() {
                        if is_protected(&cfg.totp_secret_protected) {
                            match unprotect_secret(&cfg.totp_secret_protected, &key_path) {
                                Some(s) => cfg.totp_secret = s,
                                None => {
                                    log::warn!("配置文件中的双重认证密钥无法解密，已清空");
                                    cfg.totp_secret.clear();
                                }
                            }
                        } else {
                            log::warn!("配置文件中的双重认证密钥保护格式非法，已清空");
                            cfg.totp_secret.clear();
                        }
                        cfg.totp_secret_protected.clear();
                    }
                    if !cfg.unlock_pin_protected.is_empty() {
                        if is_protected(&cfg.unlock_pin_protected) {
                            match unprotect_secret(&cfg.unlock_pin_protected, &key_path) {
                                Some(s) => cfg.unlock_pin = s,
                                None => {
                                    log::warn!(
                                        "配置文件中的解锁 PIN 无法解密（密钥文件缺失、损坏或配置来自其他设备），已清除"
                                    );
                                    cfg.unlock_pin.clear();
                                }
                            }
                        } else {
                            log::warn!("配置文件中的解锁 PIN 保护格式非法，已清除");
                            cfg.unlock_pin.clear();
                        }
                        cfg.unlock_pin_protected.clear();
                    }
                    if !cfg.trust_tokens_protected.is_empty() {
                        if is_protected(&cfg.trust_tokens_protected) {
                            match unprotect_secret(&cfg.trust_tokens_protected, &key_path) {
                                Some(s) => {
                                    cfg.trust_tokens = serde_json::from_str(&s).unwrap_or_default();
                                }
                                None => {
                                    log::warn!("配置文件中的受信任设备令牌无法解密，已清空");
                                    cfg.trust_tokens.clear();
                                }
                            }
                        } else {
                            log::warn!("配置文件中的受信任设备令牌保护格式非法，已清空");
                            cfg.trust_tokens.clear();
                        }
                        cfg.trust_tokens_protected.clear();
                    }
                    if !cfg.host_identity_secret_protected.is_empty() {
                        if is_protected(&cfg.host_identity_secret_protected) {
                            match unprotect_secret(&cfg.host_identity_secret_protected, &key_path) {
                                Some(s) => cfg.host_identity_secret = s,
                                None => {
                                    log::warn!("配置文件中的被控端身份私钥无法解密，将重新生成");
                                    cfg.host_identity_secret.clear();
                                }
                            }
                        } else {
                            log::warn!("配置文件中的被控端身份私钥保护格式非法，将重新生成");
                            cfg.host_identity_secret.clear();
                        }
                        cfg.host_identity_secret_protected.clear();
                    }
                    if !cfg.rdp_passwords_protected.is_empty() {
                        if is_protected(&cfg.rdp_passwords_protected) {
                            match unprotect_secret(&cfg.rdp_passwords_protected, &key_path) {
                                Some(s) => {
                                    let passwords: HashMap<String, String> =
                                        serde_json::from_str(&s).unwrap_or_default();
                                    for (peer, password) in passwords {
                                        cfg.rdp_settings.entry(peer).or_default().password =
                                            password;
                                    }
                                }
                                None => {
                                    log::warn!("配置文件中的 RDP 密码无法解密，已清空");
                                    for settings in cfg.rdp_settings.values_mut() {
                                        settings.password.clear();
                                    }
                                }
                            }
                        } else {
                            log::warn!("配置文件中的 RDP 密码保护格式非法，已清空");
                            for settings in cfg.rdp_settings.values_mut() {
                                settings.password.clear();
                            }
                        }
                        cfg.rdp_passwords_protected.clear();
                    }
                    cfg
                }
                Err(e) => {
                    log::warn!("配置文件 {} 解析失败（{e}），使用默认配置", path.display());
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// 保存配置（自动创建父目录；敏感字段使用跨平台 ChaCha20-Poly1305 加密后落盘，不写明文）。
    #[cfg(test)]
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.save_scoped(path, SecretScope::User)
    }

    /// 按指定作用域保存配置（后台服务共享配置与用户配置使用同名密钥文件保护）。
    pub fn save_scoped(&self, path: &Path, _scope: SecretScope) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let key_path = secret_key_path(path);
        let mut disk = self.clone();
        disk.fixed_password_protected = if self.fixed_password.is_empty() {
            String::new()
        } else {
            protect_secret(&self.fixed_password, &key_path)?
        };
        disk.totp_secret_protected = if self.totp_secret.is_empty() {
            String::new()
        } else {
            protect_secret(&self.totp_secret, &key_path)?
        };
        disk.unlock_pin_protected = if self.unlock_pin.is_empty() {
            String::new()
        } else {
            protect_secret(&self.unlock_pin, &key_path)?
        };
        disk.trust_tokens_protected = if self.trust_tokens.is_empty() {
            String::new()
        } else {
            let json = serde_json::to_string(&self.trust_tokens).map_err(io::Error::other)?;
            protect_secret(&json, &key_path)?
        };
        disk.host_identity_secret_protected = if self.host_identity_secret.is_empty() {
            String::new()
        } else {
            protect_secret(&self.host_identity_secret, &key_path)?
        };
        let rdp_passwords: HashMap<&str, &str> = self
            .rdp_settings
            .iter()
            .filter(|(_, s)| !s.password.is_empty())
            .map(|(peer, s)| (peer.as_str(), s.password.as_str()))
            .collect();
        disk.rdp_passwords_protected = if rdp_passwords.is_empty() {
            String::new()
        } else {
            let json = serde_json::to_string(&rdp_passwords).map_err(io::Error::other)?;
            protect_secret(&json, &key_path)?
        };
        let text = serde_json::to_string_pretty(&disk).map_err(io::Error::other)?;
        fs::write(path, text)
    }

    /// 修正不合法的字段：返回是否发生了修改。
    ///
    /// - 设备码为空或格式非法：由种子稳定派生（或随机）
    /// - 端口为 0：恢复默认端口
    /// - 帧率、质量越界：夹紧到合法范围
    /// - 永久密码长度不合法（非空但不在 6..=64）：清空
    pub fn sanitize(&mut self, seed: &str) -> bool {
        let mut changed = false;
        if device::normalize_device_id(&self.device_id).is_err() {
            self.device_id = if seed.trim().is_empty() {
                device::random_device_id()
            } else {
                device::generate_device_id(seed)
            };
            changed = true;
        }
        if self.control_port == 0 {
            self.control_port = DEFAULT_CONTROL_PORT;
            changed = true;
        }
        if self.discovery_port == 0 {
            self.discovery_port = DEFAULT_DISCOVERY_PORT;
            changed = true;
        }
        let fps = self.fps.clamp(1, 60);
        if fps != self.fps {
            self.fps = fps;
            changed = true;
        }
        let quality = self.quality.clamp(10, 95);
        if quality != self.quality {
            self.quality = quality;
            changed = true;
        }
        // 新会话默认显示样式只提供自适应/原始比例（自定义比例仅在会话工具条按对端选择）
        if self.view_style == RemoteViewStyle::Custom {
            self.view_style = RemoteViewStyle::Adaptive;
            changed = true;
        }
        // 按对端保存的自定义比例范围 5..=1000，越界值修正回默认 100
        for state in self.peer_display_states.values_mut() {
            if let Some(percent) = state.custom_scale_percent {
                let clamped = percent.clamp(
                    crate::ui::session_view::CUSTOM_SCALE_MIN_PERCENT,
                    crate::ui::session_view::CUSTOM_SCALE_MAX_PERCENT,
                );
                if clamped != percent {
                    state.custom_scale_percent = Some(clamped);
                    changed = true;
                }
            }
        }
        // 音频输入设备名称来自系统枚举，保留原样（不裁剪空格），仅拒绝明显异常的超长值
        if self.audio_input.chars().count() > 256 {
            self.audio_input.clear();
            changed = true;
        }
        // 录像目录只去掉配置中误带的周围空白；为空表示使用默认用户录像目录。
        let recording_dir = self.recording_dir.trim().to_string();
        if recording_dir != self.recording_dir {
            self.recording_dir = recording_dir;
            changed = true;
        }
        // 后台服务录像目录同样只裁剪空白；非绝对路径在解析时忽略并回退默认服务目录。
        let service_recording_dir = self.service_recording_dir.trim().to_string();
        if service_recording_dir != self.service_recording_dir {
            self.service_recording_dir = service_recording_dir;
            changed = true;
        }
        if !self.fixed_password.is_empty() {
            let p = self.fixed_password.trim();
            // 永久密码最短 6 位（与 RustDesk 一致）
            if p.len() < 6 || p.len() > 64 {
                self.fixed_password.clear();
                changed = true;
            } else if p != self.fixed_password {
                self.fixed_password = p.to_string();
                changed = true;
            }
        }
        // 双重认证密钥必须是合法 Base32 且解码后非空
        let totp = self.totp_secret.trim().to_string();
        if !totp.is_empty()
            && restdesk_protocol::totp::base32_decode(&totp)
                .map(|k| k.is_empty())
                .unwrap_or(true)
        {
            self.totp_secret.clear();
            changed = true;
        } else if totp != self.totp_secret {
            self.totp_secret = totp;
            changed = true;
        }
        // 一次性密码长度仅允许 6/8/10
        let len = match self.one_time_password_len {
            6 | 8 | 10 => self.one_time_password_len,
            _ => 6,
        };
        if len != self.one_time_password_len {
            self.one_time_password_len = len;
            changed = true;
        }
        // IP 规则：去空白、去重并丢弃非法项，避免坏规则让配置难以维护
        let normalized_white: Vec<String> = normalize_ip_rules(&self.ip_whitelist)
            .into_iter()
            .filter(|r| parse_ip_rule(r).is_ok())
            .collect();
        if normalized_white != self.ip_whitelist {
            self.ip_whitelist = normalized_white;
            changed = true;
        }
        let normalized_black: Vec<String> = normalize_ip_rules(&self.ip_blacklist)
            .into_iter()
            .filter(|r| parse_ip_rule(r).is_ok())
            .collect();
        if normalized_black != self.ip_blacklist {
            self.ip_blacklist = normalized_black;
            changed = true;
        }
        // ID 白名单：去除空白项并裁剪首尾空白，非法控制字符条目直接丢弃
        let normalized_ids: Vec<String> =
            restdesk_protocol::normalize_id_whitelist(&self.id_whitelist)
                .into_iter()
                .filter(|entry| {
                    !entry
                        .chars()
                        .any(|c| c <= '\u{1f}' || ('\u{7f}'..='\u{9f}').contains(&c))
                })
                .collect();
        if normalized_ids != self.id_whitelist {
            self.id_whitelist = normalized_ids;
            changed = true;
        }
        // 解锁 PIN：修剪首尾空白；非空时至少 4 个字符、最多 64 个字符，否则清除
        let pin = self.unlock_pin.trim().to_string();
        if pin != self.unlock_pin || (!pin.is_empty() && !(4..=64).contains(&pin.chars().count())) {
            self.unlock_pin = if (4..=64).contains(&pin.chars().count()) {
                pin
            } else {
                String::new()
            };
            changed = true;
        }
        // 被控端长期签名身份：首次启动生成 32 字节随机种子并加密落盘，之后保持不变以支持主控端身份固定
        if restdesk_protocol::HostIdentity::from_secret_hex(&self.host_identity_secret).is_none() {
            self.host_identity_secret = restdesk_protocol::auth::random_hex(32);
            changed = true;
        }
        // 固定身份表仅保留合法的设备码与 32 字节公钥十六进制，避免坏数据阻断连接
        let before = self.pinned_host_identities.len();
        self.pinned_host_identities.retain(|device_id, public_hex| {
            !device_id.trim().is_empty() && restdesk_protocol::decode_hex32(public_hex).is_ok()
        });
        if self.pinned_host_identities.len() != before {
            changed = true;
        }
        // 收藏与最近连接：去掉空白项并截断到上限，避免配置文件被异常数据撑大
        let before_fav = self.favorites.len();
        self.favorites.retain(|a| !a.trim().is_empty());
        self.favorites.dedup();
        if self.favorites.len() != before_fav {
            changed = true;
        }
        if self.recent.len() > MAX_RECENT {
            self.recent.truncate(MAX_RECENT);
            changed = true;
        }
        // 远程终端持久服务映射：丢弃空地址或空服务编号并裁剪空白，避免无意义的陈旧映射
        let normalized_terminal_services: HashMap<String, String> = self
            .terminal_services
            .iter()
            .filter_map(|(addr, service_id)| {
                let addr = addr.trim();
                let service_id = service_id.trim();
                if addr.is_empty() || service_id.is_empty() {
                    None
                } else {
                    Some((addr.to_string(), service_id.to_string()))
                }
            })
            .collect();
        if normalized_terminal_services != self.terminal_services {
            self.terminal_services = normalized_terminal_services;
            changed = true;
        }
        // 端口转发映射：丢弃空设备键、非法规则与重复本地端口，主机/端口写入规范形式
        let normalized_pf: HashMap<String, Vec<PortForwardRule>> = self
            .port_forwards
            .iter()
            .filter_map(|(peer, rules)| {
                let peer = peer.trim();
                if peer.is_empty() {
                    return None;
                }
                let rules = normalize_port_forward_rules(rules.clone());
                (!rules.is_empty()).then(|| (peer.to_string(), rules))
            })
            .collect();
        if normalized_pf != self.port_forwards {
            self.port_forwards = normalized_pf;
            changed = true;
        }
        // RDP 设置：丢弃空设备键与超长字段，端口 0 恢复默认 3389，全默认项移除
        let mut normalized_rdp = HashMap::new();
        for (peer, mut settings) in self.rdp_settings.clone() {
            let peer = peer.trim();
            if peer.is_empty() {
                continue;
            }
            settings.port = if settings.port == 0 {
                DEFAULT_RDP_PORT
            } else {
                settings.port
            };
            settings.username = settings.username.trim().to_string();
            if settings.username.chars().count() > 256 || settings.password.chars().count() > 512 {
                continue;
            }
            if settings.port == DEFAULT_RDP_PORT
                && settings.username.is_empty()
                && settings.password.is_empty()
            {
                continue;
            }
            normalized_rdp.insert(peer.to_string(), settings);
        }
        if normalized_rdp != self.rdp_settings {
            self.rdp_settings = normalized_rdp;
            changed = true;
        }
        changed
    }

    /// 读取主控端按被控端地址保存的远程终端持久服务编号；未保存或为空时返回空串。
    pub fn terminal_service_id(&self, addr: &str) -> String {
        self.terminal_services
            .get(addr.trim())
            .map(|id| id.trim().to_string())
            .unwrap_or_default()
    }

    /// 保存或清理远程终端持久服务编号：空编号表示移除映射。返回配置是否变化。
    pub fn set_terminal_service(&mut self, addr: &str, service_id: &str) -> bool {
        let addr = addr.trim();
        if addr.is_empty() {
            return false;
        }
        let service_id = service_id.trim();
        if service_id.is_empty() {
            return self.terminal_services.remove(addr).is_some();
        }
        if self.terminal_services.get(addr).map(String::as_str) == Some(service_id) {
            return false;
        }
        self.terminal_services
            .insert(addr.to_string(), service_id.to_string());
        true
    }

    /// 端口转发映射的设备键：优先使用设备码，缺失时退回远端地址。
    pub fn port_forward_peer_key(device_id: &str, remote_addr: &str) -> String {
        let device_id = device_id.trim();
        if device_id.is_empty() {
            remote_addr.trim().to_string()
        } else {
            device_id.to_string()
        }
    }

    /// 读取某台设备保存的端口转发映射。
    pub fn port_forward_rules(&self, peer_key: &str) -> Vec<PortForwardRule> {
        self.port_forwards
            .get(peer_key.trim())
            .cloned()
            .unwrap_or_default()
    }

    /// 更新某台设备的端口转发映射；空列表表示移除该设备的配置。返回配置是否变化。
    pub fn set_port_forward_rules(&mut self, peer_key: &str, rules: Vec<PortForwardRule>) -> bool {
        let peer_key = peer_key.trim();
        if peer_key.is_empty() {
            return false;
        }
        let rules = normalize_port_forward_rules(rules);
        if rules.is_empty() {
            return self.port_forwards.remove(peer_key).is_some();
        }
        if self.port_forwards.get(peer_key) == Some(&rules) {
            return false;
        }
        self.port_forwards.insert(peer_key.to_string(), rules);
        true
    }

    /// 读取某台设备保存的 RDP 设置；未保存时返回默认 3389 与空凭据。
    pub fn rdp_settings(&self, peer_key: &str) -> RdpSettings {
        self.rdp_settings
            .get(peer_key.trim())
            .cloned()
            .unwrap_or_default()
    }

    /// 更新某台设备的 RDP 设置；全默认项视为移除配置。返回配置是否变化。
    pub fn set_rdp_settings(&mut self, peer_key: &str, settings: RdpSettings) -> bool {
        let peer_key = peer_key.trim();
        if peer_key.is_empty() {
            return false;
        }
        let settings = RdpSettings {
            port: if settings.port == 0 {
                DEFAULT_RDP_PORT
            } else {
                settings.port
            },
            username: settings.username.trim().to_string(),
            password: settings.password,
        };
        if settings.port == DEFAULT_RDP_PORT
            && settings.username.is_empty()
            && settings.password.is_empty()
        {
            return self.rdp_settings.remove(peer_key).is_some();
        }
        if self.rdp_settings.get(peer_key) == Some(&settings) {
            return false;
        }
        self.rdp_settings.insert(peer_key.to_string(), settings);
        true
    }

    /// 加载配置并修复不合法字段；文件不存在或发生修复时写回磁盘。
    #[cfg(test)]
    pub fn load_or_init(path: &Path, seed: &str) -> Self {
        Self::load_or_init_scoped(path, seed, SecretScope::User)
    }

    /// 按指定作用域加载并初始化配置。
    pub fn load_or_init_scoped(path: &Path, seed: &str, scope: SecretScope) -> Self {
        let existed = path.exists();
        let mut cfg = Self::load(path);
        let changed = cfg.sanitize(seed);
        if changed || !existed {
            if let Err(e) = cfg.save_scoped(path, scope) {
                log::warn!("保存配置 {} 失败: {e}", path.display());
            }
        }
        cfg
    }
}

/// 应用数据目录：`%APPDATA%\restdesk-local`（非 Windows 回退到系统临时目录）。
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("restdesk-local")
}

/// 配置文件路径。
pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

/// 日志目录。
pub fn log_dir() -> PathBuf {
    data_dir().join("logs")
}

/// 后台服务共享数据目录：`%ProgramData%\RustDeskLocal`（非 Windows 回退到数据目录）。
pub fn service_data_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("RustDeskLocal")
}

/// 后台服务共享配置文件路径。
pub fn service_config_path() -> PathBuf {
    service_data_dir().join("config.json")
}

/// 后台服务日志目录。
pub fn service_log_dir() -> PathBuf {
    service_data_dir().join("logs")
}

/// 根据当前是否已就绪后台服务配置选择配置路径与加密作用域。
///
/// 只要共享配置文件存在（安装服务时由安装程序写入），桌面端和服务 worker 就使用同一份
/// 本机作用域配置，保证设备码、密码、权限和受信任设备一致。
pub fn resolve_config_target(service_installed: bool) -> (PathBuf, SecretScope) {
    let service_path = service_config_path();
    if service_installed && service_path.exists() {
        (service_path, SecretScope::Machine)
    } else {
        (config_path(), SecretScope::User)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "restdesk-config-{tag}-{}-{nanos}.json",
            std::process::id()
        ))
    }

    #[test]
    fn 默认配置合法() {
        let c = AppConfig::default();
        assert_eq!(c.control_port, DEFAULT_CONTROL_PORT);
        assert_eq!(c.discovery_port, DEFAULT_DISCOVERY_PORT);
        assert!(c.discovery_enabled, "默认应开启局域网自动发现");
        assert_eq!(c.fps, 15);
        assert_eq!(c.quality, 70);
        assert!(c.dxgi_capture, "默认应使用 DirectX 捕获屏幕");
        assert!(c.adaptive_bitrate, "默认应启用自适应码率");
        assert_eq!(
            c.video_codec_preference,
            VideoCodecPreference::Auto,
            "默认视频编解码器偏好应为自动"
        );
        assert!(c.hardware_codec, "默认应启用硬件编解码");
        assert!(c.fixed_password.is_empty());
        assert!(!c.allow_multi_edge_toolbar_dock);
        assert!(c.enable_open_new_connections_in_tabs);
        assert!(c.confirm_closing_tabs);
        assert!(!c.allow_monitor_switch_min_toolbar);
        assert!(!c.collapse_toolbar);
        assert!(!c.remote_menubar_pinned);
        assert!(c.peer_toolbar_states.is_empty());
    }

    #[test]
    fn 新连接标签页选项默认开启且可关闭持久化() {
        // 旧配置缺少 enable_open_new_connections_in_tabs 时默认在标签页中打开
        let legacy = r#"{"device_id":"123456789","control_port":21118,"discovery_port":21117,"fps":15,"quality":70}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert!(cfg.enable_open_new_connections_in_tabs);

        let path = temp_path("open-new-connections-in-tabs");
        let mut custom = cfg.clone();
        custom.enable_open_new_connections_in_tabs = false;
        custom.save(&path).unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains("\"enable_open_new_connections_in_tabs\": false"));
        let loaded = AppConfig::load(&path);
        assert!(!loaded.enable_open_new_connections_in_tabs);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn 工具栏停靠折叠配置默认值与持久化() {
        let legacy = r#"{"device_id":"123456789","control_port":21118,"discovery_port":21117,"fps":15,"quality":70}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert!(!cfg.allow_multi_edge_toolbar_dock);
        assert!(!cfg.allow_monitor_switch_min_toolbar);
        assert!(!cfg.collapse_toolbar);
        assert!(!cfg.remote_menubar_pinned);
        assert!(cfg.peer_toolbar_states.is_empty());

        let path = temp_path("toolbar-config");
        let mut custom = cfg.clone();
        custom.allow_multi_edge_toolbar_dock = true;
        custom.allow_monitor_switch_min_toolbar = true;
        custom.collapse_toolbar = true;
        custom.remote_menubar_pinned = true;
        custom.set_peer_toolbar_state(
            "peer-a",
            PeerToolbarState {
                collapse_toolbar: Some(false),
                hide_toolbar: Some(true),
                edge: Some(ToolbarEdge::Left),
                fraction_milli: Some(275),
            },
        );
        custom.set_peer_toolbar_state(
            "peer-b",
            PeerToolbarState {
                collapse_toolbar: None,
                hide_toolbar: None,
                edge: Some(ToolbarEdge::Bottom),
                fraction_milli: Some(500),
            },
        );
        custom.save(&path).unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains("\"peer-a\""));
        assert!(disk.contains("\"hide_toolbar\": true"));
        let loaded = AppConfig::load(&path);
        assert_eq!(loaded, custom);
        let a = loaded.peer_toolbar_state("peer-a");
        assert_eq!(a.edge, Some(ToolbarEdge::Left));
        assert_eq!(a.fraction_milli, Some(275));
        assert_eq!(a.hide_toolbar, Some(true));
        let b = loaded.peer_toolbar_state("peer-b");
        assert_eq!(b.edge, Some(ToolbarEdge::Bottom));
        assert_eq!(b.hide_toolbar, None);
        assert_eq!(
            loaded.peer_toolbar_state("peer-unknown"),
            PeerToolbarState::default()
        );
        let _ = fs::remove_file(&path);

        for edge in ToolbarEdge::ALL {
            let json = serde_json::to_string(&edge).unwrap();
            let back: ToolbarEdge = serde_json::from_str(&json).unwrap();
            assert_eq!(back, edge);
            assert_eq!(json.trim_matches('"'), format!("{edge:?}").to_lowercase());
        }
        assert!(ToolbarEdge::Top.is_horizontal());
        assert!(ToolbarEdge::Bottom.is_horizontal());
        assert!(!ToolbarEdge::Left.is_horizontal());
        assert!(!ToolbarEdge::Right.is_horizontal());
    }

    #[test]
    fn 显示样式与滚动设置默认值及持久化() {
        let legacy = r#"{"device_id":"123456789","control_port":21118,"discovery_port":21117,"fps":15,"quality":70}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.view_style, RemoteViewStyle::Adaptive);
        assert_eq!(cfg.scroll_style, RemoteScrollStyle::Auto);
        assert_eq!(
            cfg.edge_scroll_edge_thickness,
            DEFAULT_EDGE_SCROLL_THICKNESS
        );
        assert!(cfg.peer_display_states.is_empty());

        let path = temp_path("display-config");
        let mut custom = cfg.clone();
        custom.view_style = RemoteViewStyle::Original;
        custom.scroll_style = RemoteScrollStyle::Edge;
        custom.edge_scroll_edge_thickness = 60;
        custom.set_peer_display_state(
            "peer-a",
            PeerDisplayState {
                view_style: Some(RemoteViewStyle::Original),
                scroll_style: Some(RemoteScrollStyle::Bar),
                edge_scroll_edge_thickness: Some(150),
                custom_scale_percent: None,
            },
        );
        custom.set_peer_display_state(
            "peer-b",
            PeerDisplayState {
                view_style: Some(RemoteViewStyle::Adaptive),
                scroll_style: None,
                edge_scroll_edge_thickness: None,
                custom_scale_percent: None,
            },
        );
        custom.set_peer_display_state(
            "peer-c",
            PeerDisplayState {
                view_style: Some(RemoteViewStyle::Custom),
                scroll_style: Some(RemoteScrollStyle::Edge),
                edge_scroll_edge_thickness: None,
                custom_scale_percent: Some(250),
            },
        );
        custom.save(&path).unwrap();
        let loaded = AppConfig::load(&path);
        assert_eq!(loaded, custom);
        assert_eq!(
            loaded.peer_display_state("peer-a").scroll_style,
            Some(RemoteScrollStyle::Bar)
        );
        assert_eq!(
            loaded
                .peer_display_state("peer-a")
                .edge_scroll_edge_thickness,
            Some(150)
        );
        assert_eq!(
            loaded.peer_display_state("peer-b").view_style,
            Some(RemoteViewStyle::Adaptive)
        );
        assert_eq!(loaded.peer_display_state("peer-b").scroll_style, None);
        assert_eq!(
            loaded.peer_display_state("peer-c").view_style,
            Some(RemoteViewStyle::Custom)
        );
        assert_eq!(
            loaded.peer_display_state("peer-c").custom_scale_percent,
            Some(250)
        );
        assert_eq!(
            loaded.peer_display_state("peer-unknown"),
            PeerDisplayState::default()
        );
        let _ = fs::remove_file(&path);

        for style in RemoteViewStyle::ALL {
            let json = serde_json::to_string(&style).unwrap();
            let back: RemoteViewStyle = serde_json::from_str(&json).unwrap();
            assert_eq!(back, style);
        }
        for style in RemoteScrollStyle::ALL {
            let json = serde_json::to_string(&style).unwrap();
            let back: RemoteScrollStyle = serde_json::from_str(&json).unwrap();
            assert_eq!(back, style);
        }
        assert_eq!(
            serde_json::to_string(&RemoteViewStyle::Original).unwrap(),
            "\"original\""
        );
        assert_eq!(
            serde_json::to_string(&RemoteViewStyle::Adaptive).unwrap(),
            "\"adaptive\""
        );
        assert_eq!(
            serde_json::to_string(&RemoteViewStyle::Custom).unwrap(),
            "\"custom\""
        );
        assert_eq!(
            RemoteViewStyle::DEFAULT_OPTIONS,
            [RemoteViewStyle::Adaptive, RemoteViewStyle::Original]
        );
        let mut bad = AppConfig::default();
        bad.view_style = RemoteViewStyle::Custom;
        bad.set_peer_display_state(
            "peer-x",
            PeerDisplayState {
                custom_scale_percent: Some(2),
                ..PeerDisplayState::default()
            },
        );
        bad.set_peer_display_state(
            "peer-y",
            PeerDisplayState {
                custom_scale_percent: Some(5000),
                ..PeerDisplayState::default()
            },
        );
        assert!(bad.sanitize("seed"));
        assert_eq!(bad.view_style, RemoteViewStyle::Adaptive);
        assert_eq!(
            bad.peer_display_state("peer-x").custom_scale_percent,
            Some(5)
        );
        assert_eq!(
            bad.peer_display_state("peer-y").custom_scale_percent,
            Some(1000)
        );
        assert_eq!(
            serde_json::to_string(&RemoteScrollStyle::Auto).unwrap(),
            "\"auto\""
        );
        assert_eq!(
            serde_json::to_string(&RemoteScrollStyle::Bar).unwrap(),
            "\"bar\""
        );
        assert_eq!(
            serde_json::to_string(&RemoteScrollStyle::Edge).unwrap(),
            "\"edge\""
        );
    }

    #[test]
    fn 视频编解码偏好与硬件开关默认值及持久化() {
        // 旧版配置缺少新增字段时应使用默认值
        let legacy = r#"{"device_id":"123456789","control_port":21118,"discovery_port":21117,"fps":15,"quality":70}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.video_codec_preference, VideoCodecPreference::Auto);
        assert!(cfg.hardware_codec);

        let path = temp_path("video-codec");
        let mut custom = cfg.clone();
        custom.video_codec_preference = VideoCodecPreference::Hevc;
        custom.hardware_codec = false;
        custom.save(&path).unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(
            disk.contains("\"video_codec_preference\": \"h265\""),
            "偏好应使用与 RustDesk 一致的 h265 序列化值"
        );
        let loaded = AppConfig::load(&path);
        assert_eq!(loaded.video_codec_preference, VideoCodecPreference::Hevc);
        assert!(!loaded.hardware_codec);
        let _ = fs::remove_file(&path);

        // 全部偏好值均可序列化/反序列化往返
        for pref in VideoCodecPreference::ALL {
            let json = serde_json::to_string(&pref).unwrap();
            let back: VideoCodecPreference = serde_json::from_str(&json).unwrap();
            assert_eq!(back, pref, "偏好 {pref:?} 往返应保持一致");
        }
    }

    #[test]
    fn 旧版配置缺少_dxgi_开关时默认开启且关闭状态可持久化() {
        // 模拟旧版 config.json（没有 dxgi_capture 字段）
        let legacy = r#"{"device_id":"123456789","control_port":21118,"discovery_port":21117,"fps":15,"quality":70}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert!(cfg.dxgi_capture);
        assert!(
            cfg.adaptive_bitrate,
            "旧版配置缺少 adaptive_bitrate 时默认开启"
        );

        let path = temp_path("dxgi-toggle");
        let mut off = cfg.clone();
        off.dxgi_capture = false;
        off.save(&path).unwrap();
        let loaded = AppConfig::load(&path);
        assert!(!loaded.dxgi_capture);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn 旧版配置缺少自动发现开关时默认开启且关闭状态可持久化() {
        // 模拟旧版 config.json（没有 discovery_enabled 字段）
        let legacy = r#"{"device_id":"123456789","control_port":21118,"discovery_port":21117,"fixed_password":"","fps":15,"quality":70}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert!(cfg.discovery_enabled);
        assert!(cfg.enable_trusted_devices);

        let path = temp_path("discovery-toggle");
        let mut off = cfg.clone();
        off.discovery_enabled = false;
        off.save(&path).unwrap();
        let loaded = AppConfig::load(&path);
        assert!(!loaded.discovery_enabled);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn 保存与加载往返() {
        let path = temp_path("roundtrip");
        let mut cfg = AppConfig::default();
        cfg.device_id = "123456789".into();
        cfg.control_port = 21119;
        cfg.discovery_port = 21120;
        cfg.fixed_password = "abcd1234".into();
        cfg.fps = 24;
        cfg.quality = 85;
        cfg.one_time_password_len = 8;
        cfg.verification_method = VerificationMethod::Permanent;
        cfg.approval_mode = ApprovalMode::Both;
        cfg.host_permissions
            .set(restdesk_protocol::PermissionKind::Clipboard, false);
        cfg.ip_whitelist = vec!["192.168.1.0/24".into()];
        cfg.ip_blacklist = vec!["192.168.1.99".into()];
        cfg.id_whitelist = vec!["123456789".into(), "987654*".into()];
        cfg.audio_input = " 麦克风 (测试设备) ".into();
        cfg.auto_record_outgoing = true;
        cfg.enable_trusted_devices = false;
        cfg.unlock_pin = "246810".into();
        cfg.auto_record_incoming = true;
        cfg.recording_dir = r"D:\Recordings\RustDeskLocal".into();
        cfg.save(&path).unwrap();
        // 落盘文件不得出现明文永久密码
        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("abcd1234"), "配置文件不应包含明文密码");
        assert!(!disk.contains("246810"), "配置文件不应包含明文解锁 PIN");
        assert!(disk.contains("fixed_password_protected"));
        assert!(disk.contains("unlock_pin_protected"));
        let loaded = AppConfig::load(&path);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn 受信任设备与令牌可持久化且令牌加密落盘() {
        let path = temp_path("trusted-devices");
        let mut cfg = AppConfig::default();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        cfg.trusted_clients = vec![TrustedClient {
            device_id: "111222333".into(),
            name: "主控端".into(),
            token_hash: "hash".into(),
            expires_at: now + 3600,
        }];
        cfg.trust_tokens.insert(
            "880012".into(),
            TrustGrant {
                token: "secret-token-value".into(),
                expires_at: now + 3600,
            },
        );
        cfg.save(&path).unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains("secret-token-value"), "令牌不应明文落盘");
        assert!(disk.contains("trusted_clients"));
        assert!(disk.contains("trust_tokens_protected"));
        let loaded = AppConfig::load(&path);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn 旧版明文永久密码字段不再被读取() {
        let path = temp_path("legacy-password");
        fs::write(
            &path,
            r#"{"device_id":"123456789","fixed_password":"legacy123","fps":15,"quality":70}"#,
        )
        .unwrap();
        let loaded = AppConfig::load(&path);
        assert!(loaded.fixed_password.is_empty());

        // 旧版受保护编码也不再接受
        let legacy_protected = temp_path("legacy-protected");
        fs::write(
            &legacy_protected,
            r#"{"device_id":"123456789","fixed_password_protected":"plain:6c6567616379313233","fps":15,"quality":70}"#,
        )
        .unwrap();
        assert!(AppConfig::load(&legacy_protected).fixed_password.is_empty());
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&legacy_protected);
    }

    #[test]
    fn 文件不存在或损坏时回退默认值() {
        let missing = temp_path("missing");
        assert_eq!(AppConfig::load(&missing), AppConfig::default());

        let broken = temp_path("broken");
        fs::write(&broken, "{ this is not json").unwrap();
        assert_eq!(AppConfig::load(&broken), AppConfig::default());
        let _ = fs::remove_file(&broken);
    }

    #[test]
    fn 修正非法字段并派生设备码() {
        let mut cfg = AppConfig {
            device_id: "bad".into(),
            control_port: 0,
            discovery_port: 0,
            fixed_password: "ab".into(),
            fps: 0,
            quality: 255,
            ..Default::default()
        };
        let changed = cfg.sanitize("HOST|seed");
        assert!(changed);
        assert_eq!(cfg.device_id, device::generate_device_id("HOST|seed"));
        assert!(device::normalize_device_id(&cfg.device_id).is_ok());
        assert_eq!(cfg.control_port, DEFAULT_CONTROL_PORT);
        assert_eq!(cfg.discovery_port, DEFAULT_DISCOVERY_PORT);
        assert_eq!(cfg.fps, 1);
        assert_eq!(cfg.quality, 95);
        assert!(cfg.fixed_password.is_empty());

        // 已合法的配置不需要修改
        let mut ok = AppConfig::default();
        ok.device_id = "123456789".into();
        // 首次规范化会生成被控端长期身份私钥，再次规范化应稳定返回 false
        let _ = ok.sanitize("seed");
        assert!(!ok.sanitize("seed"));
    }

    #[test]
    fn 固定密码去除首尾空白并校验长度() {
        let mut cfg = AppConfig {
            fixed_password: "12345".into(),
            ..Default::default()
        };
        // 永久密码最短 6 位，5 位会被清空
        assert!(cfg.sanitize("seed"));
        assert!(cfg.fixed_password.is_empty());

        let mut cfg = AppConfig {
            fixed_password: "  secret123  ".into(),
            ..Default::default()
        };
        assert!(cfg.sanitize("seed"));
        assert_eq!(cfg.fixed_password, "secret123");

        let mut cfg = AppConfig {
            fixed_password: "x".repeat(65),
            ..Default::default()
        };
        assert!(cfg.sanitize("seed"));
        assert!(cfg.fixed_password.is_empty());
    }

    #[test]
    fn 新增审批权限与_ip_规则字段规范化() {
        let mut cfg = AppConfig {
            one_time_password_len: 7,
            ip_whitelist: vec![
                " 192.168.1.0/24 ".into(),
                "192.168.1.0/24".into(),
                "bad-rule".into(),
                "".into(),
            ],
            ip_blacklist: vec!["10.0.0.5".into(), "not-an-ip".into()],
            ..Default::default()
        };
        assert!(cfg.sanitize("seed"));
        assert_eq!(cfg.one_time_password_len, 6);
        assert_eq!(cfg.ip_whitelist, vec!["192.168.1.0/24"]);
        assert_eq!(cfg.ip_blacklist, vec!["10.0.0.5"]);
        assert_eq!(cfg.approval_mode, ApprovalMode::Password);
        assert_eq!(cfg.verification_method, VerificationMethod::Both);
        assert_eq!(cfg.host_permissions, Permissions::all());
        // 合法值保持不变
        let mut ok = AppConfig {
            device_id: "123456789".into(),
            one_time_password_len: 10,
            ip_whitelist: vec!["192.168.2.*".into()],
            ..Default::default()
        };
        // 首次规范化会生成被控端长期身份私钥，再次规范化应稳定返回 false
        let _ = ok.sanitize("seed");
        assert!(!ok.sanitize("seed"));
        assert_eq!(ok.one_time_password_len, 10);
    }

    #[test]
    fn 首次加载自动创建设备码并落盘() {
        let path = temp_path("init");
        let cfg = AppConfig::load_or_init(&path, "MY-PC|abc");
        assert_eq!(cfg.device_id, device::generate_device_id("MY-PC|abc"));
        assert!(path.exists());
        // 再次加载得到相同的设备码
        let again = AppConfig::load_or_init(&path, "OTHER-SEED");
        assert_eq!(again.device_id, cfg.device_id);
        // 空种子时仍能生成合法设备码
        let path2 = temp_path("init-empty");
        let c2 = AppConfig::load_or_init(&path2, "");
        assert!(device::normalize_device_id(&c2.device_id).is_ok());
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&path2);
    }

    #[test]
    fn 旧配置缺少新增字段时使用安全默认值() {
        let legacy = r#"{"device_id":"123456789","control_port":21118,"discovery_port":21117,"fixed_password":"","fps":15,"quality":70}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.encryption_mode, EncryptionMode::Preferred);
        assert!(!cfg.privacy_lock_input);
        assert!(!cfg.displays_as_individual_windows);
        assert!(!cfg.allow_monitor_switch_main_toolbar);
        assert!(cfg.minimize_to_tray);
        assert!(!cfg.start_minimized);
        assert!(cfg.favorites.is_empty());
        assert!(cfg.recent.is_empty());
        // 新增的审批/权限/IP 规则字段使用安全默认值
        assert_eq!(cfg.one_time_password_len, 6);
        assert!(!cfg.allow_numeric_one_time_password);
        assert_eq!(cfg.verification_method, VerificationMethod::Both);
        assert_eq!(cfg.approval_mode, ApprovalMode::Password);
        assert_eq!(cfg.host_permissions, Permissions::all());
        assert!(cfg.ip_whitelist.is_empty());
        assert!(cfg.ip_blacklist.is_empty());
        // 新增的音频输入与自动录制字段使用安全默认值
        assert!(cfg.audio_input.is_empty());
        assert!(!cfg.auto_record_outgoing);
        assert!(!cfg.auto_record_incoming);
        assert!(!cfg.remove_wallpaper_incoming);
        assert!(!cfg.auto_disconnect);
        assert_eq!(cfg.auto_disconnect_timeout_minutes, 10);
        assert!(!cfg.only_allow_conn_window_open);
        assert!(cfg.confirm_closing_tabs);
        assert_eq!(
            cfg.terminal_clipboard_write,
            TerminalClipboardWritePermission::Unconfigured
        );
        assert!(!cfg.sync_clipboard_between_sessions);
        assert!(cfg.recording_dir.is_empty());
        assert!(cfg.service_recording_dir.is_empty());
    }

    #[test]
    fn 服务录像目录仅接受绝对路径且空值回退默认目录() {
        let mut cfg = AppConfig {
            device_id: "123456789".into(),
            service_recording_dir: r"  D:\SvcRec  ".into(),
            ..Default::default()
        };
        assert!(cfg.sanitize("seed"));
        assert_eq!(cfg.service_recording_dir, r"D:\SvcRec");
        assert_eq!(
            cfg.service_recording_directory(),
            PathBuf::from(r"D:\SvcRec")
        );
        assert!(!cfg.sanitize("seed"));

        // 空值与相对路径均回退默认服务目录
        for invalid in ["   ", "recordings", r#""D:\SvcRec""#] {
            cfg.service_recording_dir = invalid.into();
            assert_eq!(
                cfg.service_recording_directory(),
                restdesk_platform::system::service_recording_dir()
            );
        }
    }

    #[test]
    fn 录像目录裁剪空白且空值回退默认目录() {
        let mut cfg = AppConfig {
            device_id: "123456789".into(),
            recording_dir: r"  D:\Rec  ".into(),
            ..Default::default()
        };
        assert!(cfg.sanitize("seed"));
        assert_eq!(cfg.recording_dir, r"D:\Rec");
        assert_eq!(cfg.recording_directory(), PathBuf::from(r"D:\Rec"));
        assert!(!cfg.sanitize("seed"));

        cfg.recording_dir = "   ".into();
        assert!(cfg.sanitize("seed"));
        assert!(cfg.recording_dir.is_empty());
        assert_eq!(
            cfg.recording_directory(),
            restdesk_platform::system::default_recording_dir()
        );
        // 相对路径按原样保留（与 RustDesk 用户目录选项一致）
        cfg.recording_dir = "records".into();
        assert!(!cfg.sanitize("seed"));
        assert_eq!(cfg.recording_directory(), PathBuf::from("records"));
    }

    #[test]
    fn 音频输入设备名保留原样且超长时清空() {
        let mut cfg = AppConfig {
            device_id: "123456789".into(),
            audio_input: " 麦克风 (USB) ".into(),
            ..Default::default()
        };
        // 设备名需与系统枚举结果精确匹配，不能被裁剪
        let _ = cfg.sanitize("seed");
        assert!(!cfg.sanitize("seed"));
        assert_eq!(cfg.audio_input, " 麦克风 (USB) ");

        let mut cfg = AppConfig {
            device_id: "123456789".into(),
            audio_input: "麦".repeat(257),
            ..Default::default()
        };
        assert!(cfg.sanitize("seed"));
        assert!(cfg.audio_input.is_empty());
    }

    #[test]
    fn 最近连接去重且最近在前并限制条数() {
        let mut cfg = AppConfig::default();
        for i in 0..(MAX_RECENT + 3) {
            cfg.record_recent(&format!("192.168.1.{}:21118", i + 1), "PC", i as u64);
        }
        assert_eq!(cfg.recent.len(), MAX_RECENT);
        assert_eq!(
            cfg.recent[0].addr,
            format!("192.168.1.{}:21118", MAX_RECENT + 3)
        );
        // 重复地址去重并移到最前
        cfg.record_recent("192.168.1.5:21118", "NEW", 999);
        assert_eq!(cfg.recent[0].hostname, "NEW");
        assert_eq!(
            cfg.recent
                .iter()
                .filter(|r| r.addr == "192.168.1.5:21118")
                .count(),
            1
        );
        // 空地址忽略
        let n = cfg.recent.len();
        cfg.record_recent("  ", "x", 1);
        assert_eq!(cfg.recent.len(), n);
    }

    #[test]
    fn 收藏地址可切换与查询() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.is_favorite("192.168.1.20:21118"));
        assert!(cfg.toggle_favorite("192.168.1.20:21118"));
        assert!(cfg.is_favorite("192.168.1.20:21118"));
        assert!(!cfg.toggle_favorite("192.168.1.20:21118"));
        assert!(!cfg.is_favorite("192.168.1.20:21118"));
        assert!(!cfg.toggle_favorite(""));
    }

    #[test]
    fn 数据目录位于_restdesk_local_下() {
        let p = config_path();
        assert!(
            p.ends_with("restdesk-local/config.json") || p.ends_with("restdesk-local\\config.json")
        );
        assert!(log_dir().ends_with("logs"));
        assert!(
            service_config_path().ends_with("RustDeskLocal\\config.json")
                || service_config_path().ends_with("RustDeskLocal/config.json")
        );
    }

    #[test]
    fn 共享配置保存跨平台密文并可读取() {
        let path = temp_path("machine-scope");
        let key_path = secret_key_path(&path);
        let mut cfg = AppConfig::default();
        cfg.device_id = "123456789".into();
        cfg.fixed_password = "ServicePass-123".into();
        cfg.totp_secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ".into();
        cfg.save_scoped(&path, SecretScope::Machine).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("ServicePass-123"));
        assert!(raw.contains("aeadv1:"), "新配置应使用跨平台密文");
        assert!(key_path.exists(), "保存密文时应生成同名密钥文件");
        let loaded = AppConfig::load_scoped(&path, SecretScope::Machine);
        assert_eq!(loaded.fixed_password, "ServicePass-123");
        assert_eq!(loaded.totp_secret, cfg.totp_secret);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&key_path);
    }

    #[test]
    fn 被控端身份私钥与固定身份表加密持久化并过滤坏项() {
        let path = temp_path("host-identity");
        let key_path = secret_key_path(&path);
        let mut cfg = AppConfig::default();
        cfg.device_id = "123456789".into();
        let valid_pub = "ab".repeat(32);
        cfg.pinned_host_identities
            .insert("123456789".into(), valid_pub.clone());
        cfg.pinned_host_identities
            .insert("bad".into(), "not-a-public-key".into());
        cfg.pinned_host_identities
            .insert("".into(), "cd".repeat(32));
        cfg.sanitize("seed");
        assert!(
            restdesk_protocol::HostIdentity::from_secret_hex(&cfg.host_identity_secret).is_some(),
            "sanitize 应生成合法身份私钥"
        );
        assert_eq!(cfg.pinned_host_identities.len(), 1);
        assert_eq!(
            cfg.pinned_host_identities.get("123456789"),
            Some(&valid_pub)
        );
        let secret_hex = cfg.host_identity_secret.clone();
        cfg.save_scoped(&path, SecretScope::Machine).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(&secret_hex), "持久化配置不得包含明文身份私钥");
        let loaded = AppConfig::load_scoped(&path, SecretScope::Machine);
        assert_eq!(loaded.host_identity_secret, secret_hex);
        assert_eq!(
            loaded.pinned_host_identities.get("123456789"),
            Some(&valid_pub)
        );
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&key_path);
    }

    #[test]
    fn 端口转发映射按设备持久化并重连读取() {
        let path = temp_path("port-forwards");
        let mut cfg = AppConfig::default();
        cfg.device_id = "123456789".into();
        let rules = vec![
            PortForwardRule {
                local_port: 13389,
                remote_host: "localhost".into(),
                remote_port: 3389,
            },
            PortForwardRule {
                local_port: 18080,
                remote_host: "::1".into(),
                remote_port: 8080,
            },
        ];
        assert!(cfg.set_port_forward_rules(" 987654321 ", rules.clone()));
        assert!(!cfg.set_port_forward_rules("987654321", rules.clone()));
        cfg.save(&path).unwrap();
        let loaded = AppConfig::load(&path);
        assert_eq!(loaded.port_forward_rules("987654321"), rules);
        assert_eq!(
            loaded.port_forward_rules("987654321")[1].target(),
            "[::1]:8080"
        );
        assert!(loaded.port_forward_rules("missing").is_empty());

        let mut loaded = loaded;
        assert!(loaded.set_port_forward_rules("987654321", Vec::new()));
        assert!(loaded.port_forward_rules("987654321").is_empty());
        assert!(!loaded.set_port_forward_rules("987654321", Vec::new()));
        assert!(!loaded.set_port_forward_rules("  ", rules));
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(secret_key_path(&path));
    }

    #[test]
    fn 远程终端服务映射支持保存清理与规范化() {
        let path = temp_path("terminal-services");
        let mut cfg = AppConfig {
            device_id: "123456789".into(),
            ..Default::default()
        };
        assert!(cfg.terminal_service_id("192.168.1.5:21118").is_empty());
        assert!(cfg.set_terminal_service(" 192.168.1.5:21118 ", " ts_abc "));
        assert!(!cfg.set_terminal_service("192.168.1.5:21118", "ts_abc"));
        assert_eq!(cfg.terminal_service_id("192.168.1.5:21118"), "ts_abc");

        cfg.save(&path).unwrap();
        let mut loaded = AppConfig::load(&path);
        assert_eq!(loaded.terminal_service_id("192.168.1.5:21118"), "ts_abc");
        // 清空编号即移除映射，用于关闭“断线后保留终端会话”后不再恢复旧 shell
        assert!(loaded.set_terminal_service("192.168.1.5:21118", ""));
        assert!(!loaded.set_terminal_service("192.168.1.5:21118", ""));
        assert!(loaded.terminal_service_id("192.168.1.5:21118").is_empty());
        assert!(!loaded.set_terminal_service("   ", "ts_x"));

        // sanitize 丢弃空白项并裁剪合法项
        loaded
            .terminal_services
            .insert("   ".into(), "ts_empty_key".into());
        loaded
            .terminal_services
            .insert("10.0.0.2:21118".into(), "  ".into());
        loaded
            .terminal_services
            .insert(" 10.0.0.3:21118 ".into(), " ts_trim ".into());
        assert!(loaded.sanitize("seed"));
        assert_eq!(loaded.terminal_services.len(), 1);
        assert_eq!(loaded.terminal_service_id("10.0.0.3:21118"), "ts_trim");
        assert!(!loaded.sanitize("seed"), "规范化后再次 sanitize 应稳定");
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(secret_key_path(&path));
    }

    #[test]
    fn 端口转发映射规范化过滤坏项并去重本地端口() {
        let mut cfg = AppConfig {
            device_id: "123456789".into(),
            ..Default::default()
        };
        cfg.port_forwards.insert(
            " 987654321 ".into(),
            vec![
                PortForwardRule {
                    local_port: 0,
                    remote_host: "localhost".into(),
                    remote_port: 3389,
                },
                PortForwardRule {
                    local_port: 13389,
                    remote_host: " localhost ".into(),
                    remote_port: 3389,
                },
                PortForwardRule {
                    local_port: 13389,
                    remote_host: "192.168.1.5".into(),
                    remote_port: 22,
                },
                PortForwardRule {
                    local_port: 18080,
                    remote_host: "bad host".into(),
                    remote_port: 80,
                },
                PortForwardRule {
                    local_port: 18081,
                    remote_host: "localhost".into(),
                    remote_port: 0,
                },
                PortForwardRule {
                    local_port: 18082,
                    remote_host: "[::1]".into(),
                    remote_port: 8080,
                },
            ],
        );
        cfg.port_forwards.insert("   ".into(), Vec::new());
        assert!(cfg.sanitize("seed"));
        let rules = cfg.port_forward_rules("987654321");
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].local_port, 13389);
        assert_eq!(rules[0].remote_host, "localhost");
        assert_eq!(rules[0].remote_port, 3389);
        assert_eq!(rules[1].target(), "[::1]:8080");
        assert!(!cfg.sanitize("seed"), "规范化后再次 sanitize 应稳定");
        assert_eq!(
            AppConfig::port_forward_peer_key(" 123456789 ", "192.168.1.5:21118"),
            "123456789"
        );
        assert_eq!(
            AppConfig::port_forward_peer_key("", " 192.168.1.5:21118 "),
            "192.168.1.5:21118"
        );
    }

    #[test]
    fn rdp设置持久化时密码加密且加载可还原() {
        let path = temp_path("rdp_settings");
        let mut cfg = AppConfig {
            device_id: "123456789".into(),
            ..Default::default()
        };
        cfg.set_rdp_settings(
            "192.168.1.5:21118",
            RdpSettings {
                port: 13389,
                username: "administrator".into(),
                password: "Rdp-Secret-123".into(),
            },
        );
        cfg.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("Rdp-Secret-123"), "RDP 密码不应明文落盘");
        assert!(text.contains("rdp_passwords_protected"));
        let loaded = AppConfig::load(&path);
        let settings = loaded.rdp_settings("192.168.1.5:21118");
        assert_eq!(settings.port, 13389);
        assert_eq!(settings.username, "administrator");
        assert_eq!(settings.password, "Rdp-Secret-123");
        // 默认项移除配置
        let mut loaded = loaded;
        assert!(loaded.set_rdp_settings(
            "192.168.1.5:21118",
            RdpSettings {
                port: DEFAULT_RDP_PORT,
                username: String::new(),
                password: String::new(),
            }
        ));
        assert!(!loaded.rdp_settings.contains_key("192.168.1.5:21118"));
        // 端口 0 恢复默认、空键丢弃
        loaded.rdp_settings.insert(
            " 10.0.0.2:21118 ".into(),
            RdpSettings {
                port: 0,
                username: "  user  ".into(),
                password: String::new(),
            },
        );
        loaded
            .rdp_settings
            .insert("   ".into(), RdpSettings::default());
        assert!(loaded.sanitize("seed"));
        let normalized = loaded.rdp_settings("10.0.0.2:21118");
        assert_eq!(normalized.port, DEFAULT_RDP_PORT);
        assert_eq!(normalized.username, "user");
        assert!(!loaded.sanitize("seed"), "规范化后再次 sanitize 应稳定");
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(secret_key_path(&path));
    }
}
