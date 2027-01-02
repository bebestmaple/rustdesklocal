//! 被控端服务：端口监听、会话占位、访问密码、认证失败限速与对外状态。

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use restdesk_platform::system::{default_receive_dir, default_recording_dir};
use restdesk_platform::{
    AudioCapture, ClipboardAccess, CompositeScreenSource, CursorSnapshot, InputSink, PlatformError,
    PrivacyShield, ScreenCaptureOptions, ScreenSource, WhiteboardHandle, create_camera_source,
    create_clipboard, create_input_sink, create_privacy_shield, create_screen_source,
    create_screen_source_for, create_screen_source_for_with_options,
    create_screen_source_with_options, create_whiteboard, list_cameras, list_displays,
};
use restdesk_protocol::auth::{constant_time_eq, sha256_hex, verify_hmac};
use restdesk_protocol::{
    ApprovalMode, AuthFail, ChatMsg, DisplayInfo, EncryptionMode, PermissionKind, Permissions,
    SystemActionKind, TrustedClient, VerificationMethod, id_whitelist_allows, is_ip_allowed,
    normalize_id_whitelist,
};

use crate::session::handle_connection;
use crate::switch::{SWITCH_UUID_TTL, SwitchOutboundRequest, SwitchRegistry};

/// 默认推流帧率。
pub const DEFAULT_FPS: u8 = 15;
/// 默认 JPEG 质量。
pub const DEFAULT_QUALITY: u8 = 70;

/// 同一 IP 连续认证失败多少次后触发临时锁定。
pub const MAX_AUTH_FAILURES: u32 = 5;
/// 触发限速后的锁定时长。
pub const AUTH_LOCK_DURATION: Duration = Duration::from_secs(60);
/// 超过该时间没有新的失败，失败计数自动清零。
pub const AUTH_FAILURE_WINDOW: Duration = Duration::from_secs(120);

/// ID 白名单拒绝尝试的统计衰减时长（参照 RustDesk `ID_WHITELIST_FAILURE_DECAY_MINUTES = 10`）。
pub const ID_WHITELIST_FAILURE_DECAY: Duration = Duration::from_secs(10 * 60);
/// 同一分钟内被 ID 白名单拒绝超过该次数后暂缓处理（参照 RustDesk `> 6`）。
pub const MAX_ID_WHITELIST_FAILURES_PER_MINUTE: u32 = 6;
/// 衰减窗口内被 ID 白名单拒绝超过该次数后按次数过多拒绝（参照 RustDesk `> 30`）。
pub const MAX_ID_WHITELIST_FAILURES_TOTAL: u32 = 30;

/// 默认自动断开不活跃会话的超时分钟数（参照 RustDesk `auto-disconnect-timeout` 缺省 10）。
pub const DEFAULT_AUTO_DISCONNECT_TIMEOUT_MINUTES: u64 = 10;

/// 规范化自动断开超时分钟数：0 按默认 10 分钟处理（参照 RustDesk）。
pub fn normalize_auto_disconnect_timeout(minutes: u64) -> u64 {
    if minutes == 0 {
        DEFAULT_AUTO_DISCONNECT_TIMEOUT_MINUTES
    } else {
        minutes
    }
}

/// 当前 Unix 秒时间戳（用于受信任设备过期判断）。
fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 被控端平台能力后端（生产环境为 [`SystemBackend`]，测试可注入替身）。
pub trait HostBackend: Send + Sync {
    /// 为一次会话创建屏幕采集源（采集源与线程绑定，每个会话新建一个）。
    fn create_screen(&self) -> Result<Box<dyn ScreenSource>, PlatformError>;
    /// 按采集选项创建屏幕采集源（默认忽略选项，由具体后端覆盖）。
    fn create_screen_with_options(
        &self,
        options: ScreenCaptureOptions,
    ) -> Result<Box<dyn ScreenSource>, PlatformError> {
        let _ = options;
        self.create_screen()
    }
    /// 为一次会话创建键鼠输入执行器。
    fn create_input(&self) -> Box<dyn InputSink>;
    /// 为一次会话创建剪贴板访问器。
    fn create_clipboard(&self) -> Box<dyn ClipboardAccess>;
    /// 为一次会话创建隐私屏遮罩控制器。
    fn create_privacy(&self) -> Box<dyn PrivacyShield>;
    /// 为一次会话创建「显示我的光标」白板覆盖层（测试替身可注入记录型实现）。
    fn create_whiteboard(&self) -> Result<WhiteboardHandle, PlatformError> {
        create_whiteboard()
    }
    /// 采集当前鼠标光标快照（位置、可见性与形状），用于远端光标同步。
    ///
    /// 默认返回 `None`（不发送光标帧）；真实系统后端与测试替身覆盖。
    fn cursor_snapshot(&self) -> Option<CursorSnapshot> {
        None
    }
    /// 枚举全部显示器（返回空列表时由会话层回退为单显示器）。
    fn list_displays(&self) -> Vec<DisplayInfo> {
        Vec::new()
    }
    /// 返回当前前台窗口矩形中心点（虚拟桌面坐标），用于“跟随远端窗口焦点”。
    fn focused_window_center(&self) -> Option<(i32, i32)> {
        None
    }
    /// 为一次会话按序号创建显示器采集源（默认回退到主显示器）。
    fn create_screen_for(&self, index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
        let _ = index;
        self.create_screen()
    }
    /// 是否支持查看摄像头（参照 RustDesk View Camera）。
    fn supports_camera(&self) -> bool {
        false
    }
    /// 枚举本机摄像头（以显示器结构承载序号、名称与分辨率）。
    fn list_cameras(&self) -> Vec<DisplayInfo> {
        Vec::new()
    }
    /// 按序号创建摄像头采集源。
    fn create_camera(&self, index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
        let _ = index;
        Err(PlatformError::Unsupported("摄像头采集"))
    }
    /// 按采集选项与显示器序号创建采集源（默认忽略选项）。
    fn create_screen_for_with_options(
        &self,
        index: u32,
        options: ScreenCaptureOptions,
    ) -> Result<Box<dyn ScreenSource>, PlatformError> {
        let _ = options;
        self.create_screen_for(index)
    }
    /// 执行远程系统快捷动作（Ctrl+Alt+Del / 锁定 / 重启）。
    ///
    /// 默认实现直接返回“不支持”，由后台服务 worker 或测试替身覆盖。
    fn perform_system_action(&self, action: SystemActionKind) -> Result<(), String> {
        let _ = action;
        Err("被控端未启用系统快捷动作".to_string())
    }

    /// 阻止或恢复被控端本机用户输入（参照 RustDesk `enable-block-input` / `block-input`）。
    fn set_block_input(&self, enabled: bool) -> Result<(), String> {
        let _ = enabled;
        Err("当前平台不支持阻止用户输入".to_string())
    }

    /// 是否支持传入会话期间移除桌面壁纸（参照 RustDesk `allow-remove-wallpaper`）。
    fn supports_remove_wallpaper(&self) -> bool {
        false
    }

    /// 移除当前桌面壁纸（传入会话授权后调用，参照 RustDesk `WallPaperRemover::new`）。
    fn remove_wallpaper(&self) -> Result<(), String> {
        Err("当前平台不支持移除桌面壁纸".to_string())
    }

    /// 恢复被移除的桌面壁纸（桌面会话结束时调用，参照 RustDesk `WallPaperRemover::drop`）。
    fn restore_wallpaper(&self) -> Result<(), String> {
        Ok(())
    }

    /// 当前是否运行在后台服务模式（`allow-only-conn-window-open` 仅在服务模式生效）。
    fn is_service_process(&self) -> bool {
        false
    }

    /// 同一桌面会话中是否检测到主界面窗口（参照 RustDesk `check_process`）。
    fn main_window_open(&self) -> bool {
        true
    }

    /// 是否支持远程切换虚拟显示器（参照 RustDesk `platform_additions.idd_impl`：
    /// 仅 Windows 后台服务模式上报，本地直连模式默认不支持）。
    fn supports_virtual_display(&self) -> bool {
        false
    }

    /// 当前活动的虚拟显示器数量（供登录回复与操作回执上报）。
    fn virtual_display_count(&self) -> u32 {
        0
    }

    /// 切换虚拟显示器（参照 RustDesk `ToggleVirtualDisplay`）：
    /// `display=-1` 表示拔出全部；`on=true` 增加一块；`on=false` 移除一块。
    /// 返回操作后的活动虚拟显示器数量。
    fn toggle_virtual_display(&self, display: i32, on: bool) -> Result<u32, String> {
        let _ = (display, on);
        Err("当前平台不支持虚拟显示器".to_string())
    }

    /// 会话结束时复位全部虚拟显示器（参照 RustDesk 远程连接全部关闭时 `reset_all()`）。
    fn reset_virtual_displays(&self) -> Result<(), String> {
        Ok(())
    }

    /// 枚举可共享的 Windows 登录会话（参照 RustDesk `get_available_sessions`；
    /// 仅后台服务模式返回非空，本地直连返回空表示不启用 RDP 会话共享）。
    fn list_windows_sessions(&self) -> Vec<restdesk_protocol::WindowsSession> {
        Vec::new()
    }

    /// 当前 worker 所在的 Windows 会话 ID（0 表示未知）。
    fn current_windows_session_id(&self) -> u32 {
        0
    }

    /// 请求后台服务把被控端 worker 切换到指定 Windows 登录会话
    /// （参照 RustDesk `ipc::connect_to_user_session`）。
    fn switch_windows_session(&self, sid: u32) -> Result<(), String> {
        let _ = sid;
        Err("当前模式不支持切换 Windows 登录会话".to_string())
    }

    /// 是否支持系统音频采集（Windows 上默认支持 WASAPI 环回）。
    fn supports_audio(&self) -> bool {
        false
    }

    /// 为一次会话创建系统音频采集器（返回设备的原生采样率与声道数）。
    fn create_audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
        Err(PlatformError::Unsupported("系统音频采集"))
    }

    /// 按音频输入设备名称创建采集器；空名称表示系统声音环回（默认实现忽略名称）。
    fn create_audio_capture_for(
        &self,
        input: &str,
    ) -> Result<Box<dyn AudioCapture>, PlatformError> {
        let _ = input;
        self.create_audio_capture()
    }

    /// 为语音通话创建默认输入设备（麦克风）采集器；默认回退系统能力，测试后端可注入替身。
    fn create_voice_audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
        restdesk_platform::create_default_audio_input_capture()
    }

    /// 为一次会话创建“全部显示器”合并采集源（按虚拟桌面坐标拼接）。
    fn create_all_screens(&self) -> Result<CompositeScreenSource, PlatformError> {
        self.create_all_screens_with_options(ScreenCaptureOptions::default())
    }

    /// 按采集选项创建“全部显示器”合并采集源。
    fn create_all_screens_with_options(
        &self,
        options: ScreenCaptureOptions,
    ) -> Result<CompositeScreenSource, PlatformError> {
        let displays = self.list_displays();
        if displays.is_empty() {
            return Err(PlatformError::NoDisplay);
        }
        let mut tiles = Vec::with_capacity(displays.len());
        for display in displays {
            let source = self.create_screen_for_with_options(display.index, options)?;
            tiles.push((display, source));
        }
        CompositeScreenSource::new(tiles)
    }
}

/// 真实系统后端：使用 Windows 平台的屏幕采集、SendInput、剪贴板与隐私屏遮罩。
#[derive(Debug, Default)]
pub struct SystemBackend;

impl HostBackend for SystemBackend {
    fn create_screen(&self) -> Result<Box<dyn ScreenSource>, PlatformError> {
        create_screen_source()
    }

    fn create_screen_with_options(
        &self,
        options: ScreenCaptureOptions,
    ) -> Result<Box<dyn ScreenSource>, PlatformError> {
        create_screen_source_with_options(options)
    }

    fn create_input(&self) -> Box<dyn InputSink> {
        create_input_sink()
    }

    fn create_clipboard(&self) -> Box<dyn ClipboardAccess> {
        create_clipboard()
    }

    fn create_privacy(&self) -> Box<dyn PrivacyShield> {
        create_privacy_shield()
    }

    fn cursor_snapshot(&self) -> Option<CursorSnapshot> {
        restdesk_platform::capture_cursor().ok().flatten()
    }

    fn list_displays(&self) -> Vec<DisplayInfo> {
        list_displays().unwrap_or_default()
    }

    fn focused_window_center(&self) -> Option<(i32, i32)> {
        restdesk_platform::focused_window_center()
    }

    fn create_screen_for(&self, index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
        create_screen_source_for(index)
    }

    fn supports_camera(&self) -> bool {
        cfg!(windows)
    }

    fn list_cameras(&self) -> Vec<DisplayInfo> {
        list_cameras()
            .into_iter()
            .map(|cam| DisplayInfo {
                index: cam.index,
                name: cam.name,
                width: cam.width,
                height: cam.height,
                origin_x: 0,
                origin_y: 0,
                primary: cam.index == 0,
            })
            .collect()
    }

    fn create_camera(&self, index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
        create_camera_source(index)
    }

    fn create_screen_for_with_options(
        &self,
        index: u32,
        options: ScreenCaptureOptions,
    ) -> Result<Box<dyn ScreenSource>, PlatformError> {
        create_screen_source_for_with_options(index, options)
    }

