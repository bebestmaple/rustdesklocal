//! Windows 后台服务模式：服务进程（LocalSystem）、活动会话 worker、本地 IPC 与安装卸载。
//!
//! 参考 RustDesk 的常驻服务架构：
//! - 服务常驻会话 0，负责拉起/看护活动控制台会话内的 SYSTEM worker，并代为执行 `SendSAS`；
//! - worker 负责屏幕采集、输入注入与文件接收，因此锁屏、登录界面与 UAC 安全桌面均可控制；
//! - 桌面端通过本地命名管道向 worker 发送控制命令，并轮询统一的 [`HostSnapshot`]。
//! - 未安装服务时，桌面端仍在进程内直接运行被控端（局域网普通场景）。

pub mod client;
pub mod daemon;
pub mod ipc;
pub mod win;
pub mod worker;

use std::path::PathBuf;

use restdesk_host::{ActiveClient, HostConfig, HostService, HostState};
use restdesk_transport::discovery::DeviceBook;

use crate::config::AppConfig;

use self::ipc::{ActiveClientView, PendingSwitchView};

pub use client::ServiceHostClient;
pub use ipc::{ApprovalView, ChatEntryView, DeviceView, HostSnapshot, VoiceCallView};
pub use win::ServiceState;

/// Windows 服务名（SCM 内部名称）。
pub const SERVICE_NAME: &str = "RustDeskLocal";
/// Windows 服务显示名。
pub const SERVICE_DISPLAY_NAME: &str = "RustDeskLocal Service";
/// 服务与 worker 之间通信的命名管道。
pub const SERVICE_WORKER_PIPE: &str = r"\\.\pipe\RustDeskLocalServiceWorker";
/// worker 与桌面端之间通信的命名管道。
pub const HOST_CONTROL_PIPE: &str = r"\\.\pipe\RustDeskLocalHostControl";
/// 桌面端控制管道安全描述符：SYSTEM、管理员与已登录交互用户可读写。
pub const HOST_CONTROL_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;AU)";

/// 后台服务是否已安装（不区分是否正在运行）。
pub fn is_installed() -> bool {
    win::is_installed()
}

/// 查询后台服务当前状态。
pub fn query_state() -> ServiceState {
    win::query_state()
}

/// 根据应用配置构造被控端启动配置（本地模式与后台服务 worker 共用）。
pub fn host_config_from_app(
    cfg: &AppConfig,
    hostname: &str,
    receive_dir: PathBuf,
    recording_dir: PathBuf,
) -> HostConfig {
    let mut hc = HostConfig::new(
        cfg.device_id.clone(),
        hostname.to_string(),
        cfg.control_port,
    );
    hc.fps = cfg.fps;
    hc.quality = cfg.quality;
    hc.dxgi_capture = cfg.dxgi_capture;
    hc.adaptive_bitrate = cfg.adaptive_bitrate;
    hc.audio_input = cfg.audio_input.clone();
    hc.auto_record_incoming = cfg.auto_record_incoming;
    hc.remove_wallpaper_incoming = cfg.remove_wallpaper_incoming;
    hc.auto_disconnect = cfg.auto_disconnect;
    hc.auto_disconnect_timeout_minutes = cfg.auto_disconnect_timeout_minutes;
    hc.only_allow_conn_window_open = cfg.only_allow_conn_window_open;
    hc.share_rdp = cfg.share_rdp;
    hc.recording_dir = recording_dir;
    hc.encryption = cfg.encryption_mode;
    hc.password = cfg.fixed_password.clone();
    hc.totp_secret = cfg.totp_secret.clone();
    hc.identity_secret_hex = cfg.host_identity_secret.clone();
    hc.trusted_clients = cfg.trusted_clients.clone();
    hc.one_time_password_len = cfg.one_time_password_len;
    hc.allow_numeric_one_time_password = cfg.allow_numeric_one_time_password;
    hc.verification = cfg.verification_method;
    hc.approval_mode = cfg.approval_mode;
    hc.permissions = cfg.host_permissions;
    hc.ip_whitelist = cfg.ip_whitelist.clone();
    hc.ip_blacklist = cfg.ip_blacklist.clone();
    hc.id_whitelist = cfg.id_whitelist.clone();
    hc.enable_trusted_devices = cfg.enable_trusted_devices;
    hc.receive_dir = receive_dir;
    hc
}

