//! 主应用：本机被控页、局域网设备页、设置页、连接对话框与远程会话切换。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Frame, Id, Margin, RichText, Stroke};
use restdesk_client::{ClientSession, ConnectError, ConnectOptions};
use restdesk_host::{ChatLogEntry, HostConfig, HostService, SystemBackend};
use restdesk_protocol::{
    ApprovalMode, DEFAULT_CONTROL_PORT, EncryptionMode, PermissionKind, Permissions,
    VerificationMethod, normalize_ip_rules, parse_ip_rule,
};
use restdesk_transport::discovery::{
    self, DeviceBook, DeviceEntry, DiscoveryConfig, DiscoveryHandle, start_discovery,
};

use crate::config::AppConfig;
use crate::system_integration::{self, Tray, TrayCommand};
use crate::ui::session_view::{SessionAction, SessionView};
use crate::ui::theme::{self, colors};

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
    /// 本次连接的加密要求
    encryption: EncryptionMode,
    /// 上次连接失败的原因
    error: Option<String>,
    /// 是否正在后台连接中
    busy: bool,
}

/// 后台连接线程的接收端。
struct PendingConnect {
    rx: Receiver<Result<ClientSession, ConnectError>>,
    /// 本次连接的目标地址（成功后写入最近连接）
    addr: String,
}

/// 底部短暂提示。
struct Toast {
    text: String,
    is_error: bool,
    until: Instant,
}

/// 解析用户输入的设备地址：`IP`、`IP:端口` 或 `localhost[:端口]`。
///
/// 未指定端口时使用 `default_port`；只支持 IPv4（局域网场景）。
pub fn parse_target(text: &str, default_port: u16) -> Result<SocketAddr, String> {
    let s = text.trim();
    if s.is_empty() {
        return Err("请输入被控端地址（例如 192.168.1.20:21118）".to_string());
    }
    if let Some((host, port_text)) = s.rsplit_once(':') {
        let port: u16 = port_text
            .trim()
            .parse()
            .map_err(|_| format!("端口号无效：{port_text}（应为 1-65535）"))?;
        if port == 0 {
            return Err("端口号不能为 0".to_string());
        }
        let ip = parse_host(host)?;
        return Ok(SocketAddr::new(IpAddr::V4(ip), port));
    }
    let ip = parse_host(s)?;
    Ok(SocketAddr::new(IpAddr::V4(ip), default_port))
}

fn parse_host(host: &str) -> Result<Ipv4Addr, String> {
    let h = host.trim();
    if h.eq_ignore_ascii_case("localhost") {
        return Ok(Ipv4Addr::LOCALHOST);
    }
    h.parse::<Ipv4Addr>()
        .map_err(|_| format!("无效的 IPv4 地址：{h}（例如 192.168.1.20）"))
}

/// 校验连接目标不是本机：禁止回环地址（127.0.0.0/8、localhost）、未指定地址（0.0.0.0）
/// 以及本机任一网卡 IPv4 地址，避免“自己连自己”。
pub fn validate_target_not_self(addr: SocketAddr, local_ips: &[Ipv4Addr]) -> Result<(), String> {
    let IpAddr::V4(ip) = addr.ip() else {
        return Err("仅支持 IPv4 局域网地址".to_string());
    };
    if ip.is_loopback() {
        return Err(
            "不能连接本机：禁止使用回环地址（127.0.0.1 / localhost），请输入其它电脑的局域网 IP"
                .to_string(),
        );
    }
    if ip.is_unspecified() {
        return Err(
            "不能连接本机：0.0.0.0 不是有效的目标地址，请输入其它电脑的局域网 IP".to_string(),
        );
    }
    if local_ips.contains(&ip) {
        return Err(format!(
            "不能连接本机：{ip} 是本机的局域网地址，请输入其它电脑的 IP"
        ));
    }
    Ok(())
}

/// 解析设置页多行 IP 规则文本（支持换行/逗号分隔），非法规则返回中文说明。
pub fn parse_rule_text(text: &str) -> Result<Vec<String>, String> {
    let raw: Vec<String> = text
        .split(|c| matches!(c, '\n' | '\r' | ',' | ';' | '，' | '；'))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    for rule in &raw {
        parse_ip_rule(rule)?;
    }
    Ok(normalize_ip_rules(&raw))
}

/// 生成放行 RustDeskLocal 端口的 Windows 防火墙命令（管理员命令行执行）。
pub fn firewall_commands(discovery_port: u16, control_port: u16) -> [String; 2] {
    [
        format!(
            "netsh advfirewall firewall add rule name=\"RustDeskLocal UDP {discovery_port}\" dir=in action=allow protocol=UDP localport={discovery_port}"
        ),
        format!(
            "netsh advfirewall firewall add rule name=\"RustDeskLocal TCP {control_port}\" dir=in action=allow protocol=TCP localport={control_port}"
        ),
    ]
}

/// 把 Unix 毫秒时间戳格式化为“刚刚 / N 分钟前 / N 小时前 / N 天前”。
pub fn format_ago(now_ms: u64, then_ms: u64) -> String {
    if then_ms == 0 {
        return "时间未知".to_string();
    }
    if now_ms <= then_ms {
        return "刚刚".to_string();
    }
    let secs = (now_ms - then_ms) / 1000;
    if secs < 60 {
        "刚刚".to_string()
    } else if secs < 3600 {
        format!("{} 分钟前", secs / 60)
    } else if secs < 86400 {
        format!("{} 小时前", secs / 3600)
    } else {
        format!("{} 天前", secs / 86400)
    }
}

/// 绘制错误横幅。
fn error_banner(ui: &mut egui::Ui, text: &str) {
    Frame::NONE
        .fill(Color32::from_rgb(127, 29, 29))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(format!("× {text}")).color(Color32::from_rgb(254, 226, 226)));
        });
}

/// RustDeskLocal 主应用。
pub struct RustDeskLocalApp {
    cfg: AppConfig,
    cfg_path: PathBuf,
    hostname: String,
    /// 本机被控端服务
    host: Option<HostService>,
    /// 被控端启动失败原因
    host_error: Option<String>,
    /// 局域网发现服务
    discovery: Option<DiscoveryHandle>,
    /// 发现到的设备簿（与发现服务共享）
    book: Arc<DeviceBook>,
    tab: Tab,
    /// 当前远程控制会话（主控端）
    session: Option<SessionView>,
    connect_dialog: Option<ConnectDialog>,
    connecting: Option<PendingConnect>,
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
    settings_fixed_pwd: String,
    /// 设置页：一次性密码长度（6/8/10）
    settings_one_time_len: u8,
    /// 设置页：密码验证方式
    settings_verification: VerificationMethod,
    /// 设置页：连接审批方式
    settings_approval: ApprovalMode,
    /// 设置页：新会话默认权限
    settings_permissions: Permissions,
    /// 设置页：IP 白名单/黑名单文本（每行一条）
    settings_ip_whitelist: String,
    settings_ip_blacklist: String,
    settings_encryption: EncryptionMode,
    settings_privacy_lock: bool,
    settings_text_input: bool,
    settings_minimize_tray: bool,
    settings_start_minimized: bool,
    settings_autostart: bool,
    /// 当前系统里实际生效的开机自启状态
    autostart_current: bool,
    settings_message: Option<(String, bool)>,
    /// 系统托盘图标（创建失败时为 None，关闭窗口即退出）
    tray: Option<Tray>,
    /// 是否已由用户选择“退出 RustDeskLocal”（区分关闭到托盘）
    quitting: bool,
    /// 启动隐藏到托盘是否已执行
    startup_hidden: bool,
    /// 被控端文字聊天窗口是否打开（参照 RustDesk 文字聊天）
    host_chat_open: bool,
    /// 被控端聊天输入框
    host_chat_input: String,
    /// 被控端聊天记录
    host_chat_log: Vec<ChatLogEntry>,
}

impl RustDeskLocalApp {
    /// 创建主应用：加载主题、启动被控端、局域网发现服务与系统托盘。
    pub fn new(cc: &eframe::CreationContext<'_>, cfg: AppConfig, cfg_path: PathBuf) -> Self {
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
        let mut app = Self {
            settings_port: cfg.control_port.to_string(),
            settings_fps: cfg.fps,
            settings_quality: cfg.quality,
            settings_fixed_pwd: cfg.fixed_password.clone(),
            settings_one_time_len: cfg.one_time_password_len,
            settings_verification: cfg.verification_method,
            settings_approval: cfg.approval_mode,
            settings_permissions: cfg.host_permissions,
            settings_ip_whitelist: cfg.ip_whitelist.join("\n"),
            settings_ip_blacklist: cfg.ip_blacklist.join("\n"),
            settings_encryption: cfg.encryption_mode,
            settings_privacy_lock: cfg.privacy_lock_input,
            settings_text_input: cfg.text_input_mode,
            settings_minimize_tray: cfg.minimize_to_tray,
            settings_start_minimized: cfg.start_minimized,
            settings_autostart: autostart_current,
            autostart_current,
            settings_message: None,
            tray,
            quitting: false,
            startup_hidden: false,
            host_chat_open: false,
            host_chat_input: String::new(),
            host_chat_log: Vec::new(),
            cfg,
            cfg_path,
            hostname,
            host: None,
            host_error: None,
            discovery: None,
            book: Arc::new(DeviceBook::new()),
            tab: Tab::Local,
            session: None,
            connect_dialog: None,
            connecting: None,
            manual_addr: String::new(),
            password_visible: false,
            clipboard: restdesk_platform::create_clipboard(),
            toast: None,
        };
        app.start_host();
        if app.cfg.discovery_enabled {
            app.start_discovery();
        } else {
            log::info!("局域网自动发现已在配置中关闭，启动时不监听 UDP 发现端口");
        }
        app
    }

