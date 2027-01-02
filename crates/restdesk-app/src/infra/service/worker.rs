//! 活动控制台会话内的服务 worker：运行被控端与局域网发现，并通过本地管道服务桌面端。
//!
//! worker 由 LocalSystem 服务以 SYSTEM 令牌拉起在交互会话中，因此可以采集锁屏/登录/UAC
//! 安全桌面；需要 `SendSAS` 时通过服务管道请求会话 0 的服务代为执行。

use std::fs;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use restdesk_host::{HostBackend, HostService, SystemBackend};
use restdesk_platform::{
    AudioCapture, ClipboardAccess, CompositeScreenSource, CursorSnapshot, InputSink, PlatformError,
    PrivacyShield, ScreenSource,
};
use restdesk_protocol::{DisplayInfo, SystemActionKind};
use restdesk_transport::discovery::{
    DeviceBook, DiscoveryConfig, DiscoveryHandle, start_discovery,
};

use super::ipc::{
    HostCommand, HostReply, HostSnapshot, ServiceToWorker, ServiceWorkerReply,
    ServiceWorkerRequest, WorkerHello, read_json_msg, write_json_msg,
};
use super::win;
use super::{
    HOST_CONTROL_PIPE, HOST_CONTROL_SDDL, SERVICE_WORKER_PIPE, apply_live_settings,
    chat_entry_views, device_views, fill_snapshot_from_service, start_host_with_config,
};
use crate::config::{self, AppConfig};
use crate::infra::logger::FileLogger;
use crate::infra::secret::SecretScope;

/// 后台服务 worker 进程入口（命令行 `--service-worker --token <hex>`）。
pub fn run_worker(token: String) -> i32 {
    let _ = FileLogger::init(
        config::service_log_dir().join("service.log"),
        log::LevelFilter::Info,
    );
    restdesk_platform::system::enable_dpi_awareness();
    log::info!(
        "服务 worker 启动：PID {}，会话 {:?}",
        win::current_pid(),
        win::current_session_id()
    );

    let stop = Arc::new(AtomicBool::new(false));
    spawn_service_link(&token, Arc::clone(&stop));

    let runtime = match WorkerRuntime::new(token) {
        Ok(rt) => Arc::new(Mutex::new(rt)),
        Err(e) => {
            log::error!("worker 初始化失败: {e}");
            return 1;
        }
    };
    spawn_control_server(Arc::clone(&runtime), Arc::clone(&stop));

    let mut last_host_retry = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(100));
        // 端口被同机本地模式短暂占用时持续重试，避免服务模式被控端一直不可用
        if last_host_retry.elapsed() >= Duration::from_secs(2) {
            last_host_retry = Instant::now();
            let mut rt = runtime.lock().unwrap_or_else(|e| e.into_inner());
            if rt.host.is_none() {
                rt.start_host();
                rt.restart_discovery();
                rt.sync_discovery();
            }
        }
    }
    runtime.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
    log::info!("服务 worker 已停止");
    0
}