/// 把配置中可热更新的字段应用到运行中的被控端状态（本地模式与服务模式共用）。
pub fn apply_live_settings(st: &HostState, cfg: &AppConfig) {
    st.set_fps(cfg.fps);
    st.set_quality(cfg.quality);
    st.set_dxgi_capture(cfg.dxgi_capture);
    st.set_adaptive_bitrate(cfg.adaptive_bitrate);
    st.set_audio_input(&cfg.audio_input);
    st.set_auto_record_incoming(cfg.auto_record_incoming);
    st.set_remove_wallpaper_incoming(cfg.remove_wallpaper_incoming);
    st.set_auto_disconnect(cfg.auto_disconnect);
    st.set_auto_disconnect_timeout_minutes(cfg.auto_disconnect_timeout_minutes);
    st.set_only_allow_conn_window_open(cfg.only_allow_conn_window_open);
    st.set_share_rdp(cfg.share_rdp);
    st.set_encryption(cfg.encryption_mode);
    st.set_totp_secret(&cfg.totp_secret);
    st.set_trusted_clients(cfg.trusted_clients.clone());
    if st.allow_numeric_one_time_password() != cfg.allow_numeric_one_time_password {
        st.set_allow_numeric_one_time_password(cfg.allow_numeric_one_time_password);
    }
    if st.one_time_password_len() != cfg.one_time_password_len {
        st.set_one_time_password_len(cfg.one_time_password_len);
    }
    if st.permanent_password() != cfg.fixed_password {
        st.set_permanent_password(&cfg.fixed_password);
    }
    st.set_verification(cfg.verification_method);
    st.set_approval_mode(cfg.approval_mode);
    st.set_default_permissions(cfg.host_permissions);
    st.set_ip_rules(cfg.ip_whitelist.clone(), cfg.ip_blacklist.clone());
    st.set_id_whitelist(cfg.id_whitelist.clone());
    st.set_enable_trusted_devices(cfg.enable_trusted_devices);
}

/// 把运行中的被控端状态写入快照。
pub fn fill_snapshot_from_service(snap: &mut HostSnapshot, svc: &HostService, service_mode: bool) {
    let st = svc.state();
    snap.running = true;
    snap.service_mode = service_mode;
    snap.error = None;
    snap.device_id = st.device_id.clone();
    snap.hostname = st.hostname.clone();
    snap.control_port = svc.local_addr().port();
    snap.one_time_password = st.one_time_password();
    snap.permanent_password = st.permanent_password();
    snap.verification_method = st.verification();
    snap.approval_mode = st.approval_mode();
    snap.paused = st.is_paused();
    snap.busy = st.is_busy();
    snap.sessions_total = st.sessions_total();
    snap.receive_dir = st.receive_dir().display().to_string();
    snap.last_received_file = st.last_received_file();
    snap.active = st.active().map(active_client_view);
    snap.pending_approval = st.pending_approval().map(|req| ApprovalView {
        token: req.token,
        client_name: req.client_name,
        addr: req.addr.to_string(),
        waited_secs: req.requested_at.elapsed().as_secs(),
    });
    snap.pending_voice_call = st.pending_voice_call().map(|req| VoiceCallView {
        req_timestamp: req.req_timestamp,
        waited_secs: req.requested_at.elapsed().as_secs(),
    });
    snap.voice_call_active = st.is_voice_call_active();
    snap.pending_switch = st.take_switch_outbound().map(|req| PendingSwitchView {
        uuid: req.uuid,
        target_addr: req.target_addr.to_string(),
        peer_device_id: req.peer_device_id,
        peer_name: req.peer_name,
    });
}