    /// 启动被控端（监听控制端口）。
    fn start_host(&mut self) {
        let mut hc = HostConfig::new(
            self.cfg.device_id.clone(),
            self.hostname.clone(),
            self.cfg.control_port,
        );
        hc.fps = self.cfg.fps;
        hc.quality = self.cfg.quality;
        hc.encryption = self.cfg.encryption_mode;
        hc.password = self.cfg.fixed_password.clone();
        hc.one_time_password_len = self.cfg.one_time_password_len;
        hc.verification = self.cfg.verification_method;
        hc.approval_mode = self.cfg.approval_mode;
        hc.permissions = self.cfg.host_permissions;
        hc.ip_whitelist = self.cfg.ip_whitelist.clone();
        hc.ip_blacklist = self.cfg.ip_blacklist.clone();
        match HostService::start(hc, Arc::new(SystemBackend)) {
            Ok(svc) => {
                log::info!(
                    "被控端已启动：监听 0.0.0.0:{}（设备码 {}）",
                    svc.local_addr().port(),
                    self.cfg.device_id
                );
                self.host = Some(svc);
                self.host_error = None;
            }
            Err(e) => {
                log::error!("被控端启动失败（端口 {}）: {e}", self.cfg.control_port);
                self.host_error = Some(format!(
                    "被控端启动失败：无法监听 TCP 端口 {}（{e}）。端口可能已被其它程序占用，可在“设置”中更换端口并重启 RustDeskLocal。",
                    self.cfg.control_port
                ));
                self.host = None;
            }
        }
    }

    /// 启动局域网发现服务（UDP 广播/查询）。
    fn start_discovery(&mut self) {
        let control_port = self
            .host
            .as_ref()
            .map(|h| h.local_addr().port())
            .unwrap_or(self.cfg.control_port);
        let mut dc = DiscoveryConfig::new(
            self.cfg.device_id.clone(),
            self.hostname.clone(),
            control_port,
        );
        dc.discovery_port = self.cfg.discovery_port;
        match start_discovery(dc) {
            Ok(handle) => {
                let addr = handle.local_addr();
                self.book = handle.book();
                self.discovery = Some(handle);
                log::info!("局域网发现服务已启动（UDP {addr}）");
            }
            Err(e) => {
                log::error!("局域网发现服务启动失败: {e}");
                self.discovery = None;
            }
        }
    }

    /// 开启或关闭局域网自动发现：立即生效并写入配置。
    fn set_discovery_enabled(&mut self, enabled: bool) {
        if self.cfg.discovery_enabled == enabled {
            return;
        }
        self.cfg.discovery_enabled = enabled;
        if let Err(e) = self.cfg.save(&self.cfg_path) {
            log::warn!("保存配置失败: {e}");
            self.push_toast(format!("保存配置失败：{e}"), true);
        }
        if enabled {
            // 重新开启时换一本空的设备簿，避免展示关闭前的过期设备
            self.book = Arc::new(DeviceBook::new());
            self.start_discovery();
            if self.discovery.is_some() {
                log::info!("局域网自动发现已开启");
                self.push_toast("已开启局域网自动发现", false);
            } else {
                self.push_toast("局域网自动发现启动失败（UDP 端口可能被占用）", true);
            }
        } else {
            if let Some(mut d) = self.discovery.take() {
                d.stop();
            }
            self.book = Arc::new(DeviceBook::new());
            log::info!("局域网自动发现已关闭");
            self.push_toast("已关闭局域网自动发现，仍可通过输入 IP 直接连接", false);
        }
    }

    /// 把被控端的忙碌/暂停状态同步到发现公告中。
    fn sync_discovery(&mut self) {
        let Some(handle) = &self.discovery else {
            return;
        };
        let (busy, paused) = match &self.host {
            Some(h) => {
                let st = h.state();
                (st.is_busy(), st.is_paused())
            }
            None => (false, false),
        };
        if handle.is_busy() != busy {
            handle.set_busy(busy);
        }
        if handle.is_paused() != paused {
            handle.set_paused(paused);
        }
    }

    /// 弹出底部提示（错误提示停留更久）。
    fn push_toast(&mut self, text: impl Into<String>, is_error: bool) {
        let text = text.into();
        if is_error {
            log::warn!("{text}");
        } else {
            log::info!("{text}");
        }
        let ms = if is_error { 4500 } else { 2500 };
        self.toast = Some(Toast {
            text,
            is_error,
            until: Instant::now() + Duration::from_millis(ms),
        });
    }

    /// 把文本写入系统剪贴板并给出提示。
    fn copy_text(&mut self, text: &str, ok_msg: &str) {
        let ok = self.clipboard.set_text(text);
        if ok {
            self.push_toast(ok_msg, false);
        } else {
            self.push_toast("写入系统剪贴板失败", true);
        }
    }

    /// 每帧的后台推进：连接结果、会话事件、发现状态同步、系统托盘命令。
    fn tick(&mut self, ctx: &egui::Context) {
        self.poll_tray(ctx);
        self.drain_connect_result(ctx);
        if let Some(session) = &mut self.session {
            session.poll(ctx);
        }
        // 收取被控端聊天消息（主控端发来的消息自动打开聊天窗口）
        if let Some(host) = &self.host {
            let entries = host.state().take_chat_entries();
            if !entries.is_empty() {
                if entries.iter().any(|e| e.from_controller) {
                    self.host_chat_open = true;
                }
                self.host_chat_log.extend(entries);
                if self.host_chat_log.len() > 500 {
                    let drop_n = self.host_chat_log.len() - 500;
                    self.host_chat_log.drain(..drop_n);
                }
                ctx.request_repaint();
            }
        }
        self.sync_discovery();
    }