    fn perform_system_action(&self, action: SystemActionKind) -> Result<(), String> {
        match action {
            // SendSAS 必须由 LocalSystem 后台服务进程调用，普通/未安装服务时明确拒绝
            SystemActionKind::CtrlAltDel => {
                Err("Ctrl+Alt+Del 需要被控端安装并运行后台服务".to_string())
            }
            SystemActionKind::Lock => restdesk_platform::system::lock_workstation(),
            SystemActionKind::Restart => restdesk_platform::system::restart_workstation(),
        }
    }

    fn set_block_input(&self, enabled: bool) -> Result<(), String> {
        restdesk_platform::system::block_input(enabled)
    }

    fn supports_remove_wallpaper(&self) -> bool {
        restdesk_platform::support_remove_wallpaper()
    }

    fn remove_wallpaper(&self) -> Result<(), String> {
        restdesk_platform::remove_desktop_wallpaper().map_err(|e| e.to_string())
    }

    fn restore_wallpaper(&self) -> Result<(), String> {
        restdesk_platform::restore_desktop_wallpaper();
        Ok(())
    }

    fn main_window_open(&self) -> bool {
        restdesk_platform::is_main_window_open()
    }

    fn supports_audio(&self) -> bool {
        true
    }

    fn create_audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
        restdesk_platform::create_audio_capture_for("")
    }

    fn create_audio_capture_for(
        &self,
        input: &str,
    ) -> Result<Box<dyn AudioCapture>, PlatformError> {
        restdesk_platform::create_audio_capture_for(input)
    }
}

/// 允许的一次性密码长度（参照 RustDesk 的 6/8/10 位选项）。
pub fn normalize_one_time_password_len(len: u8) -> u8 {
    match len {
        6 | 8 | 10 => len,
        _ => 6,
    }
}

/// 参照 RustDesk `CHARS`：不含易混淆字符 0/1/l/o 的小写字母与数字。
const AUTO_PASSWORD_CHARS: &[u8] = b"23456789abcdefghijkmnpqrstuvwxyz";
/// 参照 RustDesk `NUM_CHARS`：纯数字一次性密码字符集。
const AUTO_NUMERIC_PASSWORD_CHARS: &[u8] = b"0123456789";

/// 生成指定长度的随机访问密码。
///
/// 参照 RustDesk：默认使用不含 0/1/l/o 的小写字母与数字；`numeric` 为 `true` 时仅使用数字。
pub fn random_password_with_mode(len: u8, numeric: bool) -> String {
    use rand::Rng;
    let len = normalize_one_time_password_len(len) as usize;
    let chars = if numeric {
        AUTO_NUMERIC_PASSWORD_CHARS
    } else {
        AUTO_PASSWORD_CHARS
    };
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| chars[rng.gen_range(0..chars.len())] as char)
        .collect()
}

/// 生成指定长度的随机访问密码（默认字母数字模式，参照 RustDesk `get_auto_password`）。
pub fn random_password_with_len(len: u8) -> String {
    random_password_with_mode(len, false)
}

/// 生成 6 位随机访问密码（默认字母数字模式）。
pub fn random_password() -> String {
    random_password_with_len(6)
}

/// 命中密码的类型（决定会话密钥派生所用口令与是否轮换一次性密码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordKind {
    /// 一次性密码
    OneTime,
    /// 永久密码
    Permanent,
    /// 点击同意模式（无密码，使用空口令派生会话密钥）
    Click,
}

/// 被控端启动配置。
#[derive(Debug, Clone)]
pub struct HostConfig {
    /// 控制端口（0 表示由系统分配，便于测试）
    pub control_port: u16,
    /// 本机设备码
    pub device_id: String,
    /// 本机主机名
    pub hostname: String,
    /// 默认推流帧率（1..=60）
    pub fps: u8,
    /// 默认 JPEG 质量（10..=95）
    pub quality: u8,
    /// 是否优先使用 DXGI 桌面复制采集（失败自动回退 GDI）
    pub dxgi_capture: bool,
    /// 是否启用自适应码率（对应 RustDesk 的 `enable-abr` 选项，默认开启）
    pub adaptive_bitrate: bool,
    /// 被控端音频输入设备名称（空表示系统声音环回，非空为输入设备名，对应 RustDesk 的 `audio-input`）
    pub audio_input: String,
    /// 是否自动录制传入会话到被控端本机录像目录（对应 RustDesk 的 `allow-auto-record-incoming`）
    pub auto_record_incoming: bool,
    /// 传入会话期间移除桌面壁纸（对应 RustDesk 的 `allow-remove-wallpaper`）
    pub remove_wallpaper_incoming: bool,
    /// 自动关闭不活跃的会话（对应 RustDesk 的 `allow-auto-disconnect`）
    pub auto_disconnect: bool,
    /// 自动断开不活跃会话的超时分钟数（对应 RustDesk 的 `auto-disconnect-timeout`，0 按 10 分钟处理）
    pub auto_disconnect_timeout_minutes: u64,
    /// 仅当主窗口打开时允许连接（对应 RustDesk 的 `allow-only-conn-window-open`，仅服务模式生效）
    pub only_allow_conn_window_open: bool,
    /// 是否启用 RDP 会话共享（对应 RustDesk 的 `share_rdp`，仅在后台服务模式且存在多个登录会话时生效）
    pub share_rdp: bool,
    /// 传入会话自动录像保存目录（空时使用用户 `Videos\RustDeskLocal`）
    pub recording_dir: PathBuf,
    /// 初始访问密码（沿用旧字段名：作为永久密码；为空表示未设置永久密码）
    pub password: String,
    /// 一次性密码长度（6/8/10）
    pub one_time_password_len: u8,
    /// 一次性密码是否仅使用数字（参照 RustDesk `allow-numeric-one-time-password`，默认关闭）
    pub allow_numeric_one_time_password: bool,
    /// 密码验证方式
    pub verification: VerificationMethod,
    /// 连接审批方式
    pub approval_mode: ApprovalMode,
    /// 新会话默认授予的权限
    pub permissions: Permissions,
    /// IP 白名单（为空表示不限制）
    pub ip_whitelist: Vec<String>,
    /// IP 黑名单（优先于白名单）
    pub ip_blacklist: Vec<String>,
    /// ID 白名单（空表示不限制；支持 `*` / `?` 通配符，对应 RustDesk `id-whitelist`）
    pub id_whitelist: Vec<String>,
    /// 接收主控端发送文件的保存目录（默认 `下载/RustDeskLocal`）
    pub receive_dir: PathBuf,
    /// 传输加密设置（默认优先加密）
    pub encryption: EncryptionMode,
    /// 双重认证（2FA）Base32 密钥；为空表示未启用
    pub totp_secret: String,
    /// 已记住的受信任设备列表（保存令牌摘要，不含明文令牌）
    pub trusted_clients: Vec<TrustedClient>,
    /// 是否启用受信任设备（参照 RustDesk `enable-trusted-devices`，默认开启）
    pub enable_trusted_devices: bool,
    /// 被控端长期 Ed25519 身份私钥种子（十六进制，32 字节）；为空时本次启动随机生成
    pub identity_secret_hex: String,
}

impl HostConfig {
    /// 构造配置：使用默认帧率/画质、生成随机密码，接收目录为系统默认下载目录下的 `RustDeskLocal`。
    pub fn new(
        device_id: impl Into<String>,
        hostname: impl Into<String>,
        control_port: u16,
    ) -> Self {
        Self {
            control_port,
            device_id: device_id.into(),
            hostname: hostname.into(),
            fps: DEFAULT_FPS,
            quality: DEFAULT_QUALITY,
            dxgi_capture: true,
            adaptive_bitrate: true,
            audio_input: String::new(),
            auto_record_incoming: false,
            remove_wallpaper_incoming: false,
            auto_disconnect: false,
            auto_disconnect_timeout_minutes: DEFAULT_AUTO_DISCONNECT_TIMEOUT_MINUTES,
            only_allow_conn_window_open: false,
            share_rdp: true,
            recording_dir: default_recording_dir(),
            password: String::new(),
            one_time_password_len: 6,
            allow_numeric_one_time_password: false,
            verification: VerificationMethod::Both,
            approval_mode: ApprovalMode::Password,
            permissions: Permissions::all(),
            ip_whitelist: Vec::new(),
            ip_blacklist: Vec::new(),
            id_whitelist: Vec::new(),
            receive_dir: default_receive_dir(),
            encryption: EncryptionMode::Preferred,
            totp_secret: String::new(),
            trusted_clients: Vec::new(),
            enable_trusted_devices: true,
            identity_secret_hex: String::new(),
        }
    }
}

/// 认证失败限速器：按 IP 记录连续失败次数，达到阈值后临时锁定。
#[derive(Debug, Default)]
pub struct AuthGuard {
    inner: Mutex<HashMap<IpAddr, FailState>>,
}

#[derive(Debug, Clone, Copy)]
struct FailState {
    count: u32,
    last_fail: Instant,
    locked_until: Option<Instant>,
}

impl AuthGuard {
    /// 创建空的限速器。
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<IpAddr, FailState>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 该 IP 当前是否处于锁定期。
    pub fn is_locked(&self, ip: IpAddr, now: Instant) -> bool {
        let map = self.lock();
        matches!(map.get(&ip).and_then(|s| s.locked_until), Some(t) if now < t)
    }

    /// 记录一次认证失败；达到阈值后进入锁定期并重置计数。
    pub fn record_failure(&self, ip: IpAddr, now: Instant) {
        let mut map = self.lock();
        // 防止表无限增长：条目过多时先清理已过期/未锁定的记录
        if map.len() > 512 {
            map.retain(|_, s| {
                let locked = s.locked_until.is_some_and(|t| now < t);
                let recent = now.saturating_duration_since(s.last_fail) < AUTH_FAILURE_WINDOW;
                locked || recent
            });
        }
        let entry = map.entry(ip).or_insert(FailState {
            count: 0,
            last_fail: now,
            locked_until: None,
        });
        // 距上次失败超过统计窗口则重新计数
        if now.saturating_duration_since(entry.last_fail) > AUTH_FAILURE_WINDOW {
            entry.count = 0;
        }
        entry.count = entry.count.saturating_add(1);
        entry.last_fail = now;
        if entry.count >= MAX_AUTH_FAILURES {
            entry.count = 0;
            entry.locked_until = Some(now + AUTH_LOCK_DURATION);
        }
    }

    /// 认证成功：清除该 IP 的失败记录。
    pub fn record_success(&self, ip: IpAddr) {
        self.lock().remove(&ip);
    }

    /// 当前跟踪的 IP 数量。
    pub fn tracked_ips(&self) -> usize {
        self.lock().len()
    }
}

/// ID 白名单拒绝限速器：照搬 RustDesk 的独立失败桶。
///
/// - 只有 ID 白名单非空时才启用；
/// - 在匹配白名单之前先检查限流（避免枚举设备码绕过）；
/// - 同一地址 1 分钟内被拒绝超过 6 次后暂缓，10 分钟窗口内累计超过 30 次后拒绝；
/// - 只有在完整认证通过后才清除该地址的失败记录（设备码由客户端自报，不能因一次匹配就重置）。
#[derive(Debug)]
pub struct IdWhitelistGuard {
    inner: Mutex<HashMap<IpAddr, IdWhitelistFailState>>,
}

#[derive(Debug, Clone, Copy)]
struct IdWhitelistFailState {
    /// 当前一分钟窗口的起点
    minute_start: Instant,
    /// 当前一分钟窗口内的失败次数
    minute_count: u32,
    /// 衰减窗口内的累计失败次数
    total: u32,
    /// 最近一次失败时间（用于 10 分钟衰减）
    last_fail: Instant,
}

impl Default for IdWhitelistGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl IdWhitelistGuard {
    /// 创建空的 ID 白名单限速器。
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<IpAddr, IdWhitelistFailState>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn decay(&self, map: &mut HashMap<IpAddr, IdWhitelistFailState>, ip: IpAddr, now: Instant) {
        if map.get(&ip).is_some_and(|s| {
            now.saturating_duration_since(s.last_fail) >= ID_WHITELIST_FAILURE_DECAY
        }) {
            map.remove(&ip);
        }
    }

    /// 在匹配前检查该地址是否已被限流（对应 RustDesk `check_failure`）。
    pub fn check(&self, ip: IpAddr, now: Instant) -> Result<(), AuthFail> {
        let mut map = self.lock();
        self.decay(&mut map, ip, now);
        let Some(s) = map.get(&ip) else {
            return Ok(());
        };
        if s.total > MAX_ID_WHITELIST_FAILURES_TOTAL {
            return Err(AuthFail::TooManyAttempts);
        }
        if now.saturating_duration_since(s.minute_start) < Duration::from_secs(60)
            && s.minute_count > MAX_ID_WHITELIST_FAILURES_PER_MINUTE
        {
            return Err(AuthFail::TooManyAttempts);
        }
        Ok(())
    }

