//! 被控端服务：端口监听、会话占位、访问密码、认证失败限速与对外状态。

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use restdesk_platform::system::default_receive_dir;
use restdesk_platform::{
    ClipboardAccess, InputSink, PlatformError, PrivacyShield, ScreenSource, create_clipboard,
    create_input_sink, create_privacy_shield, create_screen_source, create_screen_source_for,
    list_displays,
};
use restdesk_protocol::{DisplayInfo, EncryptionMode};

use crate::session::handle_connection;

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

/// 被控端平台能力后端（生产环境为 [`SystemBackend`]，测试可注入替身）。
pub trait HostBackend: Send + Sync {
    /// 为一次会话创建屏幕采集源（采集源与线程绑定，每个会话新建一个）。
    fn create_screen(&self) -> Result<Box<dyn ScreenSource>, PlatformError>;
    /// 为一次会话创建键鼠输入执行器。
    fn create_input(&self) -> Box<dyn InputSink>;
    /// 为一次会话创建剪贴板访问器。
    fn create_clipboard(&self) -> Box<dyn ClipboardAccess>;
    /// 为一次会话创建隐私屏遮罩控制器。
    fn create_privacy(&self) -> Box<dyn PrivacyShield>;
    /// 枚举全部显示器（返回空列表时由会话层回退为单显示器）。
    fn list_displays(&self) -> Vec<DisplayInfo> {
        Vec::new()
    }
    /// 为一次会话按序号创建显示器采集源（默认回退到主显示器）。
    fn create_screen_for(&self, index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
        let _ = index;
        self.create_screen()
    }
}

/// 真实系统后端：使用 Windows 平台的屏幕采集、SendInput、剪贴板与隐私屏遮罩。
#[derive(Debug, Default)]
pub struct SystemBackend;

impl HostBackend for SystemBackend {
    fn create_screen(&self) -> Result<Box<dyn ScreenSource>, PlatformError> {
        create_screen_source()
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

    fn list_displays(&self) -> Vec<DisplayInfo> {
        list_displays().unwrap_or_default()
    }

    fn create_screen_for(&self, index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
        create_screen_source_for(index)
    }
}

/// 生成 6 位数字随机访问密码（允许前导 0）。
pub fn random_password() -> String {
    use rand::Rng;
    let n: u32 = rand::thread_rng().gen_range(0..1_000_000);
    format!("{n:06}")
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
    /// 初始访问密码（为空时自动生成随机密码）
    pub password: String,
    /// 接收主控端发送文件的保存目录（默认 `下载/RustDeskLocal`）
    pub receive_dir: PathBuf,
    /// 传输加密设置（默认优先加密）
    pub encryption: EncryptionMode,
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
            password: random_password(),
            receive_dir: default_receive_dir(),
            encryption: EncryptionMode::Preferred,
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
}

impl ActiveClient {
    fn new(name: String, addr: SocketAddr) -> Self {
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
        }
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
}

/// 被控端对外状态（线程安全、可跨线程共享）。
pub struct HostState {
    pub device_id: String,
    pub hostname: String,
    control_port: AtomicU16,
    password: RwLock<String>,
    paused: AtomicBool,
    fps: AtomicU8,
    quality: AtomicU8,
    active: Mutex<Option<ActiveClient>>,
    auth_guard: AuthGuard,
    listening: AtomicBool,
    sessions_total: AtomicU64,
    receive_dir: PathBuf,
    last_received: Mutex<Option<String>>,
    encryption: RwLock<EncryptionMode>,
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
            password: RwLock::new(pwd),
            paused: AtomicBool::new(false),
            fps: AtomicU8::new(fps.clamp(1, 60)),
            quality: AtomicU8::new(quality.clamp(10, 95)),
            active: Mutex::new(None),
            auth_guard: AuthGuard::new(),
            listening: AtomicBool::new(false),
            sessions_total: AtomicU64::new(0),
            receive_dir,
            last_received: Mutex::new(None),
            encryption: RwLock::new(EncryptionMode::Preferred),
        }
    }

    /// 当前传输加密设置。
    pub fn encryption(&self) -> EncryptionMode {
        *self.encryption.read().unwrap_or_else(|e| e.into_inner())
    }

    /// 更新传输加密设置（对后续新连接生效）。
    pub fn set_encryption(&self, mode: EncryptionMode) {
        *self.encryption.write().unwrap_or_else(|e| e.into_inner()) = mode;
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

    /// 当前访问密码。
    pub fn password(&self) -> String {
        self.password
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 设置固定访问密码（去首尾空白后长度需在 4..=64 之间），成功返回 `true`。
    pub fn set_password(&self, pwd: &str) -> bool {
        let p = pwd.trim();
        if p.len() < 4 || p.len() > 64 {
            return false;
        }
        *self.password.write().unwrap_or_else(|e| e.into_inner()) = p.to_string();
        true
    }

    /// 生成并应用新的随机访问密码，返回新密码。
    pub fn refresh_password(&self) -> String {
        let p = random_password();
        *self.password.write().unwrap_or_else(|e| e.into_inner()) = p.clone();
        p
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
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.is_some() {
            return None;
        }
        *active = Some(ActiveClient::new(name, addr));
        drop(active);
        self.sessions_total.fetch_add(1, Ordering::Relaxed);
        Some(SessionGuard {
            state: Arc::clone(self),
            active_snapshot: {
                let a = self.active.lock().unwrap_or_else(|e| e.into_inner());
                a.clone()
            },
        })
    }

    fn end_session(&self) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// 会话占位守卫：drop 时释放被控端的“忙碌”状态。
pub struct SessionGuard {
    state: Arc<HostState>,
    active_snapshot: Option<ActiveClient>,
}

impl SessionGuard {
    /// 本会话的活跃客户端信息（用于推流线程更新实时统计）。
    pub fn client(&self) -> ActiveClient {
        self.active_snapshot
            .clone()
            .expect("SessionGuard 创建时必然有活跃客户端")
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.state.end_session();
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
            &config.password,
            config.fps,
            config.quality,
            config.receive_dir.clone(),
        ));
        state.set_control_port(local_addr.port());
        state.set_encryption(config.encryption);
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
    fn 随机密码满足六位数字格式() {
        for _ in 0..50 {
            let p = random_password();
            assert_eq!(p.len(), 6, "密码 {p} 长度不对");
            assert!(p.bytes().all(|b| b.is_ascii_digit()), "密码 {p} 含非数字");
        }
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
    fn 状态密码与帧率画质设置() {
        let state = HostState::new("123456789", "PC", 21118, "", 15, 70, PathBuf::from("."));
        assert_eq!(state.password().len(), 6);

        assert!(state.set_password("  abcd1234  "));
        assert_eq!(state.password(), "abcd1234");
        // 非法长度被拒绝且不改变原密码
        assert!(!state.set_password("abc"));
        assert!(!state.set_password("   "));
        assert!(!state.set_password(&"x".repeat(65)));
        assert_eq!(state.password(), "abcd1234");

        let new_pwd = state.refresh_password();
        assert_eq!(new_pwd.len(), 6);
        assert_eq!(state.password(), new_pwd);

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
        let c = ActiveClient::new("x".into(), "127.0.0.1:1".parse().unwrap());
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
        assert_eq!(cfg.password.len(), 6);
        assert_eq!(
            cfg.receive_dir.file_name().and_then(|s| s.to_str()),
            Some("RustDeskLocal")
        );
    }

    #[test]
    fn 活跃客户端的隐私屏标志与最近接收文件() {
        let c = ActiveClient::new("x".into(), "127.0.0.1:1".parse().unwrap());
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
}