    /// 绘制被控端文字聊天窗口（参照 RustDesk 聊天框，双向收发消息）。
    fn show_host_chat(&mut self, ctx: &egui::Context) {
        if !self.host_chat_open {
            return;
        }
        let connected = self
            .host
            .as_ref()
            .map(|h| h.state().is_busy())
            .unwrap_or(false);
        let mut open = true;
        let mut send = false;
        egui::Window::new("文字聊天（被控端）")
            .open(&mut open)
            .default_size([440.0, 420.0])
            .min_size([320.0, 280.0])
            .resizable(true)
            .show(ctx, |ui| {
                ui.label(theme::muted(if connected {
                    "主控端已连接，可直接收发消息"
                } else {
                    "当前没有主控端连接，连接后可收发消息"
                }));
                ui.separator();
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .max_height(290.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.host_chat_log.is_empty() {
                            ui.label(theme::muted("暂无聊天消息"));
                        }
                        for entry in &self.host_chat_log {
                            let (who, color) = if entry.from_controller {
                                ("主控端", colors::SUCCESS)
                            } else {
                                ("我", colors::PRIMARY)
                            };
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(format!("{who}：")).strong().color(color));
                                ui.label(&entry.text);
                            });
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    let edit = ui.add_enabled(
                        connected,
                        egui::TextEdit::singleline(&mut self.host_chat_input)
                            .hint_text("输入聊天消息，按 Enter 发送")
                            .desired_width((ui.available_width() - 70.0).max(160.0)),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui
                        .add_enabled(connected, theme::primary_button("发送"))
                        .clicked()
                        || (connected && enter)
                    {
                        send = true;
                    }
                });
            });
        if !open {
            self.host_chat_open = false;
        }
        if send {
            let text = self.host_chat_input.clone();
            let result = self
                .host
                .as_ref()
                .map(|h| h.state().send_chat(&text))
                .unwrap_or_else(|| Err("被控端未启动".to_string()));
            match result {
                Ok(_) => self.host_chat_input.clear(),
                Err(e) => self.push_toast(format!("发送聊天消息失败：{e}"), true),
            }
        }
    }

    /// 处理系统托盘的“显示主界面 / 退出”命令。
    fn poll_tray(&mut self, ctx: &egui::Context) {
        let commands: Vec<TrayCommand> = self.tray.as_ref().map(|t| t.poll()).unwrap_or_default();
        for cmd in commands {
            match cmd {
                TrayCommand::Show => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayCommand::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    /// 关闭窗口时最小化到托盘（后台继续提供被控服务）。
    fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        // 托盘菜单“退出 RustDeskLocal”：直接走正常关闭流程，不再拦截至托盘
        if system_integration::tray_quit_requested() {
            self.quitting = true;
            return;
        }
        if self.cfg.minimize_to_tray && self.tray.is_some() && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            log::info!("主窗口已最小化到系统托盘，被控服务继续运行");
        }
    }

    /// 切换收藏并保存配置。
    fn toggle_favorite(&mut self, addr: &str) {
        let added = self.cfg.toggle_favorite(addr);
        if let Err(e) = self.cfg.save(&self.cfg_path) {
            log::warn!("保存收藏失败: {e}");
            self.push_toast(format!("保存收藏失败：{e}"), true);
        } else if added {
            self.push_toast(format!("已收藏 {addr}"), false);
        } else {
            self.push_toast(format!("已取消收藏 {addr}"), false);
        }
    }

    /// 当前 Unix 毫秒时间戳（用于最近连接记录）。
    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// 检查后台连接线程的结果。
    fn drain_connect_result(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.connecting else {
            return;
        };
        match pending.rx.try_recv() {
            Ok(Ok(session)) => {
                let info = session.info().clone();
                let encrypted = session.is_encrypted();
                let addr = pending.addr.clone();
                log::info!(
                    "已连接到 {}（{}）@ {}×{}，加密={}",
                    info.hostname,
                    info.device_id,
                    info.screen_width,
                    info.screen_height,
                    if encrypted { "开" } else { "关" }
                );
                // 写入最近连接并持久化
                self.cfg
                    .record_recent(&addr, &info.hostname, Self::now_ms());
                if let Err(e) = self.cfg.save(&self.cfg_path) {
                    log::warn!("保存最近连接失败: {e}");
                }
                self.connecting = None;
                self.connect_dialog = None;
                self.session = Some(SessionView::new(
                    session,
                    ctx,
                    self.cfg.text_input_mode,
                    self.cfg.privacy_lock_input,
                ));
            }
            Ok(Err(e)) => {
                log::warn!("连接失败: {e}");
                self.connecting = None;
                let msg = e.zh_message();
                if let Some(dialog) = &mut self.connect_dialog {
                    dialog.busy = false;
                    dialog.error = Some(msg);
                } else {
                    self.push_toast(msg, true);
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.connecting = None;
                if let Some(dialog) = &mut self.connect_dialog {
                    dialog.busy = false;
                    dialog.error = Some("连接线程异常退出".to_string());
                }
            }
        }
    }

    /// 提交连接对话框：解析地址并在后台线程连接（避免阻塞界面）。
    fn submit_connect(&mut self, dialog: &mut ConnectDialog) {
        let addr_text = dialog.addr.trim();
        if addr_text.is_empty() {
            dialog.error = Some("请输入被控端地址（例如 192.168.1.20:21118）".to_string());
            return;
        }
        let addr = match parse_target(addr_text, DEFAULT_CONTROL_PORT) {
            Ok(a) => a,
            Err(msg) => {
                dialog.error = Some(msg);
                return;
            }
        };
        // 严禁本机连本机：拒绝回环地址与本机任一网卡地址
        let local_ips = discovery::local_ipv4_addresses();
        if let Err(msg) = validate_target_not_self(addr, &local_ips) {
            dialog.error = Some(msg);
            return;
        }
        let password = dialog.password.trim().to_string();
        // 被控端可设置为“点击同意”模式，此时无需输入密码，留空即可
        let client_name = format!("{} (RustDeskLocal)", self.hostname);
        let encryption = dialog.encryption;
        let addr_text = addr.to_string();
        let (tx, rx) = mpsc::channel::<Result<ClientSession, ConnectError>>();
        let spawned = std::thread::Builder::new()
            .name("restdesk-app-connect".to_string())
            .spawn(move || {
                let mut opts = ConnectOptions::new(addr, password, client_name);
                opts.encryption = encryption;
                let result = ClientSession::connect(opts);
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                log::info!("正在连接 {addr} …");
                self.connecting = Some(PendingConnect {
                    rx,
                    addr: addr_text,
                });
                dialog.busy = true;
                dialog.error = None;
            }
            Err(e) => {
                dialog.error = Some(format!("无法创建连接线程: {e}"));
            }
        }
    }

    /// 为某台设备打开连接对话框。
    fn open_connect_dialog(&mut self, title: String, addr: String) {
        self.connect_dialog = Some(ConnectDialog {
            title,
            addr,
            password: String::new(),
            encryption: self.cfg.encryption_mode,
            error: None,
            busy: false,
        });
    }

    // ============================================================
    // 界面绘制
    // ============================================================

    /// 左侧主导航栏（仿 RustDesk 布局）：本机、局域网设备、收藏、最近连接、设置与本机被控状态。
    fn show_sidebar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("restdesk-sidebar")
            .resizable(false)
            .exact_size(200.0)
            .frame(
                Frame::NONE
                    .fill(colors::PANEL)
                    .inner_margin(Margin::symmetric(12, 14))
                    .stroke(Stroke::new(1.0, colors::BORDER)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("RustDeskLocal")
                            .size(21.0)
                            .strong()
                            .color(colors::PRIMARY),
                    );
                });
                ui.label(
                    RichText::new("局域网远程桌面")
                        .size(12.0)
                        .color(colors::MUTED),
                );
                ui.add_space(16.0);
                ui.separator();
                ui.add_space(10.0);

                for (tab, icon, label) in [
                    (Tab::Local, "", "本机"),
                    (Tab::Devices, "", "局域网设备"),
                    (Tab::Favorites, "★", "收藏"),
                    (Tab::Recent, "", "最近连接"),
                    (Tab::Settings, "", "设置"),
                ] {
                    let selected = self.tab == tab;
                    let base = if icon.is_empty() {
                        label.to_string()
                    } else {
                        format!("{icon} {label}")
                    };
                    let text = if selected {
                        RichText::new(format!("  {base}"))
                            .strong()
                            .color(Color32::WHITE)
                    } else {
                        RichText::new(format!("  {base}")).color(colors::TEXT)
                    };
                    let resp = ui.add_sized(
                        [ui.available_width(), 36.0],
                        egui::Button::new(text)
                            .fill(if selected {
                                colors::PRIMARY
                            } else {
                                colors::PANEL
                            })
                            .corner_radius(CornerRadius::same(8)),
                    );
                    if resp.clicked() {
                        self.tab = tab;
                    }
                }

                // 底部状态区
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    let (text, color) = match (&self.host, &self.session) {
                        (Some(_), Some(s)) => {
                            (format!("正在控制 {}", s.host_name()), colors::SUCCESS)
                        }
                        (Some(_), None) => ("本机可被控".to_string(), colors::SUCCESS),
                        (None, _) => ("被控端未启动".to_string(), colors::DANGER),
                    };
                    ui.label(RichText::new(format!("● {text}")).color(color).size(12.5));
                    ui.label(
                        theme::muted(format!(
                            "设备码 {}",
                            theme::format_device_code(&self.cfg.device_id)
                        ))
                        .size(11.5),
                    );
                    ui.separator();
                    ui.label(
                        theme::muted(format!("版本 {}", env!("CARGO_PKG_VERSION"))).size(11.5),
                    );
                });
            });
    }

    /// 当前页签的主体内容。
    fn show_page(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(colors::BG).inner_margin(Margin::same(22)))
            .show(ui, |ui| match self.tab {
                Tab::Local => self.ui_local(ui),
                Tab::Devices => self.ui_devices(ui),
                Tab::Favorites => self.ui_favorites(ui),
                Tab::Recent => self.ui_recent(ui),
                Tab::Settings => self.ui_settings(ui),
            });
    }

    /// “本机”页：设备码、访问密码、被控开关、连接地址与当前状态。
    fn ui_local(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("本机");
            ui.add_space(4.0);

            if let Some(err) = &self.host_error {
                error_banner(ui, err);
                ui.add_space(12.0);
            }

            // ---- 待审批的点击同意请求（参照 RustDesk 的连接确认弹窗） ----
            let pending = self
                .host
                .as_ref()
                .and_then(|h| h.state().pending_approval());
            if let Some(req) = pending {
                Frame::NONE
                    .fill(Color32::from_rgb(66, 45, 12))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(format!(
                                "{}（{}）请求控制本机，等待你确认",
                                req.client_name, req.addr
                            ))
                            .strong()
                            .color(Color32::from_rgb(253, 230, 138)),
                        );
                        ui.label(
                            theme::muted(format!(
                                "已等待 {} 秒（60 秒内未操作将自动拒绝）",
                                req.requested_at.elapsed().as_secs()
                            ))
                            .small(),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let mut decided: Option<bool> = None;
                            if ui.add(theme::primary_button("接受")).clicked() {
                                decided = Some(true);
                            }
                            if ui.button("拒绝").clicked() {
                                decided = Some(false);
                            }
                            if let Some(accept) = decided {
                                let ok = self
                                    .host
                                    .as_ref()
                                    .map(|h| h.state().respond_approval(req.token, accept))
                                    .unwrap_or(false);
                                if ok {
                                    self.push_toast(
                                        if accept {
                                            "已接受远程控制请求"
                                        } else {
                                            "已拒绝远程控制请求"
                                        },
                                        false,
                                    );
                                } else {
                                    self.push_toast("该请求已失效", true);
                                }
                            }
                        });
                    });
                ui.add_space(12.0);
                // 等待期间保持界面刷新，及时展示倒计时与状态变化
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            }

            // ---- 设备码 / 访问密码 / 被控开关 ----
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    // 左：设备码
                    ui.vertical(|ui| {
                        ui.label(RichText::new("本机设备码").color(colors::MUTED).size(13.0));
                        ui.label(
                            RichText::new(theme::format_device_code(&self.cfg.device_id))
                                .size(34.0)
                                .strong()
                                .color(Color32::WHITE),
                        );
                        ui.label(
                            theme::muted("其它电脑在“局域网设备”列表中按主机名找到本机，设备码用于核对身份").small(),
                        );
                    });
                    ui.add_space(40.0);
                    // 右：一次性密码与永久密码
                    let one_time = self
                        .host
                        .as_ref()
                        .map(|h| h.state().one_time_password())
                        .unwrap_or_else(|| "------".to_string());
                    let permanent = self
                        .host
                        .as_ref()
                        .map(|h| h.state().permanent_password())
                        .unwrap_or_default();
                    let verification = self
                        .host
                        .as_ref()
                        .map(|h| h.state().verification())
                        .unwrap_or(self.cfg.verification_method);
                    let approval = self
                        .host
                        .as_ref()
                        .map(|h| h.state().approval_mode())
                        .unwrap_or(self.cfg.approval_mode);
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("一次性密码").color(colors::MUTED).size(13.0));
                            ui.label(
                                RichText::new(format!(
                                    "{} 位 · 使用后自动轮换 · 验证方式：{}",
                                    one_time.len(),
                                    verification.zh_name()
                                ))
                                .color(colors::MUTED)
                                .size(12.0),
                            );
                        });
                        let masked = "●".repeat(one_time.len().clamp(6, 10));
                        let shown = if self.password_visible {
                            one_time.clone()
                        } else {
                            masked
                        };
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(shown)
                                    .size(30.0)
                                    .strong()
                                    .color(colors::PRIMARY),
                            );
                            if ui
                                .small_button(if self.password_visible { "隐藏" } else { "显示" })
                                .clicked()
                            {
                                self.password_visible = !self.password_visible;
                            }
                            if ui.small_button("复制").clicked() && self.host.is_some() {
                                self.copy_text(&one_time, "一次性密码已复制到剪贴板");
                            }
                            if ui.small_button("刷新").clicked() {
                                let refreshed = if let Some(h) = &self.host {
                                    h.state().refresh_password();
                                    true
                                } else {
                                    false
                                };
                                if refreshed {
                                    self.push_toast("已生成新的一次性密码", false);
                                } else {
                                    self.push_toast("被控端未启动，无法刷新密码", true);
                                }
                            }
                        });
                        ui.add_space(2.0);
                        if permanent.is_empty() {
                            ui.label(theme::muted("永久密码：未设置（可在“设置”页设置）").small());
                        } else {
                            let perm_shown = if self.password_visible {
                                permanent.clone()
                            } else {
                                "●".repeat(permanent.len().clamp(6, 12))
                            };
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!("永久密码：{perm_shown}"))
                                        .color(colors::TEXT)
                                        .size(13.0),
                                );
                                if ui.small_button("复制永久密码").clicked() {
                                    self.copy_text(&permanent, "永久密码已复制到剪贴板");
                                }
                            });
                        }
                        ui.label(
                            theme::muted(format!(
                                "连接审批：{}。主控端按验证方式输入一次性或永久密码；选择“点击同意”时无需密码，需在本页确认。永久密码已通过 Windows DPAPI 加密保存。",
                                approval.zh_name()
                            ))
                            .small(),
                        );
                    });
                });

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(6.0);

                // 被控开关与状态
                ui.horizontal(|ui| {
                    let mut allow = self
                        .host
                        .as_ref()
                        .map(|h| !h.state().is_paused())
                        .unwrap_or(false);
                    let changed = ui
                        .add_enabled(
                            self.host.is_some(),
                            egui::Checkbox::new(
                                &mut allow,
                                RichText::new("允许局域网内的其它设备控制本机").strong(),
                            ),
                        )
                        .changed();
                    if changed {
                        if let Some(h) = &self.host {
                            h.state().set_paused(!allow);
                            log::info!("允许被控：{allow}");
                        }
                    }
                    if let Some(h) = &self.host {
                        let st = h.state();
                        if st.is_paused() {
                            ui.label(RichText::new("已暂停：拒绝新的远程控制连接").color(colors::WARN));
                        } else if st.is_busy() {
                            ui.label(RichText::new("● 正在被远程控制").color(colors::PRIMARY));
                        } else {
                            ui.label(theme::muted("● 等待主控端连接"));
                        }
                    }
                });
            });

            // ---- 连接地址 / 当前状态 ----
            ui.add_space(14.0);
            ui.horizontal_top(|ui| {
                theme::card().show(ui, |ui| {
                    // 注意：卡片位于 horizontal_top 内，内部需显式 vertical 才会逐行排列
                    ui.vertical(|ui| {
                        ui.set_min_width(380.0);
                        ui.set_min_height(140.0);
                        ui.label(RichText::new("连接地址").strong().size(15.0));
                        ui.add_space(4.0);
                        let port = self
                            .host
                            .as_ref()
                            .map(|h| h.local_addr().port())
                            .unwrap_or(self.cfg.control_port);
                        let ips = discovery::local_ipv4_addresses();
                        if ips.is_empty() {
                            ui.label(theme::muted("未检测到局域网 IPv4 地址，请检查网卡连接"));
                        }
                        for ip in ips {
                            ui.label(
                                RichText::new(format!("{ip}:{port}"))
                                    .monospace()
                                    .size(15.0)
                                    .color(colors::TEXT),
                            );
                        }
                        ui.add_space(4.0);
                        ui.label(
                            theme::muted("同一局域网内的 RustDeskLocal 会自动发现本机，通常无需手动输入地址").small(),
                        );
                    });
                });
                ui.add_space(14.0);
                theme::card().show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.set_min_width(380.0);
                        ui.set_min_height(140.0);
                        ui.label(RichText::new("当前状态").strong().size(15.0));
                        ui.add_space(4.0);
                        match self.host.as_ref().and_then(|h| h.state().active()) {
                            Some(client) => {
                                ui.label(
                                    RichText::new(format!("正在被控：{}", client.name))
                                        .strong()
                                        .color(colors::SUCCESS),
                                );
                                ui.label(theme::muted(format!("来源地址：{}", client.addr)));
                                ui.label(theme::muted(format!(
                                    "已持续：{} 秒",
                                    client.since.elapsed().as_secs()
                                )));
                                ui.label(theme::muted(format!(
                                    "已推送：{} 帧 · {} · {:.1} fps",
                                    client.frames.load(Ordering::Relaxed),
                                    theme::format_bytes(client.bytes.load(Ordering::Relaxed)),
                                    client.fps()
                                )));
                                ui.label(theme::muted(format!(
                                    "隐私屏：{}",
                                    if client.is_privacy_on() {
                                        "已开启（本机屏幕显示遮罩，主控端仍可正常操作）"
                                    } else {
                                        "未开启"
                                    }
                                )));
                                ui.label(theme::muted(format!(
                                    "传输加密：{} · 本机键鼠锁定：{}",
                                    if client.is_encrypted() {
                                        "帧级加密（ChaCha20-Poly1305）"
                                    } else {
                                        "关闭（明文传输）"
                                    },
                                    if client.is_privacy_locked() { "已锁定" } else { "未锁定" }
                                )));
                                ui.add_space(4.0);
                                ui.label(RichText::new("本次会话权限（可随时切换，立即生效）").size(13.0));
                                let mut perms = client.permissions();
                                for kind in PermissionKind::ALL {
                                    let mut enabled = perms.get(kind);
                                    if ui.checkbox(&mut enabled, kind.zh_name()).changed() {
                                        if let Some(h) = &self.host {
                                            h.state().set_active_permission(kind, enabled);
                                        }
                                    }
                                    perms.set(kind, enabled);
                                }
                                if ui.button("打开文字聊天").clicked() {
                                    self.host_chat_open = true;
                                }
                            }
                            None => {
                                ui.label(theme::muted("当前没有主控端连接本机"));
                                if let Some(h) = &self.host {
                                    ui.label(theme::muted(format!(
                                        "累计被控会话：{} 次",
                                        h.state().sessions_total()
                                    )));
                                }
                            }
                        }
                    });
                });
            });

            // ---- 文件传输（接收目录与最近接收记录） ----
            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("文件传输与隐私屏").strong().size(15.0));
                ui.add_space(4.0);
                let receive_dir = self
                    .host
                    .as_ref()
                    .map(|h| h.state().receive_dir().display().to_string())
                    .unwrap_or_else(|| restdesk_platform::system::default_receive_dir().display().to_string());
                ui.horizontal(|ui| {
                    ui.label(theme::muted("文件接收目录："));
                    ui.monospace(receive_dir);
                });
                let last = self
                    .host
                    .as_ref()
                    .and_then(|h| h.state().last_received_file());
                match last {
                    Some(path) => {
                        ui.horizontal(|ui| {
                            ui.label(theme::muted("最近接收的文件："));
                            ui.monospace(path);
                        });
                    }
                    None => {
                        ui.label(theme::muted("最近接收的文件：暂无"));
                    }
                }
                ui.label(
                    theme::muted(
                        "主控端在远程会话中点击“发送文件”，或直接在本机复制文件（资源管理器 Ctrl+C），文件会自动传到本机接收目录；复制方式还会写入本机剪贴板，可在资源管理器中直接 Ctrl+V 粘贴。",
                    )
                    .small(),
                );
                ui.label(
                    theme::muted(
                        "隐私屏由主控端在远程会话中开启：开启后本机所有显示器都会显示置顶遮罩（遮罩不会被主控端截到），并可选择同时锁定本机键盘鼠标防止他人操作；被控端按 Ctrl+P 可强制解除锁定。",
                    )
                    .small(),
                );
            });

            // ---- 使用提示 ----
            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("如何被远程控制").strong().size(15.0));
                ui.add_space(4.0);
                for line in [
                    "1. 在另一台同一局域网的电脑上运行 RustDeskLocal，打开“局域网设备”页即可看到本机；",
                    "2. 点击“连接”，输入本机上方显示的访问密码（一次性密码或永久密码；若审批方式为“点击同意”则留空并等待本机确认），即可看到并控制本机屏幕；",
                    "3. 若对方列表为空：请确认两台电脑在同一网段、对方已开启“局域网自动发现”，并在对方电脑的“设置”页按提示放行防火墙（UDP 21117 / TCP 21118）；也可以直接输入本机“连接地址”中的 IP:端口 连接；",
                    "4. 同一时间只允许一个主控端连接；本机正在被控时其它主控端会收到“被控端忙”的提示；",
                    "5. 为避免自己控制自己，RustDeskLocal 禁止连接本机（本机 IP 与 127.0.0.1 均会被拒绝），请从另一台电脑连接。",
                ] {
                    ui.label(theme::muted(line).size(13.0));
                }
            });
        });
    }

    /// “局域网设备”页：刷新、手动添加发现目标、设备列表。
    fn ui_devices(&mut self, ui: &mut egui::Ui) {
        let mut connect_request: Option<(String, String)> = None;
        let mut favorite_toggle: Option<String> = None;

        ui.horizontal(|ui| {
            ui.heading("局域网设备");
            ui.add_space(12.0);
            // 自动发现开关：即时启停并写入配置
            let mut discovery_on = self.cfg.discovery_enabled;
            if ui
                .checkbox(&mut discovery_on, "启用局域网自动发现")
                .changed()
            {
                self.set_discovery_enabled(discovery_on);
            }
            ui.label(theme::muted(format!(
                "（UDP {} 广播）",
                self.cfg.discovery_port
            )));
            ui.add_space(8.0);
            let can_refresh = self.cfg.discovery_enabled && self.discovery.is_some();
            if ui
                .add_enabled(can_refresh, egui::Button::new("刷新"))
                .clicked()
            {
                if let Some(d) = &self.discovery {
                    let n = d.query();
                    self.push_toast(format!("已发送发现查询（{n} 个广播目标）"), false);
                }
            }
            if ui.button("手动输入地址连接").clicked() {
                connect_request = Some(("手动输入地址".to_string(), String::new()));
            }
        });
        ui.add_space(4.0);

        // 手动添加发现目标（单播）；关闭自动发现时禁用
        ui.add_enabled_ui(self.cfg.discovery_enabled, |ui| {
            ui.horizontal(|ui| {
                ui.label(theme::muted("找不到设备？输入对方 IP 添加单播发现目标："));
                ui.add(
                    egui::TextEdit::singleline(&mut self.manual_addr)
                        .hint_text(format!(
                            "例如 192.168.1.20（默认 UDP {}）",
                            self.cfg.discovery_port
                        ))
                        .desired_width(300.0),
                );
                if ui.button("添加").clicked() {
                    let text = self.manual_addr.trim().to_string();
                    match parse_target(&text, self.cfg.discovery_port) {
                        Ok(addr) => {
                            // 禁止把本机地址添加为发现目标
                            match validate_target_not_self(addr, &discovery::local_ipv4_addresses())
                            {
                                Err(msg) => self.push_toast(msg, true),
                                Ok(()) => {
                                    let added = if let Some(d) = &self.discovery {
                                        d.add_target(addr);
                                        true
                                    } else {
                                        false
                                    };
                                    if added {
                                        self.manual_addr.clear();
                                        self.push_toast(
                                            format!(
                                                "已添加发现目标 {addr}，等待对方公告（约 2 秒）"
                                            ),
                                            false,
                                        );
                                    } else {
                                        self.push_toast("局域网发现服务未启动，无法添加", true);
                                    }
                                }
                            }
                        }
                        Err(msg) => self.push_toast(msg, true),
                    }
                }
            });
        });
        ui.add_space(10.0);

        let devices: Vec<DeviceEntry> = self.book.list();
        let discovery_running = self.discovery.is_some();

        egui::ScrollArea::vertical().show(ui, |ui| {
            if !self.cfg.discovery_enabled {
                Frame::NONE
                    .fill(Color32::from_rgb(30, 41, 59))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(
                                "局域网自动发现已关闭：本机不会广播，也不会接收其它设备的公告。可点击上方“手动输入地址连接”，直接输入对方 IP 与访问密码连接。",
                            )
                            .color(colors::TEXT),
                        );
                    });
                ui.add_space(10.0);
            } else if !discovery_running {
                error_banner(
                    ui,
                    "局域网发现服务未启动（UDP 端口可能被占用），暂无法自动发现设备；仍可通过“手动输入地址连接”直接连接。",
                );
                ui.add_space(10.0);
            }
            if devices.is_empty() {
                theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if !self.cfg.discovery_enabled {
                        ui.label(RichText::new("局域网自动发现已关闭").strong());
                        ui.add_space(4.0);
                        ui.label(theme::muted(
                            "点击上方“手动输入地址连接”，输入对方电脑“本机”页显示的 IP（默认端口 21118）与访问密码即可连接。",
                        ));
                    } else {
                        ui.label(RichText::new("暂未发现局域网内其它运行 RustDeskLocal 的设备").strong());
                        ui.add_space(4.0);
                        ui.label(theme::muted(
                            "请确认：两台电脑连接到同一个局域网（同一路由器或交换机）；对方已运行 RustDeskLocal 且已开启“启用局域网自动发现”；Windows 防火墙已放行 UDP 21117 与 TCP 21118。",
                        ));
                        ui.label(theme::muted(
                            "设备默认每 2 秒广播一次公告，也可点击上方“刷新”立即探测，或输入对方 IP 添加单播发现目标。",
                        ));
                    }
                });
            } else {
                for dev in &devices {
                    let (status_text, status_color) = if dev.paused {
                        ("已暂停被控", colors::MUTED)
                    } else if dev.busy {
                        ("忙碌中", colors::WARN)
                    } else {
                        ("在线", colors::SUCCESS)
                    };
                    theme::card_tight().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&dev.hostname)
                                            .size(16.0)
                                            .strong()
                                            .color(Color32::WHITE),
                                    );
                                    ui.label(
                                        RichText::new(format!("● {status_text}"))
                                            .color(status_color)
                                            .size(13.0),
                                    );
                                });
                                ui.label(theme::muted(format!(
                                    "设备码 {}  ·  {}  ·  版本 {}",
                                    dev.device_id,
                                    dev.socket_addr(),
                                    dev.version
                                )));
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add(theme::primary_button("连接")).clicked() {
                                    connect_request = Some((
                                        format!("{} ({})", dev.hostname, dev.ip),
                                        dev.socket_addr().to_string(),
                                    ));
                                }
                                let addr = dev.socket_addr().to_string();
                                let fav = self.cfg.is_favorite(&addr);
                                if ui
                                    .button(if fav { "★ 已收藏" } else { "☆ 收藏" })
                                    .clicked()
                                {
                                    favorite_toggle = Some(addr);
                                }
                            });
                        });
                    });
                    ui.add_space(8.0);
                }
            }
        });

        if let Some(addr) = favorite_toggle {
            self.toggle_favorite(&addr);
        }
        if let Some((title, addr)) = connect_request {
            self.open_connect_dialog(title, addr);
        }
    }

    /// “收藏”页：展示已收藏设备地址，可连接或取消收藏。
    fn ui_favorites(&mut self, ui: &mut egui::Ui) {
        let mut connect_request: Option<(String, String)> = None;
        let mut favorite_toggle: Option<String> = None;
        ui.horizontal(|ui| {
            ui.heading("收藏");
            ui.add_space(8.0);
            ui.label(theme::muted(
                "在“局域网设备”列表中点击“☆ 收藏”即可把常用电脑固定到这里",
            ));
        });
        ui.add_space(10.0);
        let favorites = self.cfg.favorites.clone();
        let devices = self.book.list();
        egui::ScrollArea::vertical().show(ui, |ui| {
            if favorites.is_empty() {
                theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("还没有收藏的设备").strong());
                    ui.add_space(4.0);
                    ui.label(theme::muted("打开“局域网设备”页，在设备右侧点击“☆ 收藏”；也可在“最近连接”页把历史地址加入收藏。"));
                });
            }
            for addr in &favorites {
                let dev = devices.iter().find(|d| d.socket_addr().to_string() == *addr);
                let online = dev.is_some();
                let hostname = dev.map(|d| d.hostname.clone()).unwrap_or_else(|| addr.clone());
                theme::card_tight().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&hostname).size(16.0).strong().color(Color32::WHITE));
                                if online {
                                    ui.label(RichText::new("● 在线").color(colors::SUCCESS).size(13.0));
                                } else {
                                    ui.label(RichText::new("● 未发现（仍可直接按地址连接）").color(colors::MUTED).size(12.0));
                                }
                            });
                            ui.label(theme::muted(addr.clone()));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(theme::primary_button("连接")).clicked() {
                                connect_request = Some((hostname.clone(), addr.clone()));
                            }
                            if ui.button("取消收藏").clicked() {
                                favorite_toggle = Some(addr.clone());
                            }
                        });
                    });
                });
                ui.add_space(8.0);
            }
        });
        if let Some(addr) = favorite_toggle {
            self.toggle_favorite(&addr);
        }
        if let Some((title, addr)) = connect_request {
            self.open_connect_dialog(title, addr);
        }
    }

    /// “最近连接”页：展示最近成功连接的设备，可快速重连或收藏。
    fn ui_recent(&mut self, ui: &mut egui::Ui) {
        let mut connect_request: Option<(String, String)> = None;
        let mut favorite_toggle: Option<String> = None;
        let mut clear_recent = false;
        ui.horizontal(|ui| {
            ui.heading("最近连接");
            ui.add_space(8.0);
            if ui.button("清空记录").clicked() {
                clear_recent = true;
            }
        });
        ui.add_space(10.0);
        let recent = self.cfg.recent.clone();
        let now = Self::now_ms();
        egui::ScrollArea::vertical().show(ui, |ui| {
            if recent.is_empty() {
                theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("暂无最近连接记录").strong());
                    ui.add_space(4.0);
                    ui.label(theme::muted(
                        "成功连接过一台电脑后，会自动记录在这里，方便下次一键重连。",
                    ));
                });
            }
            for entry in &recent {
                let ago = format_ago(now, entry.last_time_ms);
                theme::card_tight().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(&entry.hostname)
                                    .size(16.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.label(theme::muted(format!("{}  ·  {}", entry.addr, ago)));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(theme::primary_button("重新连接")).clicked() {
                                connect_request =
                                    Some((entry.hostname.clone(), entry.addr.clone()));
                            }
                            let fav = self.cfg.is_favorite(&entry.addr);
                            if ui.button(if fav { "★ 已收藏" } else { "☆ 收藏" }).clicked()
                            {
                                favorite_toggle = Some(entry.addr.clone());
                            }
                        });
                    });
                });
                ui.add_space(8.0);
            }
        });
        if clear_recent {
            self.cfg.recent.clear();
            if let Err(e) = self.cfg.save(&self.cfg_path) {
                self.push_toast(format!("保存配置失败：{e}"), true);
            } else {
                self.push_toast("已清空最近连接记录", false);
            }
        }
        if let Some(addr) = favorite_toggle {
            self.toggle_favorite(&addr);
        }
        if let Some((title, addr)) = connect_request {
            self.open_connect_dialog(title, addr);
        }
    }

    /// “设置”页：端口、帧率、质量、密码、加密、系统集成与防火墙命令。
    fn ui_settings(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("设置");
            ui.add_space(6.0);

            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("服务与画质").strong().size(15.0));
                ui.add_space(6.0);
                egui::Grid::new("restdesk-settings-grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("控制端口（TCP）");
                        ui.add(egui::TextEdit::singleline(&mut self.settings_port).desired_width(120.0));
                        ui.end_row();

                        ui.label("默认帧率上限");
                        ui.add(egui::Slider::new(&mut self.settings_fps, 5..=30).suffix(" fps"));
                        ui.end_row();

                        ui.label("默认画面质量");
                        ui.add(egui::Slider::new(&mut self.settings_quality, 30..=95));
                        ui.end_row();

                        ui.label("传输加密");
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut self.settings_encryption, EncryptionMode::Off, "关闭（明文）");
                            ui.radio_value(&mut self.settings_encryption, EncryptionMode::Preferred, "优先加密（推荐）");
                            ui.radio_value(&mut self.settings_encryption, EncryptionMode::Required, "强制加密");
                        });
                        ui.end_row();

                        ui.label("远程会话默认选项");
                        ui.vertical(|ui| {
                            ui.checkbox(&mut self.settings_privacy_lock, "开启隐私屏时锁定被控端本机键鼠（Ctrl+P 解除）");
                            ui.checkbox(&mut self.settings_text_input, "启用 Unicode / 输入法文本直传");
                        });
                        ui.end_row();
                    });
                ui.add_space(4.0);
                ui.label(
                    theme::muted("一次性密码为 6/8/10 位数字，启动时自动生成并在成功用于连接后轮换，也可在“本机”页手动刷新；永久密码为 6-64 个字符，经 Windows DPAPI 加密保存。传输加密默认“优先加密”：双方支持时启用 ChaCha20-Poly1305 帧级加密；一方强制、另一方关闭时连接会被拒绝。控制端口需重启 RustDeskLocal 后生效。")
                        .small(),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(theme::primary_button("保存并应用")).clicked() {
                        self.apply_settings();
                    }
                    if let Some((msg, is_err)) = &self.settings_message {
                        ui.label(
                            RichText::new(msg.clone()).color(if *is_err {
                                colors::DANGER
                            } else {
                                colors::SUCCESS
                            }),
                        );
                    }
                });
            });

            // ---- 安全与访问控制（参照 RustDesk 的密码验证/审批/IP 黑白名单/权限） ----
            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("安全与访问控制").strong().size(15.0));
                ui.add_space(6.0);
                egui::Grid::new("restdesk-security-grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("一次性密码长度");
                        ui.horizontal(|ui| {
                            for len in [6u8, 8, 10] {
                                ui.radio_value(
                                    &mut self.settings_one_time_len,
                                    len,
                                    format!("{len} 位"),
                                );
                            }
                        });
                        ui.end_row();

                        ui.label("密码验证方式");
                        ui.vertical(|ui| {
                            ui.radio_value(
                                &mut self.settings_verification,
                                VerificationMethod::OneTime,
                                "仅一次性密码",
                            );
                            ui.radio_value(
                                &mut self.settings_verification,
                                VerificationMethod::Permanent,
                                "仅永久密码",
                            );
                            ui.radio_value(
                                &mut self.settings_verification,
                                VerificationMethod::Both,
                                "一次性密码或永久密码均可（推荐）",
                            );
                        });
                        ui.end_row();

                        ui.label("永久密码");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.settings_fixed_pwd)
                                    .password(true)
                                    .hint_text("留空表示不设置；设置时 6-64 个字符")
                                    .desired_width(260.0),
                            );
                            ui.label(theme::muted("保存后以 DPAPI 密文落盘").small());
                        });
                        ui.end_row();

                        ui.label("连接审批方式");
                        ui.vertical(|ui| {
                            ui.radio_value(
                                &mut self.settings_approval,
                                ApprovalMode::Password,
                                "密码验证（验证通过即连接）",
                            );
                            ui.radio_value(
                                &mut self.settings_approval,
                                ApprovalMode::Click,
                                "点击同意（无需密码，本机页确认请求）",
                            );
                            ui.radio_value(
                                &mut self.settings_approval,
                                ApprovalMode::Both,
                                "密码 + 点击同意（两者都通过才连接）",
                            );
                        });
                        ui.end_row();

                        ui.label("新会话默认权限");
                        ui.vertical(|ui| {
                            for kind in PermissionKind::ALL {
                                let mut enabled = self.settings_permissions.get(kind);
                                if ui.checkbox(&mut enabled, kind.zh_name()).changed() {
                                    self.settings_permissions.set(kind, enabled);
                                }
                            }
                        });
                        ui.end_row();

                        ui.label("IP 白名单");
                        ui.vertical(|ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut self.settings_ip_whitelist)
                                    .hint_text("每行一条，留空表示不限制；如 192.168.1.0/24 或 192.168.2.*")
                                    .desired_rows(2)
                                    .desired_width(360.0),
                            );
                        });
                        ui.end_row();

                        ui.label("IP 黑名单");
                        ui.vertical(|ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut self.settings_ip_blacklist)
                                    .hint_text("每行一条，优先于白名单；如 192.168.1.99")
                                    .desired_rows(2)
                                    .desired_width(360.0),
                            );
                        });
                        ui.end_row();
                    });
                ui.add_space(4.0);
                ui.label(
                    theme::muted("参照 RustDesk：一次性密码在成功建立会话后自动轮换；永久密码不会自动变化，且不会以明文写入配置文件；IP 规则支持 IPv4/IPv6 单地址、CIDR 网段与 IPv4 通配符（如 192.168.1.*），黑名单优先于白名单。")
                        .small(),
                );
                ui.add_space(8.0);
                if ui.add(theme::primary_button("保存并应用安全设置")).clicked() {
                    self.apply_settings();
                }
            });

            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("文件位置").strong().size(15.0));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(theme::muted("配置文件："));
                    ui.monospace(self.cfg_path.display().to_string());
                });
                ui.horizontal(|ui| {
                    ui.label(theme::muted("日志文件："));
                    ui.monospace(crate::config::log_dir().join("restdesk.log").display().to_string());
                });
                ui.horizontal(|ui| {
                    ui.label(theme::muted("文件接收目录："));
                    ui.monospace(restdesk_platform::system::default_receive_dir().display().to_string());
                });
            });

            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("系统集成与后台运行").strong().size(15.0));
                ui.add_space(4.0);
                ui.checkbox(&mut self.settings_minimize_tray, "关闭主窗口时最小化到系统托盘（后台继续提供被控服务）");
                ui.checkbox(&mut self.settings_start_minimized, "启动后直接隐藏到系统托盘");
                ui.checkbox(&mut self.settings_autostart, "开机自动启动 RustDeskLocal（当前用户注册表 Run 项）");
                ui.label(
                    theme::muted("托盘中右键图标可选择“显示主界面 / 退出 RustDeskLocal”；若托盘创建失败，关闭窗口将直接退出。修改后请点击上方“保存并应用”。")
                        .small(),
                );
            });

            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Windows 防火墙放行").strong().size(15.0));
                    if ui.button("以管理员身份重启（UAC 提权）").clicked() {
                        match system_integration::restart_elevated() {
                            Ok(()) => {
                                self.quitting = true;
                                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            Err(e) => {
                                self.settings_message = Some((format!("提权失败：{e}"), true));
                                self.push_toast("未获得管理员权限", true);
                            }
                        }
                    }
                    if ui.button("一键放行（需管理员权限）").clicked() {
                        match system_integration::apply_firewall_rules(self.cfg.discovery_port, self.cfg.control_port) {
                            Ok(()) => {
                                self.settings_message = Some(("已添加 Windows 防火墙入站放行规则".to_string(), false));
                                self.push_toast("防火墙规则已添加", false);
                            }
                            Err(e) => {
                                self.settings_message = Some((format!("一键放行失败：{e}"), true));
                                self.push_toast("防火墙放行失败（请以管理员身份运行 RustDeskLocal）", true);
                            }
                        }
                    }
                });
                ui.add_space(2.0);
                ui.label(theme::muted("如果其它电脑发现不了本机或连接超时，请以管理员身份运行命令提示符，执行以下命令放行端口：").small());
                ui.add_space(4.0);
                for cmd in firewall_commands(self.cfg.discovery_port, self.cfg.control_port) {
                    ui.horizontal(|ui| {
                        ui.add(egui::Label::new(RichText::new(&cmd).monospace().size(12.0)));
                        if ui.small_button("复制").clicked() {
                            self.copy_text(&cmd, "命令已复制到剪贴板");
                        }
                    });
                }
            });

            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("安全说明与已知限制").strong().size(15.0));
                ui.add_space(4.0);
                for line in [
                    "• 仅接受来自私有网段（10.0.0.0/8、172.16.0.0/12、192.168.0.0/16、127.0.0.0/8）的主控端连接，公网地址一律拒绝；不依赖任何中转节点或打洞服务器。",
                    "• 连接验证参照 RustDesk：支持一次性密码（6/8/10 位，使用后自动轮换）与永久密码（6-64 字符），验证方式可选仅一次性/仅永久/两者；审批方式可选密码验证、点击同意（本机页确认）或密码+点击同意；支持 IP 白名单/黑名单（CIDR 与 IPv4 通配符）。",
                    "• 密码经挑战-响应 HMAC-SHA256 验证，不在网络上明文传输；永久密码通过 Windows DPAPI（当前用户作用域）加密保存，不写明文；旧版明文配置会在首次加载后自动迁移为密文。",
                    "• 会话权限可按连接细粒度授予：键盘/鼠标、剪贴板、文件传输、隐私屏；被控端本机页可在会话中随时切换并立即生效。",
                    "• 传输加密可设置：关闭（明文）、优先加密（默认）、强制加密；开启后所有帧（画面、输入、剪贴板、文件）均使用 ChaCha20-Poly1305 加密与完整性校验，密钥由密码与双方随机数经 HKDF-SHA256 派生。",
                    "• 同一来源 IP 在 2 分钟内连续 5 次密码错误将被锁定 60 秒；同一时间只允许一个主控端会话；禁止主控端连接本机自身。",
                    "• 隐私屏：覆盖全部显示器且遮罩不会被主控端截到（需要 Windows 10 2004 及以上）；可同时锁定被控端本机键鼠，被控端按 Ctrl+P 强制解除。",
                    "• 剪贴板：支持双向文本、图片与文件；主控端复制文件/目录后自动上传并可写入被控端剪贴板，被控端复制文件后主控端可下载并写入本机剪贴板。",
                    "• 文件传输：支持多文件、整个目录（保留目录结构与空目录）、断点续传（.part 临时文件）与取消；支持上传到被控端、按绝对路径下载远端文件与下载远端剪贴板文件。",
                    "• 多显示器：可在会话工具条中切换被控端的任意显示器；画质支持预设、帧率/质量/缩放微调与自适应调整；支持 Unicode/输入法文本直传与 Win 键粘滞转发。",
                    "• 仅限局域网使用：本软件不提供公网中转、打洞或中继功能；请勿将控制端口直接暴露到公网。",
                ] {
                    ui.label(theme::muted(line).size(13.0));
                }
            });
        });
    }

    /// 校验并保存设置页的修改。
    fn apply_settings(&mut self) {
        let mut new_cfg = self.cfg.clone();
        match self.settings_port.trim().parse::<u16>() {
            Ok(p) if p > 0 => new_cfg.control_port = p,
            _ => {
                self.settings_message =
                    Some(("控制端口必须是 1-65535 之间的整数".to_string(), true));
                return;
            }
        }
        let fixed = self.settings_fixed_pwd.trim().to_string();
        if !fixed.is_empty() && !(6..=64).contains(&fixed.len()) {
            self.settings_message = Some((
                "永久密码长度需为 6-64 个字符（留空表示不设置）".to_string(),
                true,
            ));
            return;
        }
        if self.settings_verification == VerificationMethod::Permanent && fixed.is_empty() {
            self.settings_message = Some((
                "验证方式为“仅永久密码”时必须先设置永久密码".to_string(),
                true,
            ));
            return;
        }
        if !matches!(self.settings_one_time_len, 6 | 8 | 10) {
            self.settings_message = Some(("一次性密码长度仅支持 6/8/10 位".to_string(), true));
            return;
        }
        let white = match parse_rule_text(&self.settings_ip_whitelist) {
            Ok(v) => v,
            Err(e) => {
                self.settings_message = Some((format!("IP 白名单规则无效：{e}"), true));
                return;
            }
        };
        let black = match parse_rule_text(&self.settings_ip_blacklist) {
            Ok(v) => v,
            Err(e) => {
                self.settings_message = Some((format!("IP 黑名单规则无效：{e}"), true));
                return;
            }
        };
        new_cfg.fixed_password = fixed;
        new_cfg.one_time_password_len = self.settings_one_time_len;
        new_cfg.verification_method = self.settings_verification;
        new_cfg.approval_mode = self.settings_approval;
        new_cfg.host_permissions = self.settings_permissions;
        new_cfg.ip_whitelist = white;
        new_cfg.ip_blacklist = black;
        new_cfg.fps = self.settings_fps.clamp(1, 60);
        new_cfg.quality = self.settings_quality.clamp(10, 95);
        new_cfg.encryption_mode = self.settings_encryption;
        new_cfg.privacy_lock_input = self.settings_privacy_lock;
        new_cfg.text_input_mode = self.settings_text_input;
        new_cfg.minimize_to_tray = self.settings_minimize_tray;
        new_cfg.start_minimized = self.settings_start_minimized;

        // 开机自启：仅当用户改动勾选状态时写注册表
        let mut autostart_note = String::new();
        if self.settings_autostart != self.autostart_current {
            match system_integration::set_autostart(self.settings_autostart) {
                Ok(()) => {
                    self.autostart_current = self.settings_autostart;
                    autostart_note = if self.settings_autostart {
                        "；已开启开机自启".to_string()
                    } else {
                        "；已关闭开机自启".to_string()
                    };
                }
                Err(e) => {
                    self.settings_message = Some((format!("设置开机自启失败：{e}"), true));
                    return;
                }
            }
        }

        let port_changed = new_cfg.control_port != self.cfg.control_port;
        if let Err(e) = new_cfg.save(&self.cfg_path) {
            self.settings_message = Some((format!("保存配置失败: {e}"), true));
            return;
        }

        // 无需重启即可生效的项：帧率、质量、密码验证/审批、权限、IP 规则、传输加密
        if let Some(h) = &self.host {
            let st = h.state();
            st.set_fps(new_cfg.fps);
            st.set_quality(new_cfg.quality);
            st.set_encryption(new_cfg.encryption_mode);
            if st.one_time_password_len() != new_cfg.one_time_password_len {
                st.set_one_time_password_len(new_cfg.one_time_password_len);
            }
            if st.permanent_password() != new_cfg.fixed_password {
                st.set_permanent_password(&new_cfg.fixed_password);
            }
            st.set_verification(new_cfg.verification_method);
            st.set_approval_mode(new_cfg.approval_mode);
            st.set_default_permissions(new_cfg.host_permissions);
            st.set_ip_rules(new_cfg.ip_whitelist.clone(), new_cfg.ip_blacklist.clone());
        }
        self.cfg = new_cfg;
        let msg = format!(
            "{}{}{}",
            if port_changed {
                "已保存：安全、画质与权限设置已立即生效；控制端口修改需重启 RustDeskLocal 后生效"
            } else {
                "设置已保存并生效"
            },
            autostart_note,
            if self.cfg.minimize_to_tray {
                "；关闭窗口将最小化到托盘"
            } else {
                ""
            }
        );
        self.settings_message = Some((msg, false));
        self.push_toast("设置已保存", false);
    }

    /// 连接对话框（模态窗口）。
    fn show_connect_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.connect_dialog.take() else {
            return;
        };
        // 0 = 保持打开，1 = 取消关闭，2 = 提交连接
        let mut outcome = 0u8;
        let modal = egui::Modal::new(Id::unique("restdesk-connect-dialog")).show(ctx, |ui| {
            ui.set_min_width(430.0);
            ui.heading("连接到远程设备");
            ui.add_space(6.0);
            ui.label(theme::muted(format!("目标：{}", dialog.title)));
            ui.add_space(6.0);

            ui.label(RichText::new("设备地址（IP 或 IP:端口）").size(13.0));
            ui.add(
                egui::TextEdit::singleline(&mut dialog.addr)
                    .hint_text("例如 192.168.1.20:21118")
                    .desired_width(f32::INFINITY)
                    .interactive(!dialog.busy),
            );
            ui.add_space(4.0);
            ui.label(RichText::new("访问密码（一次性密码或永久密码；被控端设为“点击同意”时可留空）").size(13.0));
            let pwd_edit = ui.add(
                egui::TextEdit::singleline(&mut dialog.password)
                    .password(true)
                    .hint_text("请输入访问密码；点击同意模式可留空")
                    .desired_width(f32::INFINITY)
                    .interactive(!dialog.busy),
            );
            let enter_pressed = !dialog.busy && pwd_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

            ui.add_space(6.0);
            ui.label(RichText::new("传输加密").size(13.0));
            ui.add_enabled_ui(!dialog.busy, |ui| {
                ui.horizontal(|ui| {
                    ui.radio_value(&mut dialog.encryption, EncryptionMode::Off, "关闭（明文）");
                    ui.radio_value(&mut dialog.encryption, EncryptionMode::Preferred, "优先加密（推荐）");
                    ui.radio_value(&mut dialog.encryption, EncryptionMode::Required, "强制加密");
                });
                ui.label(
                    theme::muted("与被控端协商：任一方“强制”且另一方“关闭”时拒绝连接；其余情况按优先加密处理")
                        .small(),
                );
            });

            if let Some(err) = &dialog.error {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("× {err}")).color(colors::DANGER));
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if dialog.busy {
                        ui.label(theme::muted("正在连接…（若被控端开启“点击同意”，请等待对方在本机页确认）"));
                        ui.add(egui::Spinner::new());
                    } else {
                        if ui.add(theme::primary_button("连接")).clicked() || enter_pressed {
                            outcome = 2;
                        }
                        if ui.button("取消").clicked() {
                            outcome = 1;
                        }
                    }
                });
            });
        });
        // 点击遮罩或按 Esc 关闭（连接进行中时不响应）
        if modal.should_close() && !dialog.busy {
            outcome = 1;
        }

        match outcome {
            1 => {
                // 用户取消：关闭对话框
            }
            2 => {
                self.submit_connect(&mut dialog);
                self.connect_dialog = Some(dialog);
            }
            _ => {
                self.connect_dialog = Some(dialog);
            }
        }
    }

    /// 底部悬浮提示条。
    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = &self.toast else {
            return;
        };
        let now = Instant::now();
        if now >= toast.until {
            self.toast = None;
            return;
        }
        let remaining = toast.until - now;
        let bg = if toast.is_error {
            Color32::from_rgb(127, 29, 29)
        } else {
            Color32::from_rgb(6, 78, 59)
        };
        egui::Area::new(Id::unique("restdesk-toast"))
            .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -26.0])
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(bg)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&toast.text).color(Color32::WHITE));
                    });
            });
        // 到期后自动消失
        ctx.request_repaint_after(remaining);
    }
}