    /// 记录一次被 ID 白名单拒绝的尝试（对应 RustDesk `update_failure`）。
    pub fn record_failure(&self, ip: IpAddr, now: Instant) {
        let mut map = self.lock();
        self.decay(&mut map, ip, now);
        // 防止表无限增长：条目过多时清理已过衰减窗口的记录
        if map.len() > 512 {
            map.retain(|_, s| {
                now.saturating_duration_since(s.last_fail) < ID_WHITELIST_FAILURE_DECAY
            });
        }
        let entry = map.entry(ip).or_insert(IdWhitelistFailState {
            minute_start: now,
            minute_count: 0,
            total: 0,
            last_fail: now,
        });
        if now.saturating_duration_since(entry.minute_start) >= Duration::from_secs(60) {
            entry.minute_start = now;
            entry.minute_count = 0;
        }
        entry.minute_count = entry.minute_count.saturating_add(1);
        entry.total = entry.total.saturating_add(1);
        entry.last_fail = now;
    }

    /// 完整认证通过后清除该地址的失败记录。
    pub fn clear(&self, ip: IpAddr) {
        self.lock().remove(&ip);
    }

    /// 当前跟踪的 IP 数量。
    pub fn tracked_ips(&self) -> usize {
        self.lock().len()
    }
}

/// 当前活跃会话的实时信息（字段均为原子量，可在推流线程内频繁更新）。
#[derive(Debug, Clone)]
pub struct ActiveClient {
    /// 主控端名称
    pub name: String,
    /// 主控端地址
    pub addr: SocketAddr,
    /// 会话开始时间
    pub since: Instant,
    /// 已推送帧数
    pub frames: Arc<AtomicU64>,
    /// 已推送字节数
    pub bytes: Arc<AtomicU64>,
    /// 最近一次计算的实时帧率 × 10
    pub fps_x10: Arc<AtomicU32>,
    /// 隐私屏是否已开启（由会话线程在切换遮罩后更新）
    privacy: Arc<AtomicBool>,
    /// 隐私屏是否同时锁定了本机键鼠
    privacy_locked: Arc<AtomicBool>,
    /// 当前会话是否启用了帧级加密传输
    encrypted: Arc<AtomicBool>,
    /// 本次会话是否通过切换控制端回连建立
    from_switch: Arc<AtomicBool>,
    /// 当前会话的实时权限（被控端本机页可随会话切换）
    permissions: Arc<RwLock<Permissions>>,
    /// 是否为查看摄像头会话（参照 RustDesk View Camera，仅允许摄像头相关权限）
    view_camera: Arc<AtomicBool>,
    /// 是否为独立文件传输会话（参照 RustDesk File Transfer，仅允许文件传输相关权限）
    file_transfer: Arc<AtomicBool>,
    /// 是否为远程终端会话（参照 RustDesk Terminal，仅允许终端相关权限）
    terminal: Arc<AtomicBool>,
    /// 是否为独立端口转发会话（参照 RustDesk Port Forward，仅允许隧道相关权限）
    port_forward: Arc<AtomicBool>,
}

impl ActiveClient {
    fn new(name: String, addr: SocketAddr, permissions: Permissions) -> Self {
        Self {
            name,
            addr,
            since: Instant::now(),
            frames: Arc::new(AtomicU64::new(0)),
            bytes: Arc::new(AtomicU64::new(0)),
            fps_x10: Arc::new(AtomicU32::new(0)),
            privacy: Arc::new(AtomicBool::new(false)),
            privacy_locked: Arc::new(AtomicBool::new(false)),
            encrypted: Arc::new(AtomicBool::new(false)),
            from_switch: Arc::new(AtomicBool::new(false)),
            permissions: Arc::new(RwLock::new(permissions)),
            view_camera: Arc::new(AtomicBool::new(false)),
            file_transfer: Arc::new(AtomicBool::new(false)),
            terminal: Arc::new(AtomicBool::new(false)),
            port_forward: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 当前会话权限的共享句柄（会话线程读取，本机界面修改）。
    pub fn permissions_handle(&self) -> Arc<RwLock<Permissions>> {
        Arc::clone(&self.permissions)
    }

    /// 当前权限快照。
    pub fn permissions(&self) -> Permissions {
        *self.permissions.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 是否为查看摄像头会话。
    pub fn is_view_camera(&self) -> bool {
        self.view_camera.load(Ordering::Relaxed)
    }

    /// 标记本会话为查看摄像头会话（同时只允许调整录制权限）。
    pub fn mark_view_camera(&self) {
        self.view_camera.store(true, Ordering::Relaxed);
    }

    /// 是否为独立文件传输会话。
    pub fn is_file_transfer(&self) -> bool {
        self.file_transfer.load(Ordering::Relaxed)
    }

    /// 标记本会话为独立文件传输会话（仅允许调整文件传输权限）。
    pub fn mark_file_transfer(&self) {
        self.file_transfer.store(true, Ordering::Relaxed);
    }

    /// 是否为远程终端会话。
    pub fn is_terminal(&self) -> bool {
        self.terminal.load(Ordering::Relaxed)
    }

    /// 标记本会话为远程终端会话（仅允许调整远程终端权限）。
    pub fn mark_terminal(&self) {
        self.terminal.store(true, Ordering::Relaxed);
    }

    /// 是否为独立端口转发会话。
    pub fn is_port_forward(&self) -> bool {
        self.port_forward.load(Ordering::Relaxed)
    }

    /// 标记本会话为独立端口转发会话（仅允许调整端口转发权限）。
    pub fn mark_port_forward(&self) {
        self.port_forward.store(true, Ordering::Relaxed);
    }

    /// 修改某一项会话权限。
    pub fn set_permission(&self, kind: PermissionKind, enabled: bool) {
        // 摄像头会话只允许主控端查看摄像头与录制，其他权限固定关闭，避免本机误开
        if self.is_view_camera() && kind != PermissionKind::Recording {
            return;
        }
        // 文件传输会话不采集屏幕也不接收输入，仅允许本机实时收回/恢复文件传输权限
        if self.is_file_transfer() && kind != PermissionKind::FileTransfer {
            return;
        }
        // 远程终端会话只允许本机实时收回/恢复终端权限，其他权限固定关闭
        if self.is_terminal() && kind != PermissionKind::Terminal {
            return;
        }
        // 端口转发会话只允许本机实时收回/恢复端口转发权限，其他权限固定关闭
        if self.is_port_forward() && kind != PermissionKind::Tunnel {
            return;
        }
        let mut p = self.permissions.write().unwrap_or_else(|e| e.into_inner());
        p.set(kind, enabled);
    }

    /// 实时帧率（帧/秒）。
    pub fn fps(&self) -> f32 {
        self.fps_x10.load(Ordering::Relaxed) as f32 / 10.0
    }

    /// 记录隐私屏状态。
    pub fn set_privacy(&self, enabled: bool) {
        self.privacy.store(enabled, Ordering::Relaxed);
    }

    /// 当前隐私屏是否开启。
    pub fn is_privacy_on(&self) -> bool {
        self.privacy.load(Ordering::Relaxed)
    }

    /// 记录隐私屏锁定状态。
    pub fn set_privacy_locked(&self, locked: bool) {
        self.privacy_locked.store(locked, Ordering::Relaxed);
    }

    /// 隐私屏是否同时锁定了本机键鼠。
    pub fn is_privacy_locked(&self) -> bool {
        self.privacy_locked.load(Ordering::Relaxed)
    }

    /// 记录当前会话是否已启用加密传输。
    pub fn set_encrypted(&self, encrypted: bool) {
        self.encrypted.store(encrypted, Ordering::Relaxed);
    }

    /// 当前会话是否已启用加密传输。
    pub fn is_encrypted(&self) -> bool {
        self.encrypted.load(Ordering::Relaxed)
    }

    /// 记录本次会话是否通过切换控制端回连建立。
    pub fn set_from_switch(&self, from_switch: bool) {
        self.from_switch.store(from_switch, Ordering::Relaxed);
    }

    /// 本次会话是否通过切换控制端回连建立（本机页据此显示“切回控制端”）。
    pub fn is_from_switch(&self) -> bool {
        self.from_switch.load(Ordering::Relaxed)
    }
}

/// 被控端会话期间的聊天记录条目（供本机界面展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatLogEntry {
    /// true 表示消息来自主控端，false 表示由本机操作者发出
    pub from_controller: bool,
    pub text: String,
    /// Unix 毫秒时间戳
    pub time_ms: u64,
}

/// 等待被控端点击同意的请求信息（界面轮询展示）。
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    /// 请求标识（接受/拒绝时回传）
    pub token: u64,
    /// 主控端名称
    pub client_name: String,
    /// 主控端地址
    pub addr: SocketAddr,
    /// 发起时间
    pub requested_at: Instant,
}

struct PendingApproval {
    info: ApprovalRequest,
    decision: Arc<(Mutex<Option<bool>>, Condvar)>,
}

/// 被控端收到的待处理语音通话请求（供本机界面轮询展示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingVoiceCall {
    /// 主控端请求时间戳（毫秒）
    pub req_timestamp: i64,
    /// 收到请求的时间
    pub requested_at: Instant,
}

#[derive(Default)]
struct VoiceCallRuntime {
    pending: Option<PendingVoiceCall>,
    decision: Option<bool>,
    active: bool,
}

/// 一次审批等待句柄：等待被控端操作者点击接受/拒绝或超时。
pub struct ApprovalWait {
    state: Arc<HostState>,
    token: u64,
    decision: Arc<(Mutex<Option<bool>>, Condvar)>,
}

impl ApprovalWait {
    /// 请求标识。
    pub fn token(&self) -> u64 {
        self.token
    }

    /// 阻塞等待审批结果；超时或连接被取消时返回 `None`。
    pub fn wait_timeout(&self, timeout: Duration) -> Option<bool> {
        let (lock, cv) = &*self.decision;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |v| v.is_none())
            .unwrap_or_else(|e| e.into_inner());
        let result = *guard;
        drop(guard);
        self.state.finish_approval(self.token);
        result
    }
}

impl Drop for ApprovalWait {
    fn drop(&mut self) {
        self.state.finish_approval(self.token);
    }
}

/// 被控端对外状态（线程安全、可跨线程共享）。
pub struct HostState {
    pub device_id: String,
    pub hostname: String,
    control_port: AtomicU16,
    /// 一次性密码（会话成功使用后自动轮换，也可手动刷新）
    one_time_password: RwLock<String>,
    /// 永久密码（可为空；为空时不允许通过永久密码验证）
    permanent_password: RwLock<String>,
    /// 一次性密码长度（6/8/10）
    one_time_len: AtomicU8,
    /// 一次性密码是否仅使用数字（参照 RustDesk `allow-numeric-one-time-password`）
    allow_numeric_one_time_password: AtomicBool,
    /// 访问密码验证方式
    verification: RwLock<VerificationMethod>,
    /// 连接审批方式
    approval_mode: RwLock<ApprovalMode>,
    /// 新会话默认权限
    default_permissions: RwLock<Permissions>,
    /// IP 白名单 / 黑名单
    ip_whitelist: RwLock<Vec<String>>,
    ip_blacklist: RwLock<Vec<String>>,
    /// ID 白名单（空表示不限制；支持通配符）
    id_whitelist: RwLock<Vec<String>>,
    /// ID 白名单失败限速（独立于密码失败桶）
    id_whitelist_guard: IdWhitelistGuard,
    paused: AtomicBool,
    fps: AtomicU8,
    quality: AtomicU8,
    /// 是否优先使用 DXGI 桌面复制采集
    dxgi_capture: AtomicBool,
    /// 是否启用自适应码率（视频 QoS 的 ABR 开关）
    adaptive_bitrate: AtomicBool,
    /// 音频输入设备名称（空表示系统声音环回；音频线程轮询并在变化时重建采集）
    audio_input: RwLock<String>,
    /// 是否自动录制传入会话到本机（打开新会话时读取，对应 RustDesk 服务端录制）
    auto_record_incoming: AtomicBool,
    /// 传入会话期间移除桌面壁纸（对应 RustDesk `allow-remove-wallpaper`）
    remove_wallpaper_incoming: AtomicBool,
    /// 自动关闭不活跃的会话（对应 RustDesk `allow-auto-disconnect`）
    auto_disconnect: AtomicBool,
    /// 自动断开不活跃会话的超时分钟数（对应 RustDesk `auto-disconnect-timeout`）
    auto_disconnect_timeout_minutes: AtomicU64,
    /// 仅当主窗口打开时允许连接（对应 RustDesk `allow-only-conn-window-open`）
    only_allow_conn_window_open: AtomicBool,
    /// 是否启用 RDP 会话共享（对应 RustDesk `share_rdp`）
    share_rdp: AtomicBool,
    /// 传入会话录像保存目录
    recording_dir: RwLock<PathBuf>,
    active: Mutex<Option<ActiveClient>>,
    pending_approval: Mutex<Option<PendingApproval>>,
    next_approval_token: AtomicU64,
    /// 语音通话状态：待接听请求、本机应答与是否已接通（参照 RustDesk Voice Call）
    voice_call: Mutex<VoiceCallRuntime>,
    auth_guard: AuthGuard,
    listening: AtomicBool,
    sessions_total: AtomicU64,
    receive_dir: PathBuf,
    last_received: Mutex<Option<String>>,
    encryption: RwLock<EncryptionMode>,
    /// 双重认证（2FA）Base32 密钥；为空表示未启用
    totp_secret: RwLock<String>,
    /// 受信任设备列表（用于通过双重认证后的免验证码连接）
    trusted_clients: RwLock<Vec<TrustedClient>>,
    /// 是否启用受信任设备（关闭后忽略已有令牌且不再颁发新令牌）
    enable_trusted_devices: AtomicBool,
    /// 本次会话中新授予的受信任设备（供桌面端持久化）
    pending_trusted_clients: Mutex<Vec<TrustedClient>>,
    /// 当前会话的本机 -> 主控端聊天发送端（会话建立后注册，结束时清空）
    chat_tx: Mutex<Option<Sender<String>>>,
    /// 待本机界面消费的聊天记录（有界队列）
    chat_log: Mutex<VecDeque<ChatLogEntry>>,
    /// 切换控制端一次性 UUID 与待回连任务
    switch: SwitchRegistry,
    /// 当前会话的切回控制端发送端（由会话线程注册，结束时清空）
    switch_back_tx: Mutex<Option<Sender<()>>>,
    /// 被控端长期签名身份（用于握手 transcript 签名与主控端身份固定）
    identity: RwLock<restdesk_protocol::HostIdentity>,
}