/// 活跃会话转为可序列化快照。
fn active_client_view(client: ActiveClient) -> ActiveClientView {
    ActiveClientView {
        name: client.name.clone(),
        addr: client.addr.to_string(),
        elapsed_secs: client.since.elapsed().as_secs(),
        frames: client.frames.load(std::sync::atomic::Ordering::Relaxed),
        bytes: client.bytes.load(std::sync::atomic::Ordering::Relaxed),
        fps: client.fps(),
        privacy_on: client.is_privacy_on(),
        privacy_locked: client.is_privacy_locked(),
        encrypted: client.is_encrypted(),
        permissions: client.permissions(),
        from_switch: client.is_from_switch(),
        view_camera: client.is_view_camera(),
        file_transfer: client.is_file_transfer(),
        terminal: client.is_terminal(),
        port_forward: client.is_port_forward(),
    }
}

/// 聊天记录转为 IPC 快照条目。
pub fn chat_entry_views(entries: Vec<restdesk_host::ChatLogEntry>) -> Vec<ChatEntryView> {
    entries
        .into_iter()
        .map(|e| ChatEntryView {
            from_controller: e.from_controller,
            text: e.text,
            time_ms: e.time_ms,
        })
        .collect()
}

/// 发现设备簿转为快照设备列表。
pub fn device_views(book: &DeviceBook) -> Vec<DeviceView> {
    book.list()
        .into_iter()
        .map(|d| DeviceView {
            device_id: d.device_id,
            hostname: d.hostname,
            ip: d.ip.octets(),
            port: d.port,
            version: d.version,
            busy: d.busy,
            paused: d.paused,
        })
        .collect()
}

/// 启动/重启被控端服务，失败时返回错误文本（便于界面直接展示）。
pub fn start_host_with_config(
    cfg: &AppConfig,
    hostname: &str,
    receive_dir: PathBuf,
    recording_dir: PathBuf,
    backend: std::sync::Arc<dyn restdesk_host::HostBackend>,
) -> Result<HostService, String> {
    let hc = host_config_from_app(cfg, hostname, receive_dir, recording_dir);
    HostService::start(hc, backend).map_err(|e| {
        format!(
            "被控端启动失败：无法监听 TCP 端口 {}（{e}）。端口可能已被其它程序占用，可在“设置”中更换端口并重启 RustDeskLocal。",
            cfg.control_port
        )
    })
}

/// 桌面端本地模式使用的默认接收目录。
pub fn local_receive_dir() -> PathBuf {
    restdesk_platform::system::default_receive_dir()
}