/// 与 LocalSystem 服务保持长连接：握手成功后等待 Stop 指令；连接断开也视为退出信号。
fn spawn_service_link(token: &str, stop: Arc<AtomicBool>) {
    let token = token.to_string();
    thread::spawn(move || {
        // 服务刚拉起 worker 时管道可能尚未就绪，短暂重试
        let mut last_err = String::new();
        for _ in 0..50 {
            match win::connect_pipe(SERVICE_WORKER_PIPE) {
                Ok(mut file) => {
                    if write_json_msg(
                        &mut file,
                        &WorkerHello {
                            token: token.clone(),
                        },
                    )
                    .is_err()
                    {
                        last_err = "发送 worker 握手失败".to_string();
                        break;
                    }
                    match read_json_msg::<_, ServiceToWorker>(&mut file) {
                        Ok(ServiceToWorker::HelloAck { ok: true, .. }) => {
                            log::info!("worker 与服务握手成功");
                            // 长连接阻塞等待服务下发 Stop；连接断开（服务停止）时退出
                            match read_json_msg::<_, ServiceToWorker>(&mut file) {
                                Ok(ServiceToWorker::Stop) => {
                                    log::info!("收到服务停止指令");
                                }
                                _ => log::warn!("服务连接已断开，worker 退出"),
                            }
                            stop.store(true, Ordering::SeqCst);
                            return;
                        }
                        Ok(ServiceToWorker::HelloAck { ok: false, error }) => {
                            last_err = error.unwrap_or_else(|| "服务拒绝握手".to_string());
                            break;
                        }
                        Ok(_) | Err(_) => {
                            last_err = "服务握手响应异常".to_string();
                            break;
                        }
                    }
                }
                Err(e) => {
                    last_err = e;
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
        log::error!("连接后台服务失败: {last_err}");
        stop.store(true, Ordering::SeqCst);
    });
}

/// 请求 LocalSystem 服务发送 Ctrl+Alt+Del。
fn request_service_sas(token: &str) -> Result<(), String> {
    let mut file = win::connect_pipe(SERVICE_WORKER_PIPE)?;
    write_json_msg(
        &mut file,
        &ServiceWorkerRequest::SendSas {
            token: token.to_string(),
        },
    )
    .map_err(|e| e.to_string())?;
    let reply: ServiceWorkerReply = read_json_msg(&mut file).map_err(|e| e.to_string())?;
    if reply.ok {
        Ok(())
    } else {
        Err(reply
            .error
            .unwrap_or_else(|| "服务未能发送 Ctrl+Alt+Del".to_string()))
    }
}

/// 请求 LocalSystem 服务把 worker 切换到指定 Windows 登录会话。
fn request_service_switch_session(token: &str, sid: u32) -> Result<(), String> {
    let mut file = win::connect_pipe(SERVICE_WORKER_PIPE)?;
    write_json_msg(
        &mut file,
        &ServiceWorkerRequest::SwitchSession {
            token: token.to_string(),
            sid,
        },
    )
    .map_err(|e| e.to_string())?;
    let reply: ServiceWorkerReply = read_json_msg(&mut file).map_err(|e| e.to_string())?;
    if reply.ok {
        Ok(())
    } else {
        Err(reply
            .error
            .unwrap_or_else(|| "服务未能切换 Windows 登录会话".to_string()))
    }
}

/// 服务模式被控端后端：其余平台能力沿用 [`SystemBackend`]，仅 Ctrl+Alt+Del 交由服务执行。
struct ServiceBackend {
    token: String,
}

impl HostBackend for ServiceBackend {
    fn create_screen(&self) -> Result<Box<dyn ScreenSource>, PlatformError> {
        SystemBackend.create_screen()
    }

    fn create_screen_with_options(
        &self,
        options: restdesk_platform::ScreenCaptureOptions,
    ) -> Result<Box<dyn ScreenSource>, PlatformError> {
        SystemBackend.create_screen_with_options(options)
    }

    fn create_input(&self) -> Box<dyn InputSink> {
        SystemBackend.create_input()
    }

    fn create_clipboard(&self) -> Box<dyn ClipboardAccess> {
        SystemBackend.create_clipboard()
    }

    fn create_privacy(&self) -> Box<dyn PrivacyShield> {
        SystemBackend.create_privacy()
    }

    fn cursor_snapshot(&self) -> Option<CursorSnapshot> {
        SystemBackend.cursor_snapshot()
    }

    fn list_displays(&self) -> Vec<DisplayInfo> {
        SystemBackend.list_displays()
    }

    fn focused_window_center(&self) -> Option<(i32, i32)> {
        SystemBackend.focused_window_center()
    }

    fn create_screen_for(&self, index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
        SystemBackend.create_screen_for(index)
    }

    fn create_screen_for_with_options(
        &self,
        index: u32,
        options: restdesk_platform::ScreenCaptureOptions,
    ) -> Result<Box<dyn ScreenSource>, PlatformError> {
        SystemBackend.create_screen_for_with_options(index, options)
    }

    fn create_all_screens(&self) -> Result<CompositeScreenSource, PlatformError> {
        SystemBackend.create_all_screens()
    }

    fn create_all_screens_with_options(
        &self,
        options: restdesk_platform::ScreenCaptureOptions,
    ) -> Result<CompositeScreenSource, PlatformError> {
        SystemBackend.create_all_screens_with_options(options)
    }

    fn supports_audio(&self) -> bool {
        SystemBackend.supports_audio()
    }

    fn create_audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
        SystemBackend.create_audio_capture()
    }

    fn create_audio_capture_for(
        &self,
        input: &str,
    ) -> Result<Box<dyn AudioCapture>, PlatformError> {
        SystemBackend.create_audio_capture_for(input)
    }

    fn perform_system_action(&self, action: SystemActionKind) -> Result<(), String> {
        match action {
            SystemActionKind::CtrlAltDel => request_service_sas(&self.token),
            SystemActionKind::Lock | SystemActionKind::Restart => {
                SystemBackend.perform_system_action(action)
            }
        }
    }

    fn set_block_input(&self, enabled: bool) -> Result<(), String> {
        SystemBackend.set_block_input(enabled)
    }

    fn supports_remove_wallpaper(&self) -> bool {
        SystemBackend.supports_remove_wallpaper()
    }

    fn remove_wallpaper(&self) -> Result<(), String> {
        SystemBackend.remove_wallpaper()
    }

    fn restore_wallpaper(&self) -> Result<(), String> {
        SystemBackend.restore_wallpaper()
    }

    fn is_service_process(&self) -> bool {
        true
    }

    fn main_window_open(&self) -> bool {
        restdesk_platform::is_main_window_open()
    }

    /// 参照 RustDesk `is_self_service_running()` + `idd_impl`：仅后台服务模式上报支持
    /// 虚拟显示器（Windows 10 2004 及以上），本地直连模式不显示该入口。
    fn supports_virtual_display(&self) -> bool {
        restdesk_platform::virtual_display::virtual_display_supported()
    }

    fn virtual_display_count(&self) -> u32 {
        restdesk_platform::virtual_display::virtual_display_active_count() as u32
    }

    /// 参照 RustDesk `toggle_virtual_display`：Amyuni 方案下 `on=true` 增加一块，
    /// `display=-1` 拔出全部，其余 `on=false` 移除一块；返回操作后的活动数量。
    fn toggle_virtual_display(&self, display: i32, on: bool) -> Result<u32, String> {
        if on {
            restdesk_platform::virtual_display::plug_in_virtual_display()
                .map_err(|e| e.to_string())?;
        } else if display == -1 {
            restdesk_platform::virtual_display::remove_all_virtual_displays()
                .map_err(|e| e.to_string())?;
        } else {
            restdesk_platform::virtual_display::plug_out_virtual_display()
                .map_err(|e| e.to_string())?;
        }
        Ok(restdesk_platform::virtual_display::virtual_display_active_count() as u32)
    }

    fn reset_virtual_displays(&self) -> Result<(), String> {
        restdesk_platform::virtual_display::remove_all_virtual_displays().map_err(|e| e.to_string())
    }

    /// 仅后台服务模式可共享多个 Windows 登录会话（参照 RustDesk `get_available_sessions`）。
    fn list_windows_sessions(&self) -> Vec<restdesk_protocol::WindowsSession> {
        win::list_logon_sessions()
    }

    fn current_windows_session_id(&self) -> u32 {
        win::current_session_id().unwrap_or(0)
    }

    fn switch_windows_session(&self, sid: u32) -> Result<(), String> {
        request_service_switch_session(&self.token, sid)
    }
}

/// worker 运行时状态：持有被控端、发现服务、配置与最近快照。
struct WorkerRuntime {
    token: String,
    cfg: AppConfig,
    hostname: String,
    receive_dir: PathBuf,
    recording_dir: PathBuf,
    host: Option<HostService>,
    host_error: Option<String>,
    discovery: Option<DiscoveryHandle>,
    book: Arc<DeviceBook>,
}

impl WorkerRuntime {
    fn new(token: String) -> Result<Self, String> {
        let path = config::service_config_path();
        let hostname = restdesk_platform::system::hostname();
        let username = std::env::var("USERNAME").unwrap_or_else(|_| "SYSTEM".to_string());
        let seed = format!("{hostname}|{username}|restdesk-local");
        let cfg = AppConfig::load_or_init_scoped(&path, &seed, SecretScope::Machine);
        let receive_dir = restdesk_platform::system::service_receive_dir();
        let _ = fs::create_dir_all(&receive_dir);
        // 服务模式录像目录：取配置中的绝对路径，否则回退 ProgramData 下的安装数据目录
        let recording_dir = cfg.service_recording_directory();
        if !cfg.service_recording_dir.trim().is_empty()
            && !std::path::Path::new(cfg.service_recording_dir.trim()).is_absolute()
        {
            log::warn!(
                "配置的服务录像目录不是绝对路径，已回退默认目录: {}",
                cfg.service_recording_dir
            );
        }
        let mut rt = Self {
            token,
            cfg,
            hostname,
            receive_dir,
            recording_dir,
            host: None,
            host_error: None,
            discovery: None,
            book: Arc::new(DeviceBook::new()),
        };
        rt.start_host();
        rt.restart_discovery();
        rt.sync_discovery();
        Ok(rt)
    }

    fn start_host(&mut self) {
        if let Some(mut old) = self.host.take() {
            old.stop();
        }
        let backend = Arc::new(ServiceBackend {
            token: self.token.clone(),
        });
        match start_host_with_config(
            &self.cfg,
            &self.hostname,
            self.receive_dir.clone(),
            self.recording_dir.clone(),
            backend,
        ) {
            Ok(svc) => {
                log::info!(
                    "服务模式被控端已启动：监听 0.0.0.0:{}",
                    svc.local_addr().port()
                );
                self.host = Some(svc);
                self.host_error = None;
            }
            Err(e) => {
                log::error!("{e}");
                self.host_error = Some(e);
                self.host = None;
            }
        }
    }

    fn restart_discovery(&mut self) {
        if let Some(mut old) = self.discovery.take() {
            old.stop();
        }
        self.book = Arc::new(DeviceBook::new());
        if !self.cfg.discovery_enabled {
            log::info!("服务配置已关闭局域网自动发现");
            return;
        }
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
                log::info!("服务模式局域网发现已启动（UDP {}）", handle.local_addr());
                self.book = handle.book();
                self.discovery = Some(handle);
            }
            Err(e) => {
                log::error!("服务模式局域网发现启动失败: {e}");
                self.discovery = None;
            }
        }
    }

    fn sync_discovery(&self) {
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

    fn reload_config(&mut self) -> Result<(), String> {
        let path = config::service_config_path();
        let mut new_cfg = AppConfig::load_scoped(&path, SecretScope::Machine);
        let username = std::env::var("USERNAME").unwrap_or_else(|_| "SYSTEM".to_string());
        new_cfg.sanitize(&format!("{}|{}|restdesk-local", self.hostname, username));
        let old = self.cfg.clone();
        let host_restart = old.control_port != new_cfg.control_port
            || old.device_id != new_cfg.device_id
            || old.discovery_enabled != new_cfg.discovery_enabled
            || old.discovery_port != new_cfg.discovery_port;
        let discovery_restart = old.control_port != new_cfg.control_port
            || old.device_id != new_cfg.device_id
            || old.discovery_enabled != new_cfg.discovery_enabled
            || old.discovery_port != new_cfg.discovery_port
            || (new_cfg.discovery_enabled && self.discovery.is_none());
        self.cfg = new_cfg;
        let recording_dir = self.cfg.service_recording_directory();
        if recording_dir != self.recording_dir {
            log::info!("服务模式录像目录已更新为 {}", recording_dir.display());
            self.recording_dir = recording_dir;
        }

        let host_rebuilt = host_restart || self.host.is_none();
        if host_rebuilt {
            self.start_host();
            // 控制端口可能因占用回退，发现公告使用实际监听端口
            self.restart_discovery();
        } else if let Some(h) = &self.host {
            apply_live_settings(&h.state(), &self.cfg);
            h.state().set_recording_dir(&self.recording_dir);
            if discovery_restart {
                self.restart_discovery();
            }
        }
        self.sync_discovery();
        if self.host.is_none()
            && let Some(err) = &self.host_error
        {
            return Err(err.clone());
        }
        Ok(())
    }

    fn snapshot(&mut self) -> HostSnapshot {
        let mut snap = HostSnapshot {
            service_mode: true,
            device_id: self.cfg.device_id.clone(),
            hostname: self.hostname.clone(),
            control_port: self.cfg.control_port,
            one_time_password: String::new(),
            permanent_password: self.cfg.fixed_password.clone(),
            verification_method: self.cfg.verification_method,
            approval_mode: self.cfg.approval_mode,
            receive_dir: self.receive_dir.display().to_string(),
            discovery_enabled: self.cfg.discovery_enabled,
            discovery_running: self.discovery.is_some(),
            discovery_udp_port: self.cfg.discovery_port,
            devices: device_views(&self.book),
            ..HostSnapshot::default()
        };
        if let Some(svc) = &self.host {
            fill_snapshot_from_service(&mut snap, svc, true);
            let st = svc.state();
            snap.chat_entries = chat_entry_views(st.take_chat_entries());
            snap.pending_trusted_clients = st.take_pending_trusted_clients();
        } else {
            snap.running = false;
            snap.error = self
                .host_error
                .clone()
                .or_else(|| Some("被控端未启动".to_string()));
        }
        snap
    }

    fn handle_command(&mut self, cmd: HostCommand) -> HostReply {
        match cmd {
            HostCommand::Poll => HostReply::Snapshot {
                snapshot: Box::new(self.snapshot()),
            },
            HostCommand::RefreshPassword => match &self.host {
                Some(h) => {
                    h.state().refresh_password();
                    HostReply::Ok
                }
                None => HostReply::Error {
                    message: "被控端未启动".to_string(),
                },
            },
            HostCommand::SetPaused { paused } => match &self.host {
                Some(h) => {
                    h.state().set_paused(paused);
                    self.sync_discovery();
                    HostReply::Bool { value: true }
                }
                None => HostReply::Error {
                    message: "被控端未启动".to_string(),
                },
            },
            HostCommand::RespondApproval { token, accept } => match &self.host {
                Some(h) => HostReply::Bool {
                    value: h.state().respond_approval(token, accept),
                },
                None => HostReply::Bool { value: false },
            },
            HostCommand::RespondVoiceCall { accept } => match &self.host {
                Some(h) => HostReply::Bool {
                    value: h.state().respond_voice_call(accept),
                },
                None => HostReply::Bool { value: false },
            },
            HostCommand::SetActivePermission { kind, enabled } => match &self.host {
                Some(h) => HostReply::Bool {
                    value: h
                        .state()
                        .set_active_permission(kind.to_permission(), enabled),
                },
                None => HostReply::Bool { value: false },
            },
            HostCommand::SendChat { text } => match &self.host {
                Some(h) => match h.state().send_chat(&text) {
                    Ok(_) => HostReply::Ok,
                    Err(e) => HostReply::Error { message: e },
                },
                None => HostReply::Error {
                    message: "被控端未启动".to_string(),
                },
            },
            HostCommand::ReloadConfig => match self.reload_config() {
                Ok(()) => HostReply::Ok,
                Err(e) => HostReply::Error { message: e },
            },
            HostCommand::DiscoverRefresh => match &self.discovery {
                Some(d) => HostReply::Count { value: d.query() },
                None => HostReply::Error {
                    message: "局域网发现服务未启动".to_string(),
                },
            },
            HostCommand::DiscoverAddTarget { addr } => match addr.parse::<std::net::SocketAddr>() {
                Ok(sock) => match &self.discovery {
                    Some(d) => {
                        d.add_target(sock);
                        HostReply::Ok
                    }
                    None => HostReply::Error {
                        message: "局域网发现服务未启动".to_string(),
                    },
                },
                Err(_) => HostReply::Error {
                    message: "地址格式无效".to_string(),
                },
            },
            HostCommand::RegisterSwitchExpect {
                peer_device_id,
                uuid,
            } => match &self.host {
                Some(h) => match h.state().register_switch_expect(&peer_device_id, &uuid) {
                    Ok(()) => HostReply::Ok,
                    Err(e) => HostReply::Error { message: e },
                },
                None => HostReply::Error {
                    message: "被控端未启动".to_string(),
                },
            },
            HostCommand::SendSwitchBack => match &self.host {
                Some(h) => match h.state().send_switch_back() {
                    Ok(()) => HostReply::Ok,
                    Err(e) => HostReply::Error { message: e },
                },
                None => HostReply::Error {
                    message: "被控端未启动".to_string(),
                },
            },
        }
    }

    fn shutdown(&mut self) {
        if let Some(mut d) = self.discovery.take() {
            d.stop();
        }
        if let Some(mut h) = self.host.take() {
            h.stop();
        }
    }
}

/// 启动桌面端控制管道服务线程。
fn spawn_control_server(runtime: Arc<Mutex<WorkerRuntime>>, stop: Arc<AtomicBool>) {
    let exe = fs::canonicalize(std::env::current_exe().unwrap_or_default())
        .unwrap_or_else(|_| PathBuf::from("RustDeskLocal.exe"));
    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let server = match win::PipeServer::create(HOST_CONTROL_PIPE, HOST_CONTROL_SDDL) {
                Ok(s) => s,
                Err(e) => {
                    log::error!("创建被控控制管道失败: {e}");
                    thread::sleep(Duration::from_millis(500));
                    continue;
                }
            };
            let Ok(file) = server.accept() else {
                continue;
            };
            let runtime = Arc::clone(&runtime);
            let exe = exe.clone();
            thread::spawn(move || handle_control_client(file, runtime, exe));
        }
    });
}

/// 校验并处理一个桌面端控制连接（每次请求一个短连接）。
fn handle_control_client(mut file: fs::File, runtime: Arc<Mutex<WorkerRuntime>>, exe: PathBuf) {
    // 只接受当前 worker 会话内、同一可执行文件的客户端
    let allowed = match win::pipe_client_identity(
        file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE
    ) {
        Some((pid, session)) => {
            let same_session = Some(session) == win::current_session_id();
            let same_exe = win::process_image_path(pid)
                .is_some_and(|image| win::same_executable(&image, &exe));
            same_session && same_exe
        }
        None => false,
    };
    if !allowed {
        return;
    }
    let cmd: HostCommand = match read_json_msg(&mut file) {
        Ok(cmd) => cmd,
        Err(_) => return,
    };
    let reply = runtime
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .handle_command(cmd);
    let _ = write_json_msg(&mut file, &reply);
}