impl HostState {
    fn new(
        device_id: &str,
        hostname: &str,
        control_port: u16,
        password: &str,
        fps: u8,
        quality: u8,
        receive_dir: PathBuf,
    ) -> Self {
        let pwd = if password.trim().is_empty() {
            random_password()
        } else {
            password.trim().to_string()
        };
        Self {
            device_id: device_id.to_string(),
            hostname: hostname.to_string(),
            control_port: AtomicU16::new(control_port),
            one_time_password: RwLock::new(pwd),
            permanent_password: RwLock::new(String::new()),
            one_time_len: AtomicU8::new(6),
            allow_numeric_one_time_password: AtomicBool::new(false),
            verification: RwLock::new(VerificationMethod::Both),
            approval_mode: RwLock::new(ApprovalMode::Password),
            default_permissions: RwLock::new(Permissions::all()),
            ip_whitelist: RwLock::new(Vec::new()),
            ip_blacklist: RwLock::new(Vec::new()),
            id_whitelist: RwLock::new(Vec::new()),
            id_whitelist_guard: IdWhitelistGuard::new(),
            paused: AtomicBool::new(false),
            fps: AtomicU8::new(fps.clamp(1, 60)),
            quality: AtomicU8::new(quality.clamp(10, 95)),
            dxgi_capture: AtomicBool::new(true),
            adaptive_bitrate: AtomicBool::new(true),
            audio_input: RwLock::new(String::new()),
            auto_record_incoming: AtomicBool::new(false),
            remove_wallpaper_incoming: AtomicBool::new(false),
            auto_disconnect: AtomicBool::new(false),
            auto_disconnect_timeout_minutes: AtomicU64::new(
                DEFAULT_AUTO_DISCONNECT_TIMEOUT_MINUTES,
            ),
            only_allow_conn_window_open: AtomicBool::new(false),
            share_rdp: AtomicBool::new(true),
            recording_dir: RwLock::new(default_recording_dir()),
            active: Mutex::new(None),
            pending_approval: Mutex::new(None),
            next_approval_token: AtomicU64::new(1),
            voice_call: Mutex::new(VoiceCallRuntime::default()),
            auth_guard: AuthGuard::new(),
            listening: AtomicBool::new(false),
            sessions_total: AtomicU64::new(0),
            receive_dir,
            last_received: Mutex::new(None),
            encryption: RwLock::new(EncryptionMode::Preferred),
            totp_secret: RwLock::new(String::new()),
            trusted_clients: RwLock::new(Vec::new()),
            enable_trusted_devices: AtomicBool::new(true),
            pending_trusted_clients: Mutex::new(Vec::new()),
            chat_tx: Mutex::new(None),
            chat_log: Mutex::new(VecDeque::new()),
            switch: SwitchRegistry::default(),
            switch_back_tx: Mutex::new(None),
            identity: RwLock::new(restdesk_protocol::HostIdentity::generate()),
        }
    }

    /// 使用持久化的长期身份私钥（十六进制种子）；非法或为空时保留本次启动的随机身份。
    pub fn set_identity_secret(&self, secret_hex: &str) {
        if let Some(identity) = restdesk_protocol::HostIdentity::from_secret_hex(secret_hex) {
            *self.identity.write().unwrap_or_else(|e| e.into_inner()) = identity;
        }
    }

    /// 当前长期签名身份的克隆（用于签名握手 transcript）。
    pub fn host_identity(&self) -> restdesk_protocol::HostIdentity {
        self.identity
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 当前长期签名身份公钥（十六进制）。
    pub fn host_identity_public_hex(&self) -> String {
        self.host_identity().public_hex()
    }

    /// 注册当前会话的聊天发送通道（由会话线程在建立连接后调用）。
    pub fn set_chat_sender(&self, tx: Option<Sender<String>>) {
        *self.chat_tx.lock().unwrap_or_else(|e| e.into_inner()) = tx;
    }

    /// 登记切换控制端期望：等待指定设备码携带该 UUID 回连（10 秒内一次性有效）。
    pub fn register_switch_expect(&self, peer_device_id: &str, uuid: &str) -> Result<(), String> {
        self.switch
            .register_expect(peer_device_id, uuid, SWITCH_UUID_TTL)
    }

    /// 校验并一次性消费切换控制端期望。
    pub fn consume_switch_expect(&self, peer_device_id: &str, uuid: &str) -> bool {
        self.switch.consume_expect(peer_device_id, uuid)
    }

    /// 登记一条收到切换请求后的待回连任务。
    pub fn set_switch_outbound(&self, req: SwitchOutboundRequest) {
        self.switch.set_outbound(req);
    }

    /// 取出并清空待回连任务（桌面端轮询快照时一次性消费）。
    pub fn take_switch_outbound(&self) -> Option<SwitchOutboundRequest> {
        self.switch.take_outbound()
    }

    /// 注册当前会话的切回控制端发送通道。
    pub fn set_switch_back_sender(&self, tx: Option<Sender<()>>) {
        *self
            .switch_back_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = tx;
    }

    /// 当前会话若是通过切换控制端建立，则向对方发送一次切回请求。
    pub fn send_switch_back(&self) -> Result<(), String> {
        let from_switch = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|c| c.is_from_switch())
            .unwrap_or(false);
        if !from_switch {
            return Err("当前会话不是通过切换控制端建立的".to_string());
        }
        let guard = self
            .switch_back_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(tx) = guard.as_ref() else {
            return Err("当前没有主控端连接".to_string());
        };
        tx.send(())
            .map_err(|_| "切回请求发送通道已关闭".to_string())
    }

    /// 本机操作者向当前主控端发送聊天消息。
    pub fn send_chat(&self, text: &str) -> Result<String, String> {
        let text = ChatMsg::sanitize(text)?;
        let guard = self.chat_tx.lock().unwrap_or_else(|e| e.into_inner());
        let Some(tx) = guard.as_ref() else {
            return Err("当前没有主控端连接".to_string());
        };
        tx.send(text.clone())
            .map_err(|_| "聊天发送通道已关闭".to_string())?;
        Ok(text)
    }

    fn push_chat_entry(&self, from_controller: bool, text: String) {
        let time_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut log = self.chat_log.lock().unwrap_or_else(|e| e.into_inner());
        log.push_back(ChatLogEntry {
            from_controller,
            text,
            time_ms,
        });
        while log.len() > 200 {
            log.pop_front();
        }
    }

    /// 记录主控端发来的聊天消息（会话读循环调用）。
    pub fn record_chat_from_controller(&self, text: String) {
        self.push_chat_entry(true, text);
    }

    /// 记录本机发往主控端的聊天消息（会话写线程确认发送成功后调用）。
    pub fn record_chat_from_host(&self, text: String) {
        self.push_chat_entry(false, text);
    }

    /// 取出并清空待界面展示的聊天记录。
    pub fn take_chat_entries(&self) -> Vec<ChatLogEntry> {
        let mut log = self.chat_log.lock().unwrap_or_else(|e| e.into_inner());
        log.drain(..).collect()
    }