/// 桌面端本地模式使用的录像目录：取配置中的 `recording_dir`，为空时回退 `Videos\RustDeskLocal`。
pub fn local_recording_dir(cfg: &AppConfig) -> PathBuf {
    cfg.recording_directory()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 应用配置映射并热更新_directx_采集开关() {
        let mut cfg = AppConfig::default();
        cfg.device_id = "123456789".into();
        let mut hc = host_config_from_app(&cfg, "PC", PathBuf::from("TMP"), PathBuf::from("REC"));
        assert!(hc.dxgi_capture, "默认配置应开启 DirectX 采集");
        assert!(hc.adaptive_bitrate, "默认配置应开启自适应码率");
        assert!(hc.audio_input.is_empty(), "默认应采集系统声音环回");
        assert!(!hc.auto_record_incoming, "默认不自动录制传入会话");
        assert!(!hc.remove_wallpaper_incoming, "默认不移除传入会话桌面壁纸");
        assert!(!hc.auto_disconnect, "默认不自动关闭不活跃会话");
        assert_eq!(hc.auto_disconnect_timeout_minutes, 10);
        assert!(!hc.only_allow_conn_window_open);
        assert!(hc.enable_trusted_devices);
        assert!(!hc.allow_numeric_one_time_password);
        assert_eq!(hc.recording_dir, PathBuf::from("REC"));
        cfg.dxgi_capture = false;
        cfg.adaptive_bitrate = false;
        cfg.audio_input = "测试麦克风".into();
        cfg.auto_record_incoming = true;
        cfg.remove_wallpaper_incoming = true;
        cfg.auto_disconnect = true;
        cfg.auto_disconnect_timeout_minutes = 25;
        cfg.only_allow_conn_window_open = true;
        cfg.id_whitelist = vec!["111222333".into(), "987654*".into()];
        cfg.enable_trusted_devices = false;
        cfg.allow_numeric_one_time_password = true;
        let hc_off = host_config_from_app(&cfg, "PC", PathBuf::from("TMP"), PathBuf::from("REC"));
        assert!(!hc_off.dxgi_capture);
        assert!(!hc_off.adaptive_bitrate);
        assert_eq!(hc_off.audio_input, "测试麦克风");
        assert!(hc_off.auto_record_incoming);
        assert!(hc_off.remove_wallpaper_incoming);
        assert!(hc_off.auto_disconnect);
        assert_eq!(hc_off.auto_disconnect_timeout_minutes, 25);
        assert!(hc_off.only_allow_conn_window_open);
        assert_eq!(hc_off.id_whitelist, vec!["111222333", "987654*"]);
        assert!(!hc_off.enable_trusted_devices);
        assert!(hc_off.allow_numeric_one_time_password);
        assert_eq!(hc_off.recording_dir, PathBuf::from("REC"));

        // 用临时端口启动真实被控端验证热更新（不创建任何采集源）
        hc.control_port = 0;
        let svc =
            HostService::start(hc, std::sync::Arc::new(restdesk_host::SystemBackend)).unwrap();
        apply_live_settings(&svc.state(), &cfg);
        assert!(!svc.state().dxgi_capture());
        assert!(!svc.state().adaptive_bitrate());
        assert_eq!(svc.state().audio_input(), "测试麦克风");
        assert!(svc.state().auto_record_incoming());
        assert!(svc.state().remove_wallpaper_incoming());
        assert!(svc.state().auto_disconnect());
        assert_eq!(svc.state().auto_disconnect_timeout_minutes(), 25);
        assert!(svc.state().only_allow_conn_window_open());
        assert_eq!(svc.state().id_whitelist(), vec!["111222333", "987654*"]);
        assert!(!svc.state().enable_trusted_devices());
        assert!(svc.state().allow_numeric_one_time_password());
        assert!(
            svc.state()
                .one_time_password()
                .bytes()
                .all(|b| b.is_ascii_digit())
        );
        assert_eq!(svc.state().recording_dir(), PathBuf::from("REC"));
        cfg.dxgi_capture = true;
        cfg.adaptive_bitrate = true;
        cfg.audio_input.clear();
        cfg.auto_record_incoming = false;
        cfg.remove_wallpaper_incoming = false;
        cfg.auto_disconnect = false;
        cfg.auto_disconnect_timeout_minutes = 0;
        cfg.only_allow_conn_window_open = false;
        cfg.id_whitelist.clear();
        cfg.enable_trusted_devices = true;
        cfg.allow_numeric_one_time_password = false;
        apply_live_settings(&svc.state(), &cfg);
        assert!(svc.state().dxgi_capture());
        assert!(svc.state().adaptive_bitrate());
        assert!(svc.state().audio_input().is_empty());
        assert!(!svc.state().auto_record_incoming());
        assert!(!svc.state().remove_wallpaper_incoming());
        assert!(!svc.state().auto_disconnect());
        // 参照 RustDesk：超时为 0 时回退默认 10 分钟
        assert_eq!(svc.state().auto_disconnect_timeout_minutes(), 10);
        assert!(!svc.state().only_allow_conn_window_open());
        assert!(svc.state().id_whitelist().is_empty());
        assert!(svc.state().enable_trusted_devices());
        assert!(!svc.state().allow_numeric_one_time_password());
        assert!(svc.state().one_time_password().bytes().all(|b| {
            (b.is_ascii_lowercase() || b.is_ascii_digit()) && ![b'0', b'1', b'l', b'o'].contains(&b)
        }));
    }

    #[test]
    fn 本地录像目录优先使用自定义目录且空值回退默认() {
        let mut cfg = AppConfig::default();
        cfg.device_id = "123456789".into();
        assert_eq!(
            local_recording_dir(&cfg),
            restdesk_platform::system::default_recording_dir()
        );
        cfg.recording_dir = r"  D:\RemoteRecordings  ".into();
        assert_eq!(
            local_recording_dir(&cfg),
            PathBuf::from(r"D:\RemoteRecordings")
        );
        cfg.recording_dir = "   ".into();
        assert_eq!(
            local_recording_dir(&cfg),
            restdesk_platform::system::default_recording_dir()
        );
    }
}