impl Drop for RustDeskLocalApp {
    fn drop(&mut self) {
        // 先断开远程会话，再停止被控端与发现服务，释放端口
        self.session = None;
        if let Some(mut d) = self.discovery.take() {
            d.stop();
        }
        if let Some(mut h) = self.host.take() {
            h.stop();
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

        // 处于远程会话中：整屏显示会话视图
        if self.session.is_some() {
            let error = self.session.as_mut().and_then(|s| s.take_error());
            if let Some(reason) = error {
                self.session = None;
                self.push_toast(format!("远程会话已结束：{reason}"), true);
            } else if let Some(session) = &mut self.session {
                if session.show(ui) == SessionAction::Disconnect {
                    self.session = None;
                    self.push_toast("已断开远程连接", false);
                }
            }
            self.show_toast(&ctx);
            return;
        }

        self.show_sidebar(ui);
        self.show_page(ui);
        self.show_connect_dialog(&ctx);
        self.show_toast(&ctx);
        // 定期唤醒界面线程：窗口隐藏到托盘期间也能及时同步发现列表、处理会话与托盘事件
        ctx.request_repaint_after(std::time::Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use restdesk_protocol::DEFAULT_DISCOVERY_PORT;

    #[test]
    fn 解析设备地址() {
        assert_eq!(
            parse_target("192.168.1.20", 21118).unwrap(),
            "192.168.1.20:21118".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_target("  192.168.1.20:21119 ", 21118).unwrap(),
            "192.168.1.20:21119".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_target("localhost", 21117).unwrap(),
            "127.0.0.1:21117".parse::<SocketAddr>().unwrap()
        );
        assert_eq!(
            parse_target("LOCALHOST:21118", 21117).unwrap(),
            "127.0.0.1:21118".parse::<SocketAddr>().unwrap()
        );
    }

    #[test]
    fn 非法地址给出中文提示() {
        assert!(
            parse_target("", 21118)
                .unwrap_err()
                .contains("请输入被控端地址")
        );
        assert!(
            parse_target("not-an-ip", 21118)
                .unwrap_err()
                .contains("无效的 IPv4 地址")
        );
        assert!(
            parse_target("192.168.1.20:0", 21118)
                .unwrap_err()
                .contains("不能为 0")
        );
        assert!(
            parse_target("192.168.1.20:abc", 21118)
                .unwrap_err()
                .contains("端口号无效")
        );
        assert!(
            parse_target("192.168.1.20:70000", 21118)
                .unwrap_err()
                .contains("端口号无效")
        );
        assert!(
            parse_target("192.168.1.20:", 21118)
                .unwrap_err()
                .contains("端口号无效")
        );
    }

    #[test]
    fn 防火墙命令包含端口与协议() {
        let cmds = firewall_commands(21117, 21118);
        assert!(cmds[0].contains("protocol=UDP"));
        assert!(cmds[0].contains("localport=21117"));
        assert!(cmds[0].contains("name=\"RustDeskLocal UDP 21117\""));
        assert!(cmds[1].contains("protocol=TCP"));
        assert!(cmds[1].contains("localport=21118"));
        assert!(cmds[1].contains("dir=in action=allow"));

        let custom = firewall_commands(31000, 31001);
        assert!(custom[0].contains("localport=31000"));
        assert!(custom[1].contains("localport=31001"));
    }

    #[test]
    fn 最近连接时间格式化() {
        assert_eq!(format_ago(10_000, 0), "时间未知");
        assert_eq!(format_ago(10_000, 9_000), "刚刚");
        assert_eq!(format_ago(10_000, 15_000), "刚刚");
        assert_eq!(format_ago(600_000, 0 + 60_000), "9 分钟前");
        assert_eq!(format_ago(3_600_000 + 5_000, 5_000), "1 小时前");
        assert_eq!(format_ago(86_400_000 * 3 + 1_000, 1_000), "3 天前");
    }

    #[test]
    fn 默认端口常量符合文档() {
        assert_eq!(DEFAULT_CONTROL_PORT, 21118);
        assert_eq!(DEFAULT_DISCOVERY_PORT, 21117);
    }

    #[test]
    fn 禁止连接本机回环地址与本机网卡地址() {
        let local = vec![Ipv4Addr::new(192, 168, 1, 10), Ipv4Addr::new(10, 0, 0, 5)];
        let mk = |s: &str| s.parse::<SocketAddr>().unwrap();

        // 其它局域网电脑允许连接
        assert!(validate_target_not_self(mk("192.168.1.20:21118"), &local).is_ok());
        // 回环、未指定、本机任一网卡地址一律拒绝
        for bad in [
            "127.0.0.1:21118",
            "127.0.0.2:21118",
            "0.0.0.0:21118",
            "192.168.1.10:21118",
            "10.0.0.5:21119",
        ] {
            let err = validate_target_not_self(mk(bad), &local).unwrap_err();
            assert!(err.contains("不能连接本机"), "{bad} -> {err}");
        }
        // 通过解析得到的 localhost 与本机 IP 同样被拒绝
        let localhost = parse_target("localhost", 21118).unwrap();
        assert!(validate_target_not_self(localhost, &local).is_err());
        let own_ip = parse_target("192.168.1.10:21118", 21118).unwrap();
        assert!(validate_target_not_self(own_ip, &local).is_err());
        // 本机没有任何网卡信息时，回环地址仍被拒绝
        assert!(validate_target_not_self(mk("127.0.0.1:21118"), &[]).is_err());
    }

    #[test]
    fn ip规则文本支持多种分隔并拒绝非法项() {
        let rules = parse_rule_text("192.168.1.*\n10.0.0.5, 192.168.2.0/24；fd00::/8").unwrap();
        assert_eq!(
            rules,
            vec!["192.168.1.*", "10.0.0.5", "192.168.2.0/24", "fd00::/8"]
        );
        assert!(parse_rule_text("   ").unwrap().is_empty());
        assert!(parse_rule_text("192.168.1.10\nnot-an-ip").is_err());
        assert!(parse_rule_text("300.1.1.1").is_err());
        assert!(parse_rule_text("192.168.1.10/33").is_err());
    }
}