    /// 当前传输加密设置。
    pub fn encryption(&self) -> EncryptionMode {
        *self.encryption.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 更新传输加密设置（对后续新连接生效）。
    pub fn set_encryption(&self, mode: EncryptionMode) {
        *self.encryption.write().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    /// 更新双重认证密钥（对后续新连接生效；空白表示关闭）。
    pub fn set_totp_secret(&self, secret: &str) {
        *self.totp_secret.write().unwrap_or_else(|e| e.into_inner()) = secret.trim().to_string();
    }

    /// 当前双重认证（2FA）密钥；为空表示未启用。
    pub fn totp_secret(&self) -> String {
        self.totp_secret
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 更新是否启用受信任设备；关闭时按 RustDesk 行为立即清空已有受信任设备记录。
    pub fn set_enable_trusted_devices(&self, enabled: bool) {
        self.enable_trusted_devices
            .store(enabled, Ordering::Relaxed);
        if !enabled {
            self.trusted_clients
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.pending_trusted_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
    }

    /// 当前是否启用受信任设备。
    pub fn enable_trusted_devices(&self) -> bool {
        self.enable_trusted_devices.load(Ordering::Relaxed)
    }

    /// 更新受信任设备列表（对后续新连接生效；禁用受信任设备时忽略并清空）。
    pub fn set_trusted_clients(&self, list: Vec<TrustedClient>) {
        if !self.enable_trusted_devices() {
            self.trusted_clients
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            return;
        }
        let now = current_unix_secs();
        let mut valid: Vec<TrustedClient> = list
            .into_iter()
            .filter(|c| c.expires_at > now && !c.device_id.is_empty() && !c.token_hash.is_empty())
            .collect();
        valid.sort_by(|a, b| a.expires_at.cmp(&b.expires_at));
        *self
            .trusted_clients
            .write()
            .unwrap_or_else(|e| e.into_inner()) = valid;
    }

    /// 当前有效的受信任设备列表（自动清理过期记录）。
    pub fn trusted_clients(&self) -> Vec<TrustedClient> {
        let now = current_unix_secs();
        let mut list = self
            .trusted_clients
            .write()
            .unwrap_or_else(|e| e.into_inner());
        list.retain(|c| c.expires_at > now);
        list.clone()
    }

    /// 取出本次运行中新授予的受信任设备记录（供桌面端追加保存）。
    pub fn take_pending_trusted_clients(&self) -> Vec<TrustedClient> {
        std::mem::take(
            &mut *self
                .pending_trusted_clients
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// 校验主控端提交的受信任设备令牌是否有效（常量时间比较令牌摘要）。
    pub fn is_trusted_client(&self, device_id: &str, token: &str, now_secs: u64) -> bool {
        if !self.enable_trusted_devices() || device_id.is_empty() || token.is_empty() {
            return false;
        }
        let digest = sha256_hex(token);
        let mut list = self
            .trusted_clients
            .write()
            .unwrap_or_else(|e| e.into_inner());
        list.retain(|c| c.expires_at > now_secs);
        list.iter()
            .any(|c| c.device_id == device_id && constant_time_eq(&c.token_hash, &digest))
    }

    /// 记录新授予的受信任设备（同设备旧记录会被替换；禁用时不记录）。
    pub fn add_trusted_client(&self, client: TrustedClient) {
        if !self.enable_trusted_devices()
            || client.device_id.is_empty()
            || client.token_hash.is_empty()
        {
            return;
        }
        {
            let mut list = self
                .trusted_clients
                .write()
                .unwrap_or_else(|e| e.into_inner());
            list.retain(|c| c.device_id != client.device_id);
            list.push(client.clone());
        }
        self.pending_trusted_clients
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(client);
    }

    /// 接收主控端发送文件的保存目录。
    pub fn receive_dir(&self) -> &Path {
        &self.receive_dir
    }

    /// 记录最近一次成功接收的文件路径（本机页展示用）。
    pub fn record_received_file(&self, path: &str) {
        *self.last_received.lock().unwrap_or_else(|e| e.into_inner()) = Some(path.to_string());
    }

    /// 最近一次成功接收的文件路径。
    pub fn last_received_file(&self) -> Option<String> {
        self.last_received
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 当前一次性密码。
    pub fn one_time_password(&self) -> String {
        self.one_time_password
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 当前永久密码（未设置时为空串）。
    pub fn permanent_password(&self) -> String {
        self.permanent_password
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 兼容旧接口：返回当前一次性密码。
    pub fn password(&self) -> String {
        self.one_time_password()
    }

    /// 一次性密码长度。
    pub fn one_time_password_len(&self) -> u8 {
        self.one_time_len.load(Ordering::Relaxed)
    }

    /// 设置一次性密码长度（仅接受 6/8/10，其它值回退 6），并按新长度轮换密码。
    pub fn set_one_time_password_len(&self, len: u8) -> String {
        let len = normalize_one_time_password_len(len);
        self.one_time_len.store(len, Ordering::Relaxed);
        self.refresh_password()
    }

    /// 一次性密码是否仅使用数字（参照 RustDesk `allow-numeric-one-time-password`）。
    pub fn allow_numeric_one_time_password(&self) -> bool {
        self.allow_numeric_one_time_password.load(Ordering::Relaxed)
    }

    /// 设置一次性密码字符集模式并按新模式轮换密码。
    pub fn set_allow_numeric_one_time_password(&self, allow: bool) -> String {
        self.allow_numeric_one_time_password
            .store(allow, Ordering::Relaxed);
        self.refresh_password()
    }

    /// 设置永久密码（去首尾空白后长度需在 6..=64 之间；空串表示清除），成功返回 `true`。
    pub fn set_permanent_password(&self, pwd: &str) -> bool {
        let p = pwd.trim();
        if p.is_empty() {
            *self
                .permanent_password
                .write()
                .unwrap_or_else(|e| e.into_inner()) = String::new();
            return true;
        }
        if p.len() < 6 || p.len() > 64 {
            return false;
        }
        *self
            .permanent_password
            .write()
            .unwrap_or_else(|e| e.into_inner()) = p.to_string();
        true
    }

    /// 兼容旧接口：设置永久密码。
    pub fn set_password(&self, pwd: &str) -> bool {
        self.set_permanent_password(pwd)
    }

    /// 生成并应用新的一次性密码（按配置长度与字符集模式），返回新密码。
    pub fn refresh_password(&self) -> String {
        let old = self.one_time_password();
        let len = self.one_time_password_len();
        let numeric = self.allow_numeric_one_time_password();
        let mut p = random_password_with_mode(len, numeric);
        // 随机结果与旧密码相同会导致主控端用旧密码仍能连上，重试确保真正轮换
        for _ in 0..8 {
            if p != old {
                break;
            }
            p = random_password_with_mode(len, numeric);
        }
        *self
            .one_time_password
            .write()
            .unwrap_or_else(|e| e.into_inner()) = p.clone();
        p
    }

    /// 当前密码验证方式。
    pub fn verification(&self) -> VerificationMethod {
        *self.verification.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 设置密码验证方式。
    pub fn set_verification(&self, method: VerificationMethod) {
        *self.verification.write().unwrap_or_else(|e| e.into_inner()) = method;
    }

    /// 当前连接审批方式。
    pub fn approval_mode(&self) -> ApprovalMode {
        *self.approval_mode.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 设置连接审批方式。
    pub fn set_approval_mode(&self, mode: ApprovalMode) {
        *self
            .approval_mode
            .write()
            .unwrap_or_else(|e| e.into_inner()) = mode;
    }

    /// 新会话默认权限。
    pub fn default_permissions(&self) -> Permissions {
        *self
            .default_permissions
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// 设置新会话默认权限。
    pub fn set_default_permissions(&self, permissions: Permissions) {
        *self
            .default_permissions
            .write()
            .unwrap_or_else(|e| e.into_inner()) = permissions;
    }

    /// 设置 IP 白名单/黑名单（自动去除首尾空白）。
    pub fn set_ip_rules(&self, whitelist: Vec<String>, blacklist: Vec<String>) {
        *self.ip_whitelist.write().unwrap_or_else(|e| e.into_inner()) = whitelist;
        *self.ip_blacklist.write().unwrap_or_else(|e| e.into_inner()) = blacklist;
    }

    /// 判断来源 IP 是否允许连接（黑名单优先，白名单为空表示不限制）。
    pub fn is_ip_allowed(&self, ip: IpAddr) -> bool {
        let white = self.ip_whitelist.read().unwrap_or_else(|e| e.into_inner());
        let black = self.ip_blacklist.read().unwrap_or_else(|e| e.into_inner());
        is_ip_allowed(ip, &white, &black)
    }

    /// 设置 ID 白名单（去除首尾空白并丢弃空项；空列表表示不限制）。
    pub fn set_id_whitelist(&self, entries: Vec<String>) {
        *self.id_whitelist.write().unwrap_or_else(|e| e.into_inner()) =
            normalize_id_whitelist(&entries);
    }

    /// 读取当前 ID 白名单。
    pub fn id_whitelist(&self) -> Vec<String> {
        self.id_whitelist
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 校验客户端设备码是否通过 ID 白名单（空名单直接放行）。
    ///
    /// 参照 RustDesk：先检查该地址是否已被文档中记录的失败次数限流，再匹配白名单；
    /// 不匹配时记录一次失败并返回 [`AuthFail::IdNotAllowed`]。
    pub fn verify_id_whitelist(
        &self,
        client_id: &str,
        ip: IpAddr,
        now: Instant,
    ) -> Result<(), AuthFail> {
        let whitelist = self.id_whitelist.read().unwrap_or_else(|e| e.into_inner());
        if whitelist.is_empty() {
            return Ok(());
        }
        self.id_whitelist_guard.check(ip, now)?;
        if id_whitelist_allows(&whitelist, client_id) {
            return Ok(());
        }
        drop(whitelist);
        self.id_whitelist_guard.record_failure(ip, now);
        Err(AuthFail::IdNotAllowed)
    }

    /// 完整认证通过后清除该地址在 ID 白名单桶中的失败记录。
    pub fn clear_id_whitelist_failures(&self, ip: IpAddr) {
        self.id_whitelist_guard.clear(ip);
    }

    /// 校验客户端提交的挑战响应，返回命中的密码类型及用于会话密钥派生的实际口令。
    ///
    /// 一次性密码与永久密码均可接受时依次校验，且仅当命中一次性密码时才返回 [`PasswordKind::OneTime`]。
    pub fn verify_password_hmac(
        &self,
        hmac_hex: &str,
        nonce: &str,
    ) -> Option<(PasswordKind, String)> {
        let method = self.verification();
        if method.allows_one_time() {
            let p = self.one_time_password();
            if verify_hmac(&p, nonce, hmac_hex) {
                return Some((PasswordKind::OneTime, p));
            }
        }
        if method.allows_permanent() {
            let p = self.permanent_password();
            if !p.is_empty() && verify_hmac(&p, nonce, hmac_hex) {
                return Some((PasswordKind::Permanent, p));
            }
        }
        None
    }

    /// 发起一次点击同意等待（同一时间只允许一个待审批请求）。
    pub fn begin_approval(
        self: &Arc<Self>,
        client_name: String,
        addr: SocketAddr,
    ) -> Result<ApprovalWait, AuthFail> {
        let mut pending = self
            .pending_approval
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.is_some() {
            return Err(AuthFail::Busy);
        }
        let token = self.next_approval_token.fetch_add(1, Ordering::Relaxed);
        let decision = Arc::new((Mutex::new(None), Condvar::new()));
        *pending = Some(PendingApproval {
            info: ApprovalRequest {
                token,
                client_name,
                addr,
                requested_at: Instant::now(),
            },
            decision: Arc::clone(&decision),
        });
        Ok(ApprovalWait {
            state: Arc::clone(self),
            token,
            decision,
        })
    }

    /// 当前待审批请求（界面轮询展示）。
    pub fn pending_approval(&self) -> Option<ApprovalRequest> {
        self.pending_approval
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.info.clone())
    }

    /// 被控端操作者点击接受/拒绝；成功匹配 token 返回 `true`。
    pub fn respond_approval(&self, token: u64, accept: bool) -> bool {
        let pending = self
            .pending_approval
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(p) = pending.as_ref().filter(|p| p.info.token == token) else {
            return false;
        };
        let (lock, cv) = &*p.decision;
        let mut v = lock.lock().unwrap_or_else(|e| e.into_inner());
        if v.is_some() {
            return false;
        }
        *v = Some(accept);
        cv.notify_all();
        true
    }

    /// 清理指定 token 的待审批占位（等待结束或连接断开时调用）。
    pub fn finish_approval(&self, token: u64) {
        let mut pending = self
            .pending_approval
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.as_ref().is_some_and(|p| p.info.token == token) {
            *pending = None;
        }
    }

    /// 收到主控端语音通话请求：登记待本机接听/拒绝。
    pub fn begin_voice_call(&self, req_timestamp: i64) {
        let mut voice = self.voice_call.lock().unwrap_or_else(|e| e.into_inner());
        voice.pending = Some(PendingVoiceCall {
            req_timestamp,
            requested_at: Instant::now(),
        });
        voice.decision = None;
        voice.active = false;
    }

    /// 当前待本机处理的语音通话请求（界面轮询展示）。
    pub fn pending_voice_call(&self) -> Option<PendingVoiceCall> {
        self.voice_call
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
    }

    /// 本机操作者点击接听/拒绝当前语音通话请求。
    pub fn respond_voice_call(&self, accept: bool) -> bool {
        let mut voice = self.voice_call.lock().unwrap_or_else(|e| e.into_inner());
        if voice.pending.is_none() || voice.decision.is_some() {
            return false;
        }
        voice.decision = Some(accept);
        true
    }

    /// 取出并应用本机对语音通话请求的应答：接受后进入通话激活状态。
    pub fn take_voice_call_decision(&self) -> Option<(i64, bool)> {
        let mut voice = self.voice_call.lock().unwrap_or_else(|e| e.into_inner());
        let decision = voice.decision.take()?;
        let req_timestamp = voice.pending.take().map(|p| p.req_timestamp).unwrap_or(0);
        voice.active = decision;
        Some((req_timestamp, decision))
    }

    /// 语音通话当前是否已接通（被控端音频源切换到默认输入设备并播放主控端音频）。
    pub fn is_voice_call_active(&self) -> bool {
        self.voice_call
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
    }

    /// 停止语音通话并清空待处理请求/应答（主控端挂断或会话结束）。
    pub fn stop_voice_call(&self) {
        let mut voice = self.voice_call.lock().unwrap_or_else(|e| e.into_inner());
        voice.pending = None;
        voice.decision = None;
        voice.active = false;
    }

    /// 是否已暂停接受远程控制。
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// 设置暂停状态（暂停后新连接会被拒绝，已有会话不受影响）。
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// 默认帧率。
    pub fn fps(&self) -> u8 {
        self.fps.load(Ordering::Relaxed)
    }

    /// 设置默认帧率（1..=60）。
    pub fn set_fps(&self, fps: u8) {
        self.fps.store(fps.clamp(1, 60), Ordering::Relaxed);
    }

    /// 默认 JPEG 质量。
    pub fn quality(&self) -> u8 {
        self.quality.load(Ordering::Relaxed)
    }

    /// 设置默认 JPEG 质量（10..=95）。
    pub fn set_quality(&self, quality: u8) {
        self.quality.store(quality.clamp(10, 95), Ordering::Relaxed);
    }

    /// 是否优先使用 DXGI 桌面复制采集。
    pub fn dxgi_capture(&self) -> bool {
        self.dxgi_capture.load(Ordering::Relaxed)
    }

    /// 设置是否优先使用 DXGI 桌面复制采集（对之后打开的会话与切换显示器生效）。
    pub fn set_dxgi_capture(&self, enabled: bool) {
        self.dxgi_capture.store(enabled, Ordering::Relaxed);
    }

    /// 当前采集选项（供会话创建采集源使用）。
    pub fn screen_capture_options(&self) -> ScreenCaptureOptions {
        ScreenCaptureOptions {
            prefer_dxgi: self.dxgi_capture(),
            ..Default::default()
        }
    }

    /// 是否启用自适应码率（对之后打开的会话生效）。
    pub fn adaptive_bitrate(&self) -> bool {
        self.adaptive_bitrate.load(Ordering::Relaxed)
    }

    /// 设置是否启用自适应码率（对之后打开的会话生效）。
    pub fn set_adaptive_bitrate(&self, enabled: bool) {
        self.adaptive_bitrate.store(enabled, Ordering::Relaxed);
    }

    /// 当前音频输入设备名称（空字符串表示系统声音环回）。
    pub fn audio_input(&self) -> String {
        self.audio_input
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 是否自动录制传入会话（对之后打开的会话生效）。
    pub fn auto_record_incoming(&self) -> bool {
        self.auto_record_incoming.load(Ordering::Relaxed)
    }

    /// 设置是否自动录制传入会话。
    pub fn set_auto_record_incoming(&self, enabled: bool) {
        self.auto_record_incoming.store(enabled, Ordering::Relaxed);
    }

    /// 传入会话期间是否移除桌面壁纸（对之后打开的会话生效）。
    pub fn remove_wallpaper_incoming(&self) -> bool {
        self.remove_wallpaper_incoming.load(Ordering::Relaxed)
    }

    /// 设置传入会话期间是否移除桌面壁纸。
    pub fn set_remove_wallpaper_incoming(&self, enabled: bool) {
        self.remove_wallpaper_incoming
            .store(enabled, Ordering::Relaxed);
    }

    /// 是否自动关闭不活跃的会话（参照 RustDesk `allow-auto-disconnect`）。
    pub fn auto_disconnect(&self) -> bool {
        self.auto_disconnect.load(Ordering::Relaxed)
    }

    /// 设置是否自动关闭不活跃的会话。
    pub fn set_auto_disconnect(&self, enabled: bool) {
        self.auto_disconnect.store(enabled, Ordering::Relaxed);
    }

    /// 自动断开不活跃会话的超时分钟数（已按 RustDesk 规则把 0 规范为 10）。
    pub fn auto_disconnect_timeout_minutes(&self) -> u64 {
        normalize_auto_disconnect_timeout(
            self.auto_disconnect_timeout_minutes.load(Ordering::Relaxed),
        )
    }

    /// 设置自动断开不活跃会话的超时分钟数。
    pub fn set_auto_disconnect_timeout_minutes(&self, minutes: u64) {
        self.auto_disconnect_timeout_minutes
            .store(minutes, Ordering::Relaxed);
    }

    /// 是否仅当主窗口打开时允许连接（参照 RustDesk `allow-only-conn-window-open`）。
    pub fn only_allow_conn_window_open(&self) -> bool {
        self.only_allow_conn_window_open.load(Ordering::Relaxed)
    }

    /// 设置是否仅当主窗口打开时允许连接。
    pub fn set_only_allow_conn_window_open(&self, enabled: bool) {
        self.only_allow_conn_window_open
            .store(enabled, Ordering::Relaxed);
    }

    /// 是否启用 RDP 会话共享（参照 RustDesk `share_rdp`）。
    pub fn share_rdp(&self) -> bool {
        self.share_rdp.load(Ordering::Relaxed)
    }

    /// 设置是否启用 RDP 会话共享。
    pub fn set_share_rdp(&self, enabled: bool) {
        self.share_rdp.store(enabled, Ordering::Relaxed);
    }

    /// 当前传入会话录像目录。
    pub fn recording_dir(&self) -> PathBuf {
        self.recording_dir
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 设置传入会话录像目录（空路径时回退到默认目录）。
    pub fn set_recording_dir(&self, dir: &Path) {
        let target = if dir.as_os_str().is_empty() {
            default_recording_dir()
        } else {
            dir.to_path_buf()
        };
        *self
            .recording_dir
            .write()
            .unwrap_or_else(|e| e.into_inner()) = target;
    }

    /// 设置音频输入设备；音频线程检测到变化后会释放旧采集器并按新设备重建。
    pub fn set_audio_input(&self, input: &str) {
        let mut guard = self.audio_input.write().unwrap_or_else(|e| e.into_inner());
        if guard.as_str() != input {
            *guard = input.to_string();
        }
    }

    /// 实际监听的控制端口。
    pub fn control_port(&self) -> u16 {
        self.control_port.load(Ordering::Relaxed)
    }

    fn set_control_port(&self, port: u16) {
        self.control_port.store(port, Ordering::Relaxed);
    }

    /// 当前活跃会话信息（无会话时为 `None`）。
    pub fn active(&self) -> Option<ActiveClient> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 实时切换当前会话的某一项权限；返回是否成功（无活跃会话时失败）。
    pub fn set_active_permission(&self, kind: PermissionKind, enabled: bool) -> bool {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        match active.as_ref() {
            Some(client) => {
                client.set_permission(kind, enabled);
                true
            }
            None => false,
        }
    }

    /// 是否已有主控端在线控制。
    pub fn is_busy(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// 认证失败限速器。
    pub fn auth_guard(&self) -> &AuthGuard {
        &self.auth_guard
    }

    /// 是否正在监听。
    pub fn is_listening(&self) -> bool {
        self.listening.load(Ordering::Relaxed)
    }

    fn set_listening(&self, v: bool) {
        self.listening.store(v, Ordering::Relaxed);
    }

    /// 累计完成的会话数。
    pub fn sessions_total(&self) -> u64 {
        self.sessions_total.load(Ordering::Relaxed)
    }

    /// 尝试占位一个控制会话：已有会话时不成功返回 `None`。
    ///
    /// 返回的 [`SessionGuard`] 在 drop 时自动释放占位。
    pub fn try_begin_session(
        self: &Arc<Self>,
        name: String,
        addr: SocketAddr,
    ) -> Option<SessionGuard> {
        let permissions = self.default_permissions();
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.is_some() {
            return None;
        }
        let client = ActiveClient::new(name, addr, permissions);
        *active = Some(client.clone());
        drop(active);
        self.sessions_total.fetch_add(1, Ordering::Relaxed);
        Some(SessionGuard {
            state: Arc::clone(self),
            active_snapshot: Some(client),
            registered: true,
        })
    }

    /// 为端口转发/RDP 隧道建立附加登录会话：已有活跃会话时允许并存，
    /// 权限初始值复制当前活跃会话，但不占用单会话控制槽且不覆盖活跃会话快照。
    ///
    /// 返回的守卫 drop 时不会清理已有活跃会话；若当前无活跃会话则按普通会话登记。
    pub fn try_begin_tunnel_session(
        self: &Arc<Self>,
        name: String,
        addr: SocketAddr,
    ) -> Option<SessionGuard> {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = active.as_ref() {
            let permissions = existing.permissions();
            let client = ActiveClient::new(name, addr, permissions);
            return Some(SessionGuard {
                state: Arc::clone(self),
                active_snapshot: Some(client),
                registered: false,
            });
        }
        drop(active);
        self.try_begin_session(name, addr)
    }

    fn end_session(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.set_chat_sender(None);
        self.set_switch_back_sender(None);
    }
}

/// 会话占位守卫：drop 时释放被控端的“忙碌”状态。
pub struct SessionGuard {
    state: Arc<HostState>,
    active_snapshot: Option<ActiveClient>,
    /// 是否占用并负责释放全局活跃会话槽（附加隧道会话为 false）
    registered: bool,
}

impl SessionGuard {
    /// 本会话的活跃客户端信息（用于推流线程更新实时统计）。
    pub fn client(&self) -> ActiveClient {
        self.active_snapshot
            .clone()
            .expect("SessionGuard 创建时必然有活跃客户端")
    }

    /// 本会话权限的共享句柄（会话线程实时读取，被控端界面可修改）。
    pub fn permissions(&self) -> Arc<RwLock<Permissions>> {
        self.client().permissions_handle()
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if self.registered {
            self.state.end_session();
        }
    }
}

/// 被控端服务：负责监听端口并为每个连接派生会话线程。
pub struct HostService {
    state: Arc<HostState>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    local_addr: SocketAddr,
}

impl HostService {
    /// 启动被控端服务：绑定 `0.0.0.0:control_port` 并开始接受连接。
    pub fn start(config: HostConfig, backend: Arc<dyn HostBackend>) -> io::Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", config.control_port))?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let state = Arc::new(HostState::new(
            &config.device_id,
            &config.hostname,
            local_addr.port(),
            "",
            config.fps,
            config.quality,
            config.receive_dir.clone(),
        ));
        state.set_control_port(local_addr.port());
        state.set_dxgi_capture(config.dxgi_capture);
        state.set_adaptive_bitrate(config.adaptive_bitrate);
        state.set_audio_input(&config.audio_input);
        state.set_auto_record_incoming(config.auto_record_incoming);
        state.set_remove_wallpaper_incoming(config.remove_wallpaper_incoming);
        state.set_auto_disconnect(config.auto_disconnect);
        state.set_auto_disconnect_timeout_minutes(config.auto_disconnect_timeout_minutes);
        state.set_only_allow_conn_window_open(config.only_allow_conn_window_open);
        state.set_share_rdp(config.share_rdp);
        state.set_recording_dir(&config.recording_dir);
        state.set_encryption(config.encryption);
        state.set_totp_secret(&config.totp_secret);
        state.set_enable_trusted_devices(config.enable_trusted_devices);
        state.set_trusted_clients(config.trusted_clients.clone());
        // 一次性密码按配置字符集与长度生成；永久密码来自兼容字段 `password`
        state.set_allow_numeric_one_time_password(config.allow_numeric_one_time_password);
        state.set_one_time_password_len(config.one_time_password_len);
        state.set_permanent_password(&config.password);
        state.set_verification(config.verification);
        state.set_approval_mode(config.approval_mode);
        state.set_default_permissions(config.permissions);
        state.set_ip_rules(config.ip_whitelist.clone(), config.ip_blacklist.clone());
        state.set_id_whitelist(config.id_whitelist.clone());
        state.set_identity_secret(&config.identity_secret_hex);
        state.set_listening(true);

        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let join = thread::Builder::new()
            .name("restdesk-host-accept".to_string())
            .spawn(move || accept_loop(listener, thread_state, backend, thread_stop))?;

        Ok(Self {
            state,
            stop,
            join: Some(join),
            local_addr,
        })
    }

    /// 对外状态（可跨线程共享，UI 轮询用）。
    pub fn state(&self) -> Arc<HostState> {
        Arc::clone(&self.state)
    }

    /// 实际监听地址。
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 服务是否仍在运行。
    pub fn is_running(&self) -> bool {
        self.join.is_some() && !self.stop.load(Ordering::Relaxed)
    }

    /// 停止服务并等待监听线程退出（幂等）。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.state.set_listening(false);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for HostService {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 接受连接的循环（非阻塞 accept + 短睡眠轮询停止标志）。
fn accept_loop(
    listener: TcpListener,
    state: Arc<HostState>,
    backend: Arc<dyn HostBackend>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, peer)) => {
                // 显式恢复阻塞模式，避免不同平台 accept 出的套接字继承非阻塞属性
                let _ = stream.set_nonblocking(false);
                let state = Arc::clone(&state);
                let backend = Arc::clone(&backend);
                let spawn = thread::Builder::new()
                    .name(format!("restdesk-session-{peer}"))
                    .spawn(move || {
                        let conn = match restdesk_transport::Conn::new(stream) {
                            Ok(c) => c,
                            Err(e) => {
                                log::warn!("封装连接失败: {e}");
                                return;
                            }
                        };
                        handle_connection(conn, peer, state, backend);
                    });
                if let Err(e) = spawn {
                    log::error!("创建会话线程失败: {e}");
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(40));
            }
            Err(e) => {
                log::warn!("accept 出错: {e}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    state.set_listening(false);
    log::debug!("被控端监听线程已退出");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip(last: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, last))
    }

    #[test]
    fn 随机密码默认使用字母数字且数字模式仅含数字() {
        for _ in 0..50 {
            let p = random_password();
            assert_eq!(p.len(), 6, "密码 {p} 长度不对");
            assert!(
                p.bytes().all(|b| AUTO_PASSWORD_CHARS.contains(&b)),
                "密码 {p} 不在 RustDesk 默认字符集内"
            );
            let n = random_password_with_mode(8, true);
            assert_eq!(n.len(), 8);
            assert!(n.bytes().all(|b| b.is_ascii_digit()), "密码 {n} 含非数字");
        }
    }

    #[test]
    fn 轮换一次性密码始终与旧密码不同() {
        let state = HostState::new(
            "880012",
            "测试主机",
            21118,
            "123456",
            15,
            70,
            PathBuf::from("."),
        );
        let mut prev = state.one_time_password();
        for _ in 0..100 {
            let next = state.refresh_password();
            assert_ne!(next, prev, "轮换后密码不应与旧密码相同");
            assert_eq!(next.len(), 6);
            prev = next;
        }
    }

    #[test]
    fn 受信任设备令牌校验与过期清理() {
        let state = HostState::new(
            "880012",
            "测试主机",
            21118,
            "123456",
            15,
            70,
            PathBuf::from("."),
        );
        let token = "plain-token-123";
        let now = 1_800_000_000u64;
        let rec = TrustedClient {
            device_id: "111222333".into(),
            name: "主控端".into(),
            token_hash: sha256_hex(token),
            expires_at: now + 100,
        };
        state.add_trusted_client(rec.clone());
        assert_eq!(state.take_pending_trusted_clients(), vec![rec.clone()]);
        assert!(state.is_trusted_client("111222333", token, now));
        assert!(!state.is_trusted_client("111222333", "wrong", now));
        assert!(!state.is_trusted_client("999999999", token, now));
        // 过期后不再受信任并被清理
        assert!(!state.is_trusted_client("111222333", token, now + 101));
        assert!(state.trusted_clients().is_empty());
        // 同设备再次授予会替换旧记录
        state.add_trusted_client(rec.clone());
        let newer = TrustedClient {
            token_hash: sha256_hex("new-token"),
            expires_at: now + 200,
            ..rec
        };
        state.add_trusted_client(newer);
        assert_eq!(state.trusted_clients().len(), 1);
        assert!(state.is_trusted_client("111222333", "new-token", now + 150));
    }

    #[test]
    fn 连续失败五次触发锁定且过期后解锁() {
        let guard = AuthGuard::new();
        let t0 = Instant::now();
        let attacker = ip(10);
        assert!(!guard.is_locked(attacker, t0));
        for i in 0..4 {
            guard.record_failure(attacker, t0);
            assert!(
                !guard.is_locked(attacker, t0),
                "第 {} 次失败后不应锁定",
                i + 1
            );
        }
        guard.record_failure(attacker, t0);
        assert!(guard.is_locked(attacker, t0), "第 5 次失败后应锁定");
        // 其他 IP 不受影响
        assert!(!guard.is_locked(ip(11), t0));
        // 锁定期间内仍锁定，到期后解锁
        assert!(guard.is_locked(attacker, t0 + AUTH_LOCK_DURATION - Duration::from_millis(1)));
        assert!(!guard.is_locked(attacker, t0 + AUTH_LOCK_DURATION));
        assert_eq!(guard.tracked_ips(), 1);
    }

    #[test]
    fn 认证成功清除失败记录() {
        let guard = AuthGuard::new();
        let t0 = Instant::now();
        let u = ip(20);
        for _ in 0..4 {
            guard.record_failure(u, t0);
        }
        guard.record_success(u);
        assert_eq!(guard.tracked_ips(), 0);
        // 清除后再失败一次不应立即锁定（计数已清零）
        guard.record_failure(u, t0);
        assert!(!guard.is_locked(u, t0));
    }

    #[test]
    fn 失败计数超过统计窗口后重新计数() {
        let guard = AuthGuard::new();
        let t0 = Instant::now();
        let u = ip(30);
        for _ in 0..4 {
            guard.record_failure(u, t0);
        }
        let later = t0 + AUTH_FAILURE_WINDOW + Duration::from_secs(1);
        guard.record_failure(u, later);
        assert!(!guard.is_locked(u, later), "跨窗口后应重新计数，不应锁定");
        // 再连续失败 4 次（总计 5 次）才锁定
        for _ in 0..4 {
            guard.record_failure(u, later);
        }
        assert!(guard.is_locked(u, later));
    }

    #[test]
    fn 限速表过大时会清理过期条目() {
        let guard = AuthGuard::new();
        let t0 = Instant::now();
        // 写入 520 个 IP 的旧记录
        for i in 0..520u32 {
            let ip = IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + i));
            guard.record_failure(ip, t0);
        }
        assert_eq!(guard.tracked_ips(), 520);
        // 很久之后再记录一个新 IP，触发清理
        let later = t0 + AUTH_FAILURE_WINDOW + Duration::from_secs(10);
        guard.record_failure(ip(99), later);
        assert!(
            guard.tracked_ips() <= 2,
            "过期条目应被清理，剩余 {}",
            guard.tracked_ips()
        );
    }

    #[test]
    fn id白名单空列表放行且支持通配符和裸设备码() {
        let state = HostState::new("123456789", "PC", 21118, "", 15, 70, PathBuf::from("."));
        let t0 = Instant::now();
        let peer = ip(50);
        // 空名单不限制，空设备码也放行
        assert!(state.verify_id_whitelist("", peer, t0).is_ok());
        assert!(state.verify_id_whitelist("987654321", peer, t0).is_ok());

        state.set_id_whitelist(vec![
            " 123456789 ".into(),
            "abc*".into(),
            "192.168.?".into(),
            "".into(),
            "   ".into(),
        ]);
        assert_eq!(state.id_whitelist(), vec!["123456789", "abc*", "192.168.?"]);
        assert!(state.verify_id_whitelist("123456789", peer, t0).is_ok());
        assert!(
            state
                .verify_id_whitelist("123456789@example.com:21116", peer, t0)
                .is_ok()
        );
        assert!(state.verify_id_whitelist("ABCDEF", peer, t0).is_ok());
        assert!(state.verify_id_whitelist("192.168.5", peer, t0).is_ok());
        assert_eq!(
            state.verify_id_whitelist("987654321", peer, t0),
            Err(AuthFail::IdNotAllowed)
        );
        // 清空后重新放行
        state.set_id_whitelist(Vec::new());
        assert!(state.verify_id_whitelist("987654321", peer, t0).is_ok());
    }

    #[test]
    fn id白名单拒绝次数触发独立限流且认证成功或衰减后清除() {
        let guard = IdWhitelistGuard::new();
        let t0 = Instant::now();
        let attacker = ip(51);
        // 同一分钟前 7 次拒绝正常返回拒绝原因
        for _ in 0..MAX_ID_WHITELIST_FAILURES_PER_MINUTE + 1 {
            assert!(guard.check(attacker, t0).is_ok());
            guard.record_failure(attacker, t0);
        }
        // 第 8 次尝试在匹配前被限流
        assert_eq!(guard.check(attacker, t0), Err(AuthFail::TooManyAttempts));
        // 其他地址不受影响
        assert!(guard.check(ip(52), t0).is_ok());
        // 过一分钟进入新窗口后可继续（累计次数仍未超过 30）
        let later = t0 + Duration::from_secs(61);
        assert!(guard.check(attacker, later).is_ok());
        guard.record_failure(attacker, later);
        // 累计超过 30 次后拒绝：先累计 4 个完整分钟窗口（28 次）
        guard.clear(attacker);
        let mut t = later;
        for _ in 0..4 {
            for _ in 0..(MAX_ID_WHITELIST_FAILURES_PER_MINUTE + 1) {
                assert!(guard.check(attacker, t).is_ok());
                guard.record_failure(attacker, t);
            }
            t += Duration::from_secs(61);
        }
        // 第 5 个分钟窗口再失败 3 次，累计 31 次；下一次检查即按“次数过多”限流
        for _ in 0..3 {
            assert!(guard.check(attacker, t).is_ok());
            guard.record_failure(attacker, t);
        }
        assert_eq!(guard.check(attacker, t), Err(AuthFail::TooManyAttempts));
        // 10 分钟无新失败后衰减清零
        let decayed = t + ID_WHITELIST_FAILURE_DECAY;
        assert!(guard.check(attacker, decayed).is_ok());
    }

    #[test]
    fn id白名单认证成功后清除失败计数() {
        let state = HostState::new("123456789", "PC", 21118, "", 15, 70, PathBuf::from("."));
        state.set_id_whitelist(vec!["123456789".into()]);
        let t0 = Instant::now();
        let attacker = ip(53);
        for _ in 0..MAX_ID_WHITELIST_FAILURES_PER_MINUTE + 1 {
            assert_eq!(
                state.verify_id_whitelist("987654321", attacker, t0),
                Err(AuthFail::IdNotAllowed)
            );
        }
        assert_eq!(
            state.verify_id_whitelist("987654321", attacker, t0),
            Err(AuthFail::TooManyAttempts)
        );
        state.clear_id_whitelist_failures(attacker);
        assert_eq!(
            state.verify_id_whitelist("987654321", attacker, t0),
            Err(AuthFail::IdNotAllowed)
        );
    }

    #[test]
    fn 关闭受信任设备后已有令牌失效且不再记录新设备() {
        let state = HostState::new("123456789", "PC", 21118, "", 15, 70, PathBuf::from("."));
        let now = current_unix_secs();
        let token = "trusted-token";
        let record = TrustedClient {
            device_id: "111222333".into(),
            name: "主控端".into(),
            token_hash: sha256_hex(token),
            expires_at: now + 3600,
        };
        assert!(state.enable_trusted_devices());
        state.add_trusted_client(record.clone());
        assert!(state.is_trusted_client("111222333", token, now));

        // 关闭后立即清空已有记录且忽略令牌
        state.set_enable_trusted_devices(false);
        assert!(!state.enable_trusted_devices());
        assert!(state.trusted_clients().is_empty());
        assert!(!state.is_trusted_client("111222333", token, now));
        state.add_trusted_client(record.clone());
        assert!(state.trusted_clients().is_empty());
        state.set_trusted_clients(vec![record.clone()]);
        assert!(state.trusted_clients().is_empty());

        // 重新开启后不会恢复旧令牌，需要重新验证并记住设备
        state.set_enable_trusted_devices(true);
        assert!(!state.is_trusted_client("111222333", token, now));
        state.add_trusted_client(record.clone());
        assert!(state.is_trusted_client("111222333", token, now));
    }

    #[test]
    fn 状态密码与帧率画质设置() {
        let state = HostState::new("123456789", "PC", 21118, "", 15, 70, PathBuf::from("."));
        assert_eq!(state.one_time_password().len(), 6);
        assert_eq!(state.permanent_password(), "");
        // 一次性密码与永久密码独立；旧接口 set_password 指向永久密码
        assert!(state.set_password("  abcd1234  "));
        assert_eq!(state.permanent_password(), "abcd1234");
        assert_ne!(state.one_time_password(), "abcd1234");
        // 非法长度被拒绝且不改变原密码
        assert!(!state.set_password("abc"));
        assert!(!state.set_password("12345"));
        assert!(!state.set_password(&"x".repeat(65)));
        assert_eq!(state.permanent_password(), "abcd1234");
        // 空白永久密码表示清除
        assert!(state.set_password("   "));
        assert_eq!(state.permanent_password(), "");

        let new_pwd = state.refresh_password();
        assert_eq!(new_pwd.len(), 6);
        assert_eq!(state.one_time_password(), new_pwd);
        // 一次性密码长度 6/8/10 与非法值回退（默认字母数字模式）
        for len in [6u8, 8, 10] {
            let p = state.set_one_time_password_len(len);
            assert_eq!(p.len(), len as usize);
            assert!(p.bytes().all(|b| AUTO_PASSWORD_CHARS.contains(&b)));
            assert_eq!(state.one_time_password_len(), len);
        }
        // 参照 RustDesk allow-numeric-one-time-password：开启后仅生成数字，关闭后恢复字母数字
        assert!(!state.allow_numeric_one_time_password());
        let numeric = state.set_allow_numeric_one_time_password(true);
        assert!(state.allow_numeric_one_time_password());
        assert_eq!(numeric.len(), 10);
        assert!(numeric.bytes().all(|b| b.is_ascii_digit()));
        let letters = state.set_allow_numeric_one_time_password(false);
        assert!(!state.allow_numeric_one_time_password());
        assert!(letters.bytes().all(|b| AUTO_PASSWORD_CHARS.contains(&b)));
        assert_eq!(state.set_one_time_password_len(7).len(), 6);
        assert_eq!(state.one_time_password_len(), 6);

        state.set_paused(true);
        assert!(state.is_paused());
        state.set_paused(false);
        assert!(!state.is_paused());

        state.set_fps(0);
        assert_eq!(state.fps(), 1);
        state.set_fps(200);
        assert_eq!(state.fps(), 60);
        state.set_fps(20);
        assert_eq!(state.fps(), 20);

        state.set_quality(0);
        assert_eq!(state.quality(), 10);
        state.set_quality(200);
        assert_eq!(state.quality(), 95);
        state.set_quality(80);
        assert_eq!(state.quality(), 80);

        assert_eq!(state.control_port(), 21118);
        assert!(!state.is_listening());
        assert_eq!(state.sessions_total(), 0);
        assert!(state.active().is_none());
        assert!(!state.is_busy());
    }

    #[test]
    fn 密码验证方式控制一次性与永久密码() {
        use restdesk_protocol::auth::compute_hmac_hex;
        let state = HostState::new(
            "123456789",
            "PC",
            21118,
            "654321",
            15,
            70,
            PathBuf::from("."),
        );
        assert!(state.set_password("perm-secret"));
        let nonce = "aabbcc";
        let one_hmac = compute_hmac_hex("654321", nonce);
        let perm_hmac = compute_hmac_hex("perm-secret", nonce);
        // 默认 Both：两者均可，且能区分类型并返回对应明文口令
        assert_eq!(
            state.verify_password_hmac(&one_hmac, nonce),
            Some((PasswordKind::OneTime, "654321".to_string()))
        );
        assert_eq!(
            state.verify_password_hmac(&perm_hmac, nonce),
            Some((PasswordKind::Permanent, "perm-secret".to_string()))
        );
        // 仅一次性
        state.set_verification(VerificationMethod::OneTime);
        assert!(state.verify_password_hmac(&one_hmac, nonce).is_some());
        assert!(state.verify_password_hmac(&perm_hmac, nonce).is_none());
        // 仅永久
        state.set_verification(VerificationMethod::Permanent);
        assert!(state.verify_password_hmac(&one_hmac, nonce).is_none());
        assert!(state.verify_password_hmac(&perm_hmac, nonce).is_some());
        // 未设置永久密码时仅永久模式全部拒绝
        assert!(state.set_password(""));
        assert!(state.verify_password_hmac(&perm_hmac, nonce).is_none());
        // 错误密码始终拒绝
        state.set_verification(VerificationMethod::Both);
        let bad = compute_hmac_hex("wrong", nonce);
        assert!(state.verify_password_hmac(&bad, nonce).is_none());
    }

    #[test]
    fn 审批等待可由操作者接受拒绝或超时() {
        let state = Arc::new(HostState::new(
            "123456789",
            "PC",
            21118,
            "123456",
            15,
            70,
            PathBuf::from("."),
        ));
        let addr: SocketAddr = "192.168.1.8:5000".parse().unwrap();
        let wait = state.begin_approval("Alice".into(), addr).unwrap();
        let token = wait.token();
        let pending = state.pending_approval().expect("应有待审批请求");
        assert_eq!(pending.token, token);
        assert_eq!(pending.client_name, "Alice");
        assert_eq!(pending.addr, addr);
        // 等待期间不允许第二个审批请求
        assert!(state.begin_approval("Bob".into(), addr).is_err());
        assert!(state.respond_approval(token, true));
        assert_eq!(wait.wait_timeout(Duration::from_secs(1)), Some(true));
        assert!(state.pending_approval().is_none());

        // 拒绝
        let wait2 = state.begin_approval("Bob".into(), addr).unwrap();
        assert!(state.respond_approval(wait2.token(), false));
        assert_eq!(wait2.wait_timeout(Duration::from_secs(1)), Some(false));
        assert!(state.pending_approval().is_none());

        // 超时
        let wait3 = state.begin_approval("Carol".into(), addr).unwrap();
        assert_eq!(wait3.wait_timeout(Duration::from_millis(10)), None);
        assert!(state.pending_approval().is_none());

        // 过期 token 与不存在的 token 应答失败
        assert!(!state.respond_approval(9999, true));
        let wait4 = state.begin_approval("Dave".into(), addr).unwrap();
        drop(wait4);
        assert!(state.pending_approval().is_none());
    }

    #[test]
    fn 语音通话请求待接听应答与挂断状态切换() {
        use std::sync::Arc;
        let state = Arc::new(HostState::new(
            "123456789",
            "PC",
            21118,
            "123456",
            15,
            70,
            PathBuf::from("."),
        ));
        assert!(state.pending_voice_call().is_none());
        assert!(!state.is_voice_call_active());

        state.begin_voice_call(1001);
        let pending = state.pending_voice_call().expect("应有待接听请求");
        assert_eq!(pending.req_timestamp, 1001);
        // 重复应答应被忽略
        assert!(state.respond_voice_call(false));
        assert!(!state.respond_voice_call(true));
        assert_eq!(state.take_voice_call_decision(), Some((1001, false)));
        assert!(state.pending_voice_call().is_none());
        assert!(!state.is_voice_call_active());

        // 接受后进入通话中
        state.begin_voice_call(1002);
        assert!(state.respond_voice_call(true));
        assert_eq!(state.take_voice_call_decision(), Some((1002, true)));
        assert!(state.is_voice_call_active());

        // 挂断后清空待接听与激活状态
        state.begin_voice_call(1003);
        state.stop_voice_call();
        assert!(state.pending_voice_call().is_none());
        assert!(!state.is_voice_call_active());
        assert_eq!(state.take_voice_call_decision(), None);
    }

    #[test]
    fn 会话权限默认值与实时切换() {
        let state = Arc::new(HostState::new(
            "123456789",
            "PC",
            21118,
            "123456",
            15,
            70,
            PathBuf::from("."),
        ));
        let mut perms = Permissions::all();
        perms.set(PermissionKind::Clipboard, false);
        state.set_default_permissions(perms);
        let guard = state
            .try_begin_session("主控端".into(), "192.168.1.9:1".parse().unwrap())
            .unwrap();
        assert!(!guard.client().permissions().clipboard);
        assert!(guard.client().permissions().file_transfer);
        let handle = guard.permissions();
        // 被控端本机实时切换权限，会话共享句柄立即生效
        assert!(state.set_active_permission(PermissionKind::FileTransfer, false));
        assert!(!handle.read().unwrap().file_transfer);
        assert!(state.set_active_permission(PermissionKind::Clipboard, true));
        assert!(handle.read().unwrap().clipboard);
        drop(guard);
        assert!(!state.set_active_permission(PermissionKind::Clipboard, true));
    }

    #[test]
    fn ip_黑白名单过滤() {
        let state = HostState::new(
            "123456789",
            "PC",
            21118,
            "123456",
            15,
            70,
            PathBuf::from("."),
        );
        assert!(state.is_ip_allowed(ip(10)));
        state.set_ip_rules(vec!["192.168.1.0/24".into()], vec!["192.168.1.99".into()]);
        assert!(state.is_ip_allowed(ip(10)));
        assert!(!state.is_ip_allowed(ip(99)));
        assert!(!state.is_ip_allowed("10.0.0.1".parse().unwrap()));
        state.set_ip_rules(Vec::new(), vec!["192.168.1.*".into()]);
        assert!(!state.is_ip_allowed(ip(10)));
        assert!(state.is_ip_allowed("10.0.0.1".parse().unwrap()));
    }

    #[test]
    fn 会话占位互斥且守卫释放后可再次占位() {
        let state = Arc::new(HostState::new(
            "111111111",
            "PC",
            21118,
            "123456",
            15,
            70,
            PathBuf::from("."),
        ));
        let addr: SocketAddr = "192.168.1.50:50000".parse().unwrap();
        let Some(guard) = state.try_begin_session("主控端".into(), addr) else {
            panic!("首次占位应成功");
        };
        assert!(state.is_busy());
        assert_eq!(state.sessions_total(), 1);
        let active = state.active().unwrap();
        assert_eq!(active.name, "主控端");
        assert_eq!(active.addr, addr);
        assert_eq!(guard.client().name, "主控端");
        // 已有会话时再次占位失败
        assert!(state.try_begin_session("另一个".into(), addr).is_none());
        // 释放后可再次占位
        drop(guard);
        assert!(!state.is_busy());
        let guard2 = state.try_begin_session("新主控端".into(), addr);
        assert!(guard2.is_some());
        drop(guard2);
        assert_eq!(state.sessions_total(), 2);
    }

    #[test]
    fn 活跃客户端帧率换算() {
        let c = ActiveClient::new(
            "x".into(),
            "127.0.0.1:1".parse().unwrap(),
            Permissions::all(),
        );
        assert_eq!(c.frames.load(Ordering::Relaxed), 0);
        assert_eq!(c.bytes.load(Ordering::Relaxed), 0);
        assert_eq!(c.fps(), 0.0);
        c.fps_x10.store(155, Ordering::Relaxed);
        assert!((c.fps() - 15.5).abs() < 1e-6);
    }

    #[test]
    fn 配置默认值正确() {
        let cfg = HostConfig::new("123456789", "PC", 21118);
        assert_eq!(cfg.control_port, 21118);
        assert_eq!(cfg.fps, DEFAULT_FPS);
        assert_eq!(cfg.quality, DEFAULT_QUALITY);
        assert!(cfg.dxgi_capture, "默认应优先使用 DXGI 采集");
        // 默认不设置永久密码，一次性密码由被控端启动时随机生成
        assert!(cfg.password.is_empty());
        assert_eq!(cfg.one_time_password_len, 6);
        assert!(!cfg.allow_numeric_one_time_password);
        assert_eq!(cfg.approval_mode, ApprovalMode::Password);
        assert_eq!(cfg.permissions, Permissions::all());
        assert_eq!(
            cfg.receive_dir.file_name().and_then(|s| s.to_str()),
            Some("RustDeskLocal")
        );
    }

    #[test]
    fn 活跃客户端的隐私屏标志与最近接收文件() {
        let c = ActiveClient::new(
            "x".into(),
            "127.0.0.1:1".parse().unwrap(),
            Permissions::all(),
        );
        assert!(!c.is_privacy_on());
        c.set_privacy(true);
        assert!(c.is_privacy_on());
        c.set_privacy(false);
        assert!(!c.is_privacy_on());

        let state = HostState::new(
            "123456789",
            "PC",
            21118,
            "",
            15,
            70,
            PathBuf::from(r"D:\recv"),
        );
        assert_eq!(state.receive_dir(), Path::new(r"D:\recv"));
        assert!(state.last_received_file().is_none());
        state.record_received_file(r"D:\recv\a.txt");
        assert_eq!(
            state.last_received_file().as_deref(),
            Some(r"D:\recv\a.txt")
        );
    }

    /// 记录创建采集源时收到的 DXGI 偏好选项。
    #[derive(Default)]
    struct OptionsRecordingBackend {
        prefers: Mutex<Vec<bool>>,
    }

    impl HostBackend for OptionsRecordingBackend {
        fn create_screen(&self) -> Result<Box<dyn ScreenSource>, PlatformError> {
            Err(PlatformError::Unsupported("测试仅通过带选项入口创建"))
        }

        fn create_screen_with_options(
            &self,
            options: ScreenCaptureOptions,
        ) -> Result<Box<dyn ScreenSource>, PlatformError> {
            self.prefers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(options.prefer_dxgi);
            Ok(Box::new(restdesk_platform::SyntheticScreenSource::new(
                32, 18,
            )))
        }

        fn create_screen_for_with_options(
            &self,
            index: u32,
            options: ScreenCaptureOptions,
        ) -> Result<Box<dyn ScreenSource>, PlatformError> {
            assert_eq!(index, 0);
            self.prefers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(options.prefer_dxgi);
            Ok(Box::new(restdesk_platform::SyntheticScreenSource::new(
                32, 18,
            )))
        }

        fn create_input(&self) -> Box<dyn InputSink> {
            Box::new(restdesk_platform::NullInputSink)
        }

        fn create_clipboard(&self) -> Box<dyn ClipboardAccess> {
            Box::new(restdesk_platform::MemoryClipboard::default())
        }

        fn create_privacy(&self) -> Box<dyn PrivacyShield> {
            restdesk_platform::create_privacy_shield()
        }

        fn list_displays(&self) -> Vec<DisplayInfo> {
            vec![DisplayInfo {
                index: 0,
                name: "显示器 1".into(),
                width: 32,
                height: 18,
                origin_x: 0,
                origin_y: 0,
                primary: true,
            }]
        }
    }

    #[test]
    fn 采集选项透传到单屏_全屏与会话状态() {
        let backend = OptionsRecordingBackend::default();
        backend
            .create_screen_with_options(ScreenCaptureOptions {
                prefer_dxgi: false,
                ..Default::default()
            })
            .unwrap();
        backend
            .create_screen_for_with_options(
                0,
                ScreenCaptureOptions {
                    prefer_dxgi: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let merged = backend
            .create_all_screens_with_options(ScreenCaptureOptions {
                prefer_dxgi: false,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(merged.dimensions(), (32, 18));
        assert_eq!(
            *backend.prefers.lock().unwrap_or_else(|e| e.into_inner()),
            vec![false, true, false]
        );

        let state = HostState::new("123456789", "PC", 21118, "", 15, 70, PathBuf::from("."));
        assert!(state.dxgi_capture());
        assert!(state.screen_capture_options().prefer_dxgi);
        state.set_dxgi_capture(false);
        assert!(!state.dxgi_capture());
        assert!(!state.screen_capture_options().prefer_dxgi);
    }

    #[test]
    fn 被控端启动时应用配置中的_dxgi_采集开关() {
        let mut cfg = HostConfig::new("123456789", "PC", 0);
        cfg.dxgi_capture = false;
        let svc = HostService::start(cfg, Arc::new(OptionsRecordingBackend::default())).unwrap();
        assert!(!svc.state().dxgi_capture());
        assert!(!svc.state().screen_capture_options().prefer_dxgi);
    }

    #[test]
    fn 被控端启动时应用自适应码率开关() {
        let cfg = HostConfig::new("123456789", "PC", 0);
        assert!(cfg.adaptive_bitrate, "默认应开启自适应码率");
        let svc = HostService::start(cfg, Arc::new(OptionsRecordingBackend::default())).unwrap();
        assert!(svc.state().adaptive_bitrate());

        let mut cfg = HostConfig::new("123456789", "PC", 0);
        cfg.adaptive_bitrate = false;
        let svc = HostService::start(cfg, Arc::new(OptionsRecordingBackend::default())).unwrap();
        assert!(!svc.state().adaptive_bitrate());
    }

    #[test]
    fn 被控端启动时应用音频输入设备并可热更新() {
        let cfg = HostConfig::new("123456789", "PC", 0);
        assert!(cfg.audio_input.is_empty(), "默认应采集系统声音环回");
        let mut cfg = cfg;
        cfg.audio_input = "测试麦克风".to_string();
        let svc = HostService::start(cfg, Arc::new(OptionsRecordingBackend::default())).unwrap();
        assert_eq!(svc.state().audio_input(), "测试麦克风");
        svc.state().set_audio_input("");
        assert!(svc.state().audio_input().is_empty());
    }

    #[test]
    fn 被控端启动时应用传入会话自动录制设置并可热更新() {
        let cfg = HostConfig::new("123456789", "PC", 0);
        assert!(!cfg.auto_record_incoming, "默认不自动录制传入会话");
        assert!(!cfg.remove_wallpaper_incoming, "默认不隐藏传入会话桌面壁纸");
        assert!(!cfg.auto_disconnect, "默认不自动关闭不活跃会话");
        assert_eq!(cfg.auto_disconnect_timeout_minutes, 10);
        assert!(!cfg.only_allow_conn_window_open);
        assert_eq!(normalize_auto_disconnect_timeout(0), 10);
        assert_eq!(normalize_auto_disconnect_timeout(25), 25);
        assert_eq!(cfg.recording_dir, default_recording_dir());
        let mut cfg = cfg;
        cfg.auto_record_incoming = true;
        cfg.remove_wallpaper_incoming = true;
        cfg.auto_disconnect = true;
        cfg.auto_disconnect_timeout_minutes = 30;
        cfg.only_allow_conn_window_open = true;
        cfg.recording_dir = PathBuf::from(r"C:\Temp\RustDeskLocal-rec");
        let svc = HostService::start(cfg, Arc::new(OptionsRecordingBackend::default())).unwrap();
        assert!(svc.state().auto_record_incoming());
        assert!(svc.state().remove_wallpaper_incoming());
        assert!(svc.state().auto_disconnect());
        assert_eq!(svc.state().auto_disconnect_timeout_minutes(), 30);
        assert!(svc.state().only_allow_conn_window_open());
        assert_eq!(
            svc.state().recording_dir(),
            PathBuf::from(r"C:\Temp\RustDeskLocal-rec")
        );
        svc.state().set_auto_record_incoming(false);
        assert!(!svc.state().auto_record_incoming());
        svc.state().set_remove_wallpaper_incoming(false);
        assert!(!svc.state().remove_wallpaper_incoming());
        svc.state().set_auto_disconnect(false);
        assert!(!svc.state().auto_disconnect());
        svc.state().set_only_allow_conn_window_open(false);
        assert!(!svc.state().only_allow_conn_window_open());
        svc.state().set_auto_disconnect_timeout_minutes(0);
        assert_eq!(svc.state().auto_disconnect_timeout_minutes(), 10);
        // 空目录回退到默认录像目录
        svc.state().set_recording_dir(Path::new(""));
        assert_eq!(svc.state().recording_dir(), default_recording_dir());
    }
}
