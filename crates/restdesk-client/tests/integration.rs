//! 被控端 + 主控端端到端集成测试。
//!
//! 全部走回环 TCP（127.0.0.1），被控端使用测试替身后端（合成屏幕 + 记录型输入 + 内存剪贴板
//! + 记录型隐私屏），不触碰真实屏幕、鼠标、系统剪贴板，也不会弹出真实隐私屏遮罩。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::thread::sleep;
use std::time::{Duration, Instant};

use restdesk_client::{
    AudioPlayback, ClientEvent, ClientSession, ConnectError, ConnectOptions, FileTransferUpdate,
    TransferDirection,
};
use restdesk_host::testing::TestBackend;
use restdesk_host::{HostBackend, HostConfig, HostService, HostState, SystemBackend};
use restdesk_platform::{ClipboardAccess, CursorShape, CursorSnapshot, PrivacyShield};
use restdesk_protocol::{
    ALL_DISPLAYS_INDEX, ApprovalMode, AuthFail, BlockInputState, CLIPBOARD_FORMAT_EXCEL_XML,
    ClipboardEntry, ClipboardFormat, ConnType, CursorDataMsg, EncryptionMode, FrameKind,
    InputEvent, KeyCode, MouseButton, OwnedVideoFrame, PermissionKind, Permissions, PrivacyMode,
    SystemActionKind, TerminalResponseMsg, VerificationMethod,
};
use restdesk_transport::Conn;

static NEXT_TEMP: AtomicU32 = AtomicU32::new(0);

/// 测试用临时目录，析构时删除。
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("restdesk-it-{}-{}-{}", std::process::id(), tag, n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 启动一台使用测试后端的被控端（端口由系统分配，接收目录使用临时目录）。
fn start_test_host(
    backend: &TestBackend,
    password: &str,
) -> (HostService, Arc<HostState>, std::net::SocketAddr) {
    let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let recv_dir =
        std::env::temp_dir().join(format!("restdesk-it-recv-{}-{}", std::process::id(), n));
    let (host, state, addr) = start_test_host_with_dir(backend, password, recv_dir.clone());
    let _ = std::fs::remove_dir_all(&recv_dir);
    (host, state, addr)
}

/// 启动测试被控端并指定接收目录（便于验证文件传输落盘位置）。
fn start_test_host_with_dir(
    backend: &TestBackend,
    password: &str,
    receive_dir: PathBuf,
) -> (HostService, Arc<HostState>, std::net::SocketAddr) {
    start_test_host_with_options(backend, password, "123456789", "TEST-HOST", receive_dir)
}

/// 启动测试被控端并自定义设备码与主机名（用于两台设备的切换控制端测试）。
fn start_test_host_with_options(
    backend: &TestBackend,
    password: &str,
    device_id: &str,
    hostname: &str,
    receive_dir: PathBuf,
) -> (HostService, Arc<HostState>, std::net::SocketAddr) {
    let mut cfg = HostConfig::new(device_id, hostname, 0);
    cfg.password = password.to_string();
    cfg.fps = 25;
    cfg.quality = 80;
    cfg.receive_dir = receive_dir;
    let backend_arc: Arc<dyn HostBackend> = Arc::new(backend.clone());
    let host = HostService::start(cfg, backend_arc).expect("启动被控端失败");
    // 监听地址是 0.0.0.0:port，回环连接需改用 127.0.0.1:port
    let addr = std::net::SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        host.local_addr().port(),
    );
    let state = host.state();
    (host, state, addr)
}

/// 在超时时间内等待满足条件的事件（不满足条件的事件会被丢弃）。
fn wait_for<F: Fn(&ClientEvent) -> bool>(
    session: &ClientSession,
    timeout: Duration,
    pred: F,
) -> Option<ClientEvent> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ev) => {
                if pred(&ev) {
                    return Some(ev);
                }
            }
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(5)),
            Err(TryRecvError::Disconnected) => return None,
        }
    }
    None
}

/// 收集一段时间内到达的全部会话事件（测试中用于断言“没有收到某类事件”）。
fn collect_events_for(session: &ClientSession, duration: Duration) -> Vec<ClientEvent> {
    let deadline = Instant::now() + duration;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ev) => out.push(ev),
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(5)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    out
}

/// 收集会话事件直到满足条件或超时，保留满足条件前到达的全部事件。
fn collect_events_until<F: Fn(&[ClientEvent]) -> bool>(
    session: &ClientSession,
    timeout: Duration,
    done: F,
) -> Vec<ClientEvent> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        if done(&out) {
            break;
        }
        match session.events().try_recv() {
            Ok(ev) => out.push(ev),
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(5)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    out
}

/// 在超时时间内等待某个条件成立。
fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        sleep(Duration::from_millis(10));
    }
    pred()
}

/// 尝试连接并返回错误（成功时 panic 并关闭会话）。
fn expect_connect_error(addr: std::net::SocketAddr, password: &str) -> ConnectError {
    match ClientSession::connect(ConnectOptions::new(addr, password, "测试主控端")) {
        Ok(mut s) => {
            s.close();
            panic!("本应连接失败，但认证成功了");
        }
        Err(e) => e,
    }
}

#[test]
fn 正确密码连接并完成完整会话流程() {
    let backend = TestBackend::new(320, 240);
    let (mut host, state, addr) = start_test_host(&backend, "880012");

    let mut session = ClientSession::connect(ConnectOptions::new(addr, "880012", "测试主控端"))
        .expect("应连接成功");
    // 会话信息
    assert_eq!(session.info().hostname, "TEST-HOST");
    assert_eq!(session.info().device_id, "123456789");
    assert_eq!(session.info().screen_width, 320);
    assert_eq!(session.info().screen_height, 240);
    assert_eq!(session.info().fps, 25);
    assert_eq!(session.info().quality, 80);
    assert_eq!(session.info().display_index, 0);
    assert_eq!(session.info().displays.len(), 2, "测试后端提供两块显示器");
    assert!(session.is_connected());
    // 默认（优先加密 + 优先加密）应启用帧级加密
    assert!(session.is_encrypted());
    assert!(state.active().is_some_and(|a| a.is_encrypted()));

    // ---- 收帧：至少 2 帧、JPEG 头合法、序号递增 ----
    let mut frames: Vec<OwnedVideoFrame> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && frames.len() < 2 {
        match session.events().try_recv() {
            Ok(ClientEvent::Frame(f)) => frames.push(f),
            _ => sleep(Duration::from_millis(5)),
        }
    }
    assert!(frames.len() >= 2, "应收至少 2 帧，实际 {}", frames.len());
    assert_eq!(frames[0].width, 320);
    assert_eq!(frames[0].height, 240);
    let jpeg = frames[0].jpeg().expect("视频帧应为 JPEG");
    assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
    assert!(frames[1].seq > frames[0].seq, "帧序号应递增");

    // ---- 被控端状态：忙碌、客户端名称、采集源创建一次 ----
    let active = state.active().expect("应有活跃会话");
    assert_eq!(active.name, "测试主控端");
    assert!(active.addr.ip().is_loopback());
    assert!(state.is_busy());
    assert_eq!(backend.screen_created_count(), 1);
    // 推流统计应有更新
    assert!(
        wait_until(Duration::from_secs(3), || active
            .frames
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 2),
        "被控端推流帧计数应递增"
    );

    // ---- 键鼠输入：主控端发送 -> 被控端执行 ----
    session
        .send_input(&InputEvent::MouseMove { x: 100, y: 80 })
        .unwrap();
    session
        .send_input(&InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
            x: 100,
            y: 80,
        })
        .unwrap();
    session
        .send_input(&InputEvent::Key {
            code: KeyCode::Enter,
            pressed: true,
            mode: restdesk_protocol::KeyboardMode::Translate,
        })
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || backend.input_events().len() >= 3),
        "被控端应记录到 3 条输入事件"
    );
    let events = backend.input_events();
    assert_eq!(events[0], InputEvent::MouseMove { x: 100, y: 80 });
    assert_eq!(
        events[1],
        InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
            x: 100,
            y: 80
        }
    );
    assert_eq!(
        events[2],
        InputEvent::Key {
            code: KeyCode::Enter,
            pressed: true,
            mode: restdesk_protocol::KeyboardMode::Translate,
        }
    );

    // ---- 剪贴板：主控端 -> 被控端 ----
    session.send_clipboard("来自主控端的剪贴板").unwrap();
    let host_clip = backend.clipboard();
    assert!(
        wait_until(Duration::from_secs(3), || {
            host_clip.lock().unwrap().get_text().as_deref() == Some("来自主控端的剪贴板")
        }),
        "被控端剪贴板应被写入"
    );

    // ---- 剪贴板：被控端 -> 主控端 ----
    host_clip.lock().unwrap().set_text("来自被控端的剪贴板");
    let got = wait_for(
        &session,
        Duration::from_secs(3),
        |e| matches!(e, ClientEvent::Clipboards(c) if c.text.as_deref() == Some("来自被控端的剪贴板")),
    );
    assert!(got.is_some(), "主控端应收到被控端剪贴板变化");

    // ---- 防回环：主控端写入被控端的内容不应被再推回主控端 ----
    let deadline = Instant::now() + Duration::from_millis(800);
    let mut looped_back = false;
    while Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ClientEvent::Clipboards(c)) if c.text.as_deref() == Some("来自主控端的剪贴板") =>
            {
                looped_back = true;
            }
            _ => sleep(Duration::from_millis(5)),
        }
    }
    assert!(!looped_back, "被控端不应回发主控端刚写入的剪贴板内容");

    // ---- 画质调整不报错 ----
    session.send_quality(30, 90, 100).unwrap();

    // ---- 心跳延迟（读线程每 2 秒发一次 Ping）----
    let latency = wait_for(&session, Duration::from_secs(5), |e| {
        matches!(e, ClientEvent::Latency(_))
    });
    assert!(latency.is_some(), "应收到心跳延迟事件");
    if let Some(ClientEvent::Latency(ms)) = latency {
        assert!(ms < 2000, "回环延迟不应超过 2 秒，实际 {ms}ms");
    }

    // ---- 主动断开：被控端释放忙碌状态 ----
    session.close();
    assert!(!session.is_connected());
    // 幂等关闭
    session.close();
    assert!(
        wait_until(Duration::from_secs(4), || !state.is_busy()),
        "断开后被控端应释放会话占位"
    );
    assert_eq!(state.sessions_total(), 1);

    host.stop();
    assert!(!host.is_running());
}

#[test]
fn 错误密码被拒绝且单次失败后仍可用正确密码连接() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");

    let err = expect_connect_error(addr, "000000");
    assert_eq!(err, ConnectError::Auth(AuthFail::BadPassword));
    assert!(err.zh_message().contains("密码错误"));

    // 一次失败不应触发锁定
    let mut session = ClientSession::connect(ConnectOptions::new(addr, "880012", "测试主控端"))
        .expect("失败 1 次后正确密码应能连接");
    session.close();
    host.stop();
}

#[test]
fn 连续五次错误密码后触发临时锁定() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");

    for i in 0..5 {
        let err = expect_connect_error(addr, "111111");
        assert_eq!(
            err,
            ConnectError::Auth(AuthFail::BadPassword),
            "第 {} 次",
            i + 1
        );
    }
    // 第 6 次即使密码正确也应被拒绝（锁定期间统一返回密码错误）
    let err = expect_connect_error(addr, "880012");
    assert_eq!(err, ConnectError::Auth(AuthFail::BadPassword));
    host.stop();
}

#[test]
fn 已有主控端在线时第二个连接被拒绝为忙碌() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");

    let mut first = ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端一"))
        .expect("第一路应成功");
    assert!(state.is_busy());

    let err = expect_connect_error(addr, "880012");
    assert_eq!(err, ConnectError::Auth(AuthFail::Busy));
    assert!(err.zh_message().contains("正在被其他主控端控制"));

    // 第一路断开后，第二路可以成功连接
    first.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    let mut second = ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端二"))
        .expect("断开后应可重连");
    assert_eq!(state.active().unwrap().name, "主控端二");
    second.close();
    host.stop();
}

#[test]
fn 被控端暂停时拒绝连接恢复后允许连接() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");

    state.set_paused(true);
    let err = expect_connect_error(addr, "880012");
    assert_eq!(err, ConnectError::Auth(AuthFail::Paused));
    assert!(err.zh_message().contains("暂停"));

    state.set_paused(false);
    let mut session = ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端"))
        .expect("恢复后应可连接");
    session.close();
    host.stop();
}

#[test]
fn 握手阶段收到非认证帧时服务端主动断开() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");

    let mut conn = Conn::connect(addr, Some(Duration::from_secs(3))).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    // 首帧应为挑战
    let (kind, payload) = conn.read_frame().unwrap();
    assert_eq!(kind, FrameKind::Challenge);
    let challenge: restdesk_protocol::Challenge = restdesk_protocol::decode_msg(&payload).unwrap();
    assert_eq!(challenge.protocol, restdesk_protocol::PROTOCOL_VERSION);
    assert_eq!(challenge.device_id, "123456789");
    assert_eq!(challenge.hostname, "TEST-HOST");
    assert_eq!(challenge.nonce.len(), 32);

    // 发送一个不应出现在握手阶段的帧类型：服务端应断开连接
    conn.write_frame(FrameKind::Ping, b"{\"ts_ms\":1}").unwrap();
    let r = conn.read_frame();
    assert!(r.is_err(), "服务端应断开异常握手连接，实际: {r:?}");
    host.stop();
}

#[test]
fn 通过公开_udp_端口的_conn_手工完成认证流程() {
    // 用协议层手工拼接整个握手，验证协议本身可被第三方实现（非 Rust 客户端也能对接）
    use restdesk_protocol::auth::compute_hmac_hex;
    use restdesk_protocol::{
        AuthRequest, AuthResult, Challenge, EphemeralKeypair, HandshakeTranscript, HostIdentity,
        PROTOCOL_VERSION, decode_hex32, decode_msg, encode_msg, handshake_transcript,
    };

    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");

    let mut conn = Conn::connect(addr, Some(Duration::from_secs(3))).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let (kind, payload) = conn.read_frame().unwrap();
    assert_eq!(kind, FrameKind::Challenge);
    let challenge: Challenge = decode_msg(&payload).unwrap();
    assert_eq!(challenge.protocol, PROTOCOL_VERSION);
    assert_eq!(
        challenge.host_identity_pub,
        state.host_identity_public_hex(),
        "Challenge 应携带被控端当前长期身份公钥"
    );
    let host_ephemeral_pub = decode_hex32(&challenge.host_ephemeral_pub).unwrap();
    let client_ephemeral = EphemeralKeypair::generate();

    let hmac = compute_hmac_hex("880012", &challenge.nonce);
    let req = AuthRequest {
        client_name: "手工客户端".into(),
        hmac,
        want_control: true,
        client_nonce: String::new(),
        encryption: EncryptionMode::Off,
        totp_code: String::new(),
        client_device_id: String::new(),
        trust_token: String::new(),
        remember_device: false,
        switch_uuid: String::new(),
        conn_type: restdesk_protocol::ConnType::Desktop,
        client_ephemeral_pub: client_ephemeral.public_hex(),
        video_codecs: Vec::new(),
        terminal_service_id: String::new(),
        terminal_persistent: false,
        port_forward_host: String::new(),
        port_forward_port: 0,
        video_i444: false,
    };
    conn.write_frame(FrameKind::Auth, &encode_msg(&req).unwrap())
        .unwrap();

    let (kind, payload) = conn.read_frame().unwrap();
    assert_eq!(kind, FrameKind::AuthResult);
    let result: AuthResult = decode_msg(&payload).unwrap();
    assert!(result.ok);
    assert!(!result.encryption, "手工客户端关闭加密时应使用明文");
    // 明文会话同样校验被控端身份签名，保证握手参数未被篡改
    let transcript = handshake_transcript(&HandshakeTranscript {
        protocol: challenge.protocol,
        device_id: &challenge.device_id,
        hostname: &challenge.hostname,
        host_nonce: &challenge.nonce,
        client_nonce: &req.client_nonce,
        hmac: &req.hmac,
        client_name: &req.client_name,
        client_device_id: &req.client_device_id,
        switch_uuid: &req.switch_uuid,
        conn_type: req.conn_type.code(),
        terminal_service_id: &req.terminal_service_id,
        terminal_persistent: req.terminal_persistent,
        port_forward_host: &req.port_forward_host,
        port_forward_port: req.port_forward_port,
        challenge_encryption: challenge.encryption.code(),
        client_encryption: req.encryption.code(),
        approval_mode: challenge.approval_mode.code(),
        host_ephemeral_pub,
        client_ephemeral_pub: client_ephemeral.public_bytes(),
        encryption: result.encryption,
    });
    HostIdentity::verify(
        &challenge.host_identity_pub,
        &transcript,
        &result.host_signature,
    )
    .expect("手工客户端应能校验被控端握手签名");
    let info = result.info.unwrap();
    assert_eq!(info.screen_width, 64);
    assert_eq!(info.screen_height, 48);

    // 首帧视频应为合法 JPEG
    let (kind, payload) = conn.read_frame().unwrap();
    assert_eq!(kind, FrameKind::VideoFrame);
    let frame = restdesk_protocol::decode_video_payload(&payload).unwrap();
    assert_eq!(frame.width, 64);
    assert_eq!(frame.height, 48);
    assert_eq!(&frame.data[..2], &[0xFF, 0xD8]);

    // 发 Bye 正常结束
    let bye = restdesk_protocol::ByeMsg {
        reason: "测试结束".into(),
    };
    conn.write_frame(FrameKind::Bye, &encode_msg(&bye).unwrap())
        .unwrap();
    host.stop();
}

#[test]
fn 隐私屏开关经被控端确认并在断开会话时自动关闭() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    // 初始：记录型遮罩未开启，也没有主动推送的 Privacy 事件
    assert!(!backend.privacy().is_enabled());

    // 开启：被控端回发 enabled=true，遮罩状态与活跃客户端信息同步更新
    session.send_privacy(true, true, PrivacyMode::Auto).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Privacy(_))
    });
    assert!(
        matches!(ev, Some(ClientEvent::Privacy(true))),
        "应收到开启确认: {ev:?}"
    );
    assert!(backend.privacy().is_enabled());
    assert!(
        backend.privacy().last_lock_input(),
        "应把锁定键鼠选项传给被控端"
    );
    assert!(wait_until(Duration::from_secs(3), || {
        state
            .active()
            .is_some_and(|a| a.is_privacy_on() && a.is_privacy_locked())
    }));

    // 关闭：回发 enabled=false
    session
        .send_privacy(false, false, PrivacyMode::Auto)
        .unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Privacy(_))
    });
    assert!(
        matches!(ev, Some(ClientEvent::Privacy(false))),
        "应收到关闭确认: {ev:?}"
    );
    assert!(!backend.privacy().is_enabled());
    assert!(wait_until(Duration::from_secs(3), || {
        state.active().is_some_and(|a| !a.is_privacy_on())
    }));

    // 再次开启后直接断开：会话结束必须自动撤下遮罩并释放占位
    session
        .send_privacy(true, false, PrivacyMode::Auto)
        .unwrap();
    assert!(matches!(
        wait_for(&session, Duration::from_secs(3), |e| matches!(
            e,
            ClientEvent::Privacy(true)
        )),
        Some(ClientEvent::Privacy(true))
    ));
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    assert!(
        !backend.privacy().is_enabled(),
        "会话结束后隐私屏遮罩应自动关闭"
    );

    host.stop();
}

#[test]
fn 系统不支持隐私屏时返回关闭状态() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    backend.privacy().set_fail_on_enable(true);

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    session
        .send_privacy(true, false, PrivacyMode::Auto)
        .unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Privacy(_))
    });
    assert!(
        matches!(ev, Some(ClientEvent::Privacy(false))),
        "不支持时应回发关闭状态: {ev:?}"
    );
    assert!(!backend.privacy().is_enabled());
    assert!(state.active().is_some_and(|a| !a.is_privacy_on()));

    session.close();
    host.stop();
}

#[test]
fn 隐私屏虚拟显示模式请求透传并开启锁定() {
    let backend = TestBackend::new(64, 48);
    let (host, state, addr) = start_test_host(&backend, "880013");
    let session = ClientSession::connect(ConnectOptions::new(addr, "880013", "主控端")).unwrap();

    // 强制 VirtualDisplay 模式：被控端不应切换到放大镜采集，由虚拟显示路线负责遮蔽
    let magnifier_before = backend.magnifier_screen_created_count();
    session
        .send_privacy(true, true, PrivacyMode::VirtualDisplay)
        .unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Privacy(_))
    });
    assert!(
        matches!(ev, Some(ClientEvent::Privacy(true))),
        "应收到虚拟显示隐私屏开启确认: {ev:?}"
    );
    assert_eq!(
        backend.privacy().last_mode(),
        Some(PrivacyMode::VirtualDisplay)
    );
    assert!(backend.privacy().is_enabled());
    assert!(backend.privacy().input_locked());
    assert_eq!(
        backend.magnifier_screen_created_count(),
        magnifier_before,
        "虚拟显示模式不应创建放大镜采集源"
    );
    assert!(wait_until(Duration::from_secs(3), || {
        state
            .active()
            .is_some_and(|a| a.is_privacy_on() && a.is_privacy_locked())
    }));

    session
        .send_privacy(false, false, PrivacyMode::VirtualDisplay)
        .unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Privacy(_))
    });
    assert!(
        matches!(ev, Some(ClientEvent::Privacy(false))),
        "应收到虚拟显示隐私屏关闭确认: {ev:?}"
    );
    assert!(!backend.privacy().is_enabled());
    assert!(!backend.privacy().input_locked());
    drop(host);
}

#[test]
fn 隐私屏放大镜兼容模式切换采集源() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    // 强制 Magnifier 模式：被控端应先切换为放大镜兼容采集，再创建遮罩
    let created_before = backend.magnifier_screen_created_count();
    session
        .send_privacy(true, false, PrivacyMode::Magnifier)
        .unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Privacy(_))
    });
    assert!(
        matches!(ev, Some(ClientEvent::Privacy(true))),
        "应收到开启确认: {ev:?}"
    );
    assert_eq!(backend.privacy().last_mode(), Some(PrivacyMode::Magnifier));
    assert!(backend.privacy().is_enabled());
    assert!(
        backend.magnifier_screen_created_count() > created_before,
        "应以放大镜兼容模式创建采集源"
    );
    assert!(backend.last_capture_magnifier());
    assert!(wait_until(Duration::from_secs(3), || {
        state
            .active()
            .is_some_and(|a| a.is_privacy_on() && !a.is_privacy_locked())
    }));

    // 关闭隐私屏后应恢复普通采集源
    session
        .send_privacy(false, false, PrivacyMode::Magnifier)
        .unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Privacy(_))
    });
    assert!(
        matches!(ev, Some(ClientEvent::Privacy(false))),
        "应收到关闭确认: {ev:?}"
    );
    assert!(!backend.privacy().is_enabled());
    assert!(
        wait_until(Duration::from_secs(3), || {
            !backend.last_capture_magnifier()
        }),
        "关闭隐私屏后应恢复普通采集源"
    );

    session.close();
    host.stop();
}

/// 收集文件传输事件，直到收齐 `expect_count` 个已结束的文件。
fn collect_finished_transfers(
    session: &ClientSession,
    expect_count: usize,
    timeout: Duration,
) -> HashMap<u32, FileTransferUpdate> {
    let deadline = Instant::now() + timeout;
    let mut finished: HashMap<u32, FileTransferUpdate> = HashMap::new();
    while Instant::now() < deadline && finished.len() < expect_count {
        match session.events().try_recv() {
            Ok(ClientEvent::FileTransfer(u)) => {
                assert!(u.transferred <= u.total, "进度不应超过总量: {u:?}");
                if u.finished {
                    finished.insert(u.id, u);
                }
            }
            Ok(_) => {}
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(5)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    finished
}

#[test]
fn 发送多个文件到被控端并写入被控端剪贴板() {
    let recv = TempDir::new("recv");
    let src = TempDir::new("src");
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) =
        start_test_host_with_dir(&backend, "880012", recv.path().to_path_buf());

    // 准备：大于一个数据块（64 KiB）的二进制文件、空文件、中文文件名
    let big_data: Vec<u8> = (0..200_000u32)
        .map(|i| (i.wrapping_mul(31) % 251) as u8)
        .collect();
    let big = src.path().join("report.bin");
    std::fs::write(&big, &big_data).unwrap();
    let empty = src.path().join("空文件.txt");
    std::fs::write(&empty, b"").unwrap();
    let chinese = src.path().join("中文 名称.txt");
    std::fs::write(&chinese, "你好，RustDeskLocal".as_bytes()).unwrap();

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    let ids = session
        .send_files(&[big.clone(), empty.clone(), chinese.clone()], true)
        .unwrap();
    assert_eq!(ids, vec![1, 2, 3]);

    let finished = collect_finished_transfers(&session, 3, Duration::from_secs(10));
    assert_eq!(finished.len(), 3, "应收到 3 个文件的完成事件: {finished:?}");
    for id in [1u32, 2, 3] {
        let u = finished.get(&id).expect("缺少文件完成事件");
        assert!(u.ok, "文件 {id} 应发送成功: {u:?}");
        assert!(u.error.is_none());
        assert_eq!(u.transferred, u.total);
        assert!(u.remote_path.is_some(), "成功事件应带被控端保存路径");
    }

    // 落盘内容与源文件逐一比对（文件名含中文与空格）
    assert_eq!(
        std::fs::read(recv.path().join("report.bin")).unwrap(),
        big_data
    );
    assert_eq!(
        std::fs::read(recv.path().join("空文件.txt")).unwrap().len(),
        0
    );
    assert_eq!(
        std::fs::read(recv.path().join("中文 名称.txt")).unwrap(),
        "你好，RustDeskLocal".as_bytes()
    );
    let big_remote = finished[&1].remote_path.clone().unwrap();
    assert!(
        big_remote.ends_with("report.bin"),
        "remote_path={big_remote}"
    );
    // 被控端状态记录最近接收的文件（应为最后一个文件）
    assert!(wait_until(Duration::from_secs(2), || {
        state
            .last_received_file()
            .is_some_and(|p| p.ends_with("中文 名称.txt"))
    }));

    // 全部成功后应通知被控端把 3 个文件放入其剪贴板（供被控端 Ctrl+V 粘贴）
    let host_clip = backend.clipboard();
    assert!(
        wait_until(Duration::from_secs(3), || host_clip
            .lock()
            .unwrap()
            .get_files()
            .len()
            == 3),
        "被控端剪贴板应包含 3 个文件"
    );
    let files = host_clip.lock().unwrap().get_files();
    let names: Vec<String> = files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, vec!["report.bin", "空文件.txt", "中文 名称.txt"]);
    for p in &files {
        assert!(p.exists(), "剪贴板中的文件应真实存在: {p:?}");
    }

    // 文件剪贴板不应被当成文本回发给主控端
    let deadline = Instant::now() + Duration::from_millis(800);
    while Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ClientEvent::Clipboards(c)) => {
                panic!("文件剪贴板不应作为多格式内容回发: {c:?}")
            }
            Ok(_) => {}
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(5)),
            Err(TryRecvError::Disconnected) => break,
        }
    }

    session.close();
    host.stop();
}

#[test]
fn 文件参数非法时立即返回错误且不产生传输事件() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let src = TempDir::new("src-bad");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    let err = session.send_files(&[], false).unwrap_err();
    assert!(err.contains("没有要发送的文件"), "err={err}");
    let missing = src.path().join("不存在.txt");
    let err = session.send_files(&[missing], false).unwrap_err();
    assert!(err.contains("无法读取文件"), "err={err}");
    // 再混入一个合法文件：整批仍应被拒绝（先校验全部）
    let ok_file = src.path().join("ok.txt");
    std::fs::write(&ok_file, "ok").unwrap();
    let err = session
        .send_files(&[ok_file, src.path().join("missing2.txt")], false)
        .unwrap_err();
    assert!(err.contains("无法读取文件"), "err={err}");
    // 没有任何文件传输事件产生
    sleep(Duration::from_millis(200));
    assert!(!matches!(
        session.events().try_recv(),
        Ok(ClientEvent::FileTransfer(_))
    ));

    session.close();
    host.stop();
}

#[test]
fn 被控端无法创建接收目录时主控端收到失败事件() {
    let tmp = TempDir::new("blocked");
    // 用普通文件占住目录位置，使被控端的 create_dir_all 失败
    let blocker = tmp.path().join("blocker");
    std::fs::write(&blocker, "x").unwrap();
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) =
        start_test_host_with_dir(&backend, "880012", blocker.join("recv-subdir"));

    let src = TempDir::new("src-blocked");
    let file = src.path().join("a.txt");
    std::fs::write(&file, b"hello").unwrap();

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    let ids = session.send_files(&[file], true).unwrap();
    assert_eq!(ids, vec![1]);
    let finished = collect_finished_transfers(&session, 1, Duration::from_secs(5));
    let u = finished.get(&1).expect("应收到失败事件");
    assert!(u.finished && !u.ok, "{u:?}");
    let err = u.error.clone().unwrap_or_default();
    assert!(err.contains("创建接收目录失败"), "err={err}");
    assert!(u.remote_path.is_none());
    // 失败时不应通知写剪贴板
    assert!(backend.clipboard().lock().unwrap().get_files().is_empty());

    session.close();
    host.stop();
}

#[test]
fn 发送过程中断开连接时文件传输线程能及时结束() {
    let recv = TempDir::new("recv-drop");
    let src = TempDir::new("src-drop");
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) =
        start_test_host_with_dir(&backend, "880012", recv.path().to_path_buf());

    // 4 MiB 文件：在回环上需要多个数据块，断开时发送线程应快速停止
    let big = src.path().join("big.bin");
    std::fs::write(&big, vec![0xABu8; 4 * 1024 * 1024]).unwrap();

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    let ids = session.send_files(&[big], false).unwrap();
    assert_eq!(ids.len(), 1);
    // 开始后立刻关闭会话
    session.close();
    // close 已清空等待表并关闭连接：不应卡住（这里能执行到说明 close 返回）
    assert!(!session.is_connected());
    host.stop();
}

/// 使用指定加密模式连接被控端。
fn connect_with_encryption(
    addr: std::net::SocketAddr,
    encryption: EncryptionMode,
) -> Result<ClientSession, ConnectError> {
    let mut opts = ConnectOptions::new(addr, "880012", "加密测试主控端");
    opts.encryption = encryption;
    ClientSession::connect(opts)
}

#[test]
fn 传输加密协商矩阵覆盖关闭优先与强制() {
    use EncryptionMode::*;
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");

    // (被控端设置, 主控端设置, 是否启用加密；None 表示应返回加密要求冲突)
    let cases: &[(EncryptionMode, EncryptionMode, Option<bool>)] = &[
        (Preferred, Preferred, Some(true)),
        (Required, Required, Some(true)),
        (Required, Preferred, Some(true)),
        (Preferred, Required, Some(true)),
        (Off, Off, Some(false)),
        (Off, Preferred, Some(false)),
        (Preferred, Off, Some(false)),
        (Required, Off, None),
        (Off, Required, None),
    ];
    for (host_mode, client_mode, expect) in cases {
        state.set_encryption(*host_mode);
        match connect_with_encryption(addr, *client_mode) {
            Ok(mut session) => {
                let encrypted =
                    expect.unwrap_or_else(|| panic!("{host_mode:?}/{client_mode:?} 应冲突"));
                assert_eq!(
                    session.is_encrypted(),
                    encrypted,
                    "host={host_mode:?} client={client_mode:?}"
                );
                // 加密或明文模式下都能正常完成心跳与输入（单次心跳间隔 2 秒，留足并行测试调度余量）
                let got = wait_for(&session, Duration::from_secs(6), |e| {
                    matches!(e, ClientEvent::Latency(_))
                });
                assert!(
                    got.is_some(),
                    "host={host_mode:?} client={client_mode:?} 应收到心跳"
                );
                session
                    .send_input(&InputEvent::MouseMove { x: 1, y: 2 })
                    .unwrap();
                assert!(wait_until(Duration::from_secs(3), || {
                    backend
                        .input_events()
                        .contains(&InputEvent::MouseMove { x: 1, y: 2 })
                }));
                session.close();
                assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
            }
            Err(ConnectError::Auth(AuthFail::EncryptionMismatch)) => {
                assert!(
                    expect.is_none(),
                    "host={host_mode:?} client={client_mode:?} 不应冲突"
                );
            }
            Err(other) => panic!("host={host_mode:?} client={client_mode:?} 连接失败: {other:?}"),
        }
    }
    host.stop();
}

#[test]
fn 多显示器切换会更换采集源并更新输入视口() {
    let backend = TestBackend::new(320, 240);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    // 初始视口为主显示器（0 号，320x240）
    assert!(wait_until(Duration::from_secs(3), || {
        backend.input().viewport() == Some((0, 0, 320, 240))
    }));

    session.send_display(1).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Display(_))
    });
    match ev {
        Some(ClientEvent::Display(info)) => {
            assert_eq!(info.index, 1);
            assert_eq!((info.width, info.height), (640, 480));
            assert_eq!((info.origin_x, info.origin_y), (320, 0));
        }
        other => panic!("应收到显示器切换事件: {other:?}"),
    }
    // 输入视口切换为第二显示器
    assert!(
        wait_until(Duration::from_secs(3), || {
            backend.input().viewport() == Some((320, 0, 640, 480))
        }),
        "输入视口应更新为第二显示器: {:?}",
        backend.input().viewport()
    );
    // 后续视频帧尺寸应变为 640x480
    let frame = wait_for(
        &session,
        Duration::from_secs(4),
        |e| matches!(e, ClientEvent::Frame(f) if f.width == 640 && f.height == 480),
    );
    assert!(frame.is_some(), "切换后应收到 640x480 的视频帧");

    // 请求不存在的显示器：回复当前显示器信息，不改变视口
    session.send_display(99).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Display(_))
    });
    assert!(matches!(ev, Some(ClientEvent::Display(ref d)) if d.index == 1));
    assert_eq!(backend.input().viewport(), Some((320, 0, 640, 480)));

    // 切回主显示器
    session.send_display(0).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Display(_))
    });
    assert!(matches!(ev, Some(ClientEvent::Display(ref d)) if d.index == 0 && d.width == 320));
    assert!(wait_until(Duration::from_secs(3), || {
        backend.input().viewport() == Some((0, 0, 320, 240))
    }));

    session.close();
    host.stop();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
}

#[test]
fn 画质缩放后视频帧尺寸按比例缩小() {
    let backend = TestBackend::new(320, 240);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    session.send_quality(15, 60, 50).unwrap();
    let frame = wait_for(
        &session,
        Duration::from_secs(4),
        |e| matches!(e, ClientEvent::Frame(f) if f.width == 160 && f.height == 120),
    );
    assert!(frame.is_some(), "50% 缩放后应收到 160x120 的帧");
    session.send_quality(15, 60, 100).unwrap();
    let frame = wait_for(
        &session,
        Duration::from_secs(4),
        |e| matches!(e, ClientEvent::Frame(f) if f.width == 320 && f.height == 240),
    );
    assert!(frame.is_some(), "恢复 100% 后应收到 320x240 的帧");
    session.close();
    host.stop();
}

/// 构造带合法 PNG 签名与 IHDR 宽高的测试图片数据。
fn sample_png(width: u32, height: u32, payload: &[u8]) -> Vec<u8> {
    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&width.to_be_bytes());
    png.extend_from_slice(&height.to_be_bytes());
    png.extend_from_slice(&[8, 2, 0, 0, 0]);
    png.extend_from_slice(payload);
    png
}

#[test]
fn 剪贴板图片支持双向同步() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    // 被控端 -> 主控端
    let host_png = sample_png(12, 8, b"host-image");
    backend.clipboard().lock().unwrap().set_image_png(&host_png);
    let ev = wait_for(
        &session,
        Duration::from_secs(4),
        |e| matches!(e, ClientEvent::Clipboards(c) if c.has_image()),
    );
    match ev {
        Some(ClientEvent::Clipboards(content)) => {
            assert_eq!((content.image_width, content.image_height), (12, 8));
            assert_eq!(content.image_png.as_deref(), Some(host_png.as_slice()));
        }
        other => panic!("应收到多格式剪贴板图片事件: {other:?}"),
    }

    // 主控端 -> 被控端
    let client_png = sample_png(3, 2, b"client-image");
    session.send_clipboard_image(3, 2, &client_png).unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || {
            backend
                .clipboard()
                .lock()
                .unwrap()
                .get_image_png()
                .as_deref()
                == Some(client_png.as_slice())
        }),
        "被控端剪贴板应写入主控端图片"
    );
    session.close();
    host.stop();
}

#[test]
fn 被控端剪贴板文件可拉取下载且支持按路径下载() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let src = TempDir::new("remote-src");
    let data: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
    let remote_file = src.path().join("远端文件.bin");
    std::fs::write(&remote_file, &data).unwrap();

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    // 模拟被控端本地复制文件到剪贴板
    backend
        .clipboard()
        .lock()
        .unwrap()
        .set_files(&[remote_file.clone()]);
    let ev = wait_for(&session, Duration::from_secs(4), |e| {
        matches!(e, ClientEvent::RemoteClipboardFiles { .. })
    });
    let (batch, files) = match ev {
        Some(ClientEvent::RemoteClipboardFiles { batch, files }) => (batch, files),
        other => panic!("应收到远端剪贴板文件列表: {other:?}"),
    };
    assert!(batch > 0);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "远端文件.bin");
    assert_eq!(files[0].size, data.len() as u64);
    assert!(!files[0].is_dir);

    // 按批次下载
    let save = TempDir::new("dl-batch");
    let id = session
        .pull_remote_file(batch, 0, None, save.path(), false)
        .unwrap();
    let finished = collect_finished_transfers(&session, 1, Duration::from_secs(10));
    let u = finished.get(&id).expect("应收到下载完成事件");
    assert!(u.finished && u.ok, "{u:?}");
    assert_eq!(u.direction, TransferDirection::Download);
    assert_eq!(u.error, None);
    let local = u.local_path.clone().expect("下载成功应带本地保存路径");
    assert_eq!(std::fs::read(&local).unwrap(), data);
    assert_eq!(local.parent(), Some(save.path()));

    // 按远端绝对路径下载到另一个目录
    let save2 = TempDir::new("dl-path");
    let id2 = session
        .pull_remote_file(
            0,
            0,
            Some(remote_file.to_string_lossy().to_string()),
            save2.path(),
            false,
        )
        .unwrap();
    let finished2 = collect_finished_transfers(&session, 1, Duration::from_secs(10));
    let u2 = finished2.get(&id2).expect("应收到按路径下载完成事件");
    assert!(u2.ok, "{u2:?}");
    let local2 = u2.local_path.clone().unwrap();
    assert_eq!(std::fs::read(&local2).unwrap(), data);
    assert_eq!(
        local2.file_name().unwrap().to_string_lossy(),
        "远端文件.bin"
    );

    // 下载不存在的路径：收到失败事件
    let save3 = TempDir::new("dl-missing");
    let id3 = session
        .pull_remote_file(
            0,
            0,
            Some(src.path().join("不存在.bin").to_string_lossy().to_string()),
            save3.path(),
            false,
        )
        .unwrap();
    let finished3 = collect_finished_transfers(&session, 1, Duration::from_secs(5));
    let u3 = finished3.get(&id3).expect("应收到下载失败事件");
    assert!(u3.finished && !u3.ok, "{u3:?}");
    assert_eq!(u3.direction, TransferDirection::Download);

    session.close();
    host.stop();
}

#[test]
fn 递归发送目录保留目录结构与空目录() {
    let recv = TempDir::new("recv-dir");
    let src = TempDir::new("src-dir");
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) =
        start_test_host_with_dir(&backend, "880012", recv.path().to_path_buf());

    let bundle = src.path().join("资料夹");
    std::fs::create_dir_all(bundle.join("sub")).unwrap();
    std::fs::create_dir_all(bundle.join("empty")).unwrap();
    std::fs::write(bundle.join("a.txt"), b"AAA").unwrap();
    std::fs::write(bundle.join("sub").join("b.txt"), b"BBBB").unwrap();

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    let ids = session.send_files(&[bundle.clone()], false).unwrap();
    // 目录 + a.txt + empty + sub + sub/b.txt
    assert_eq!(ids.len(), 5, "ids={ids:?}");
    let finished = collect_finished_transfers(&session, ids.len(), Duration::from_secs(10));
    assert_eq!(
        finished.len(),
        ids.len(),
        "所有目录/文件条目都应完成: {finished:?}"
    );
    for (id, u) in &finished {
        assert!(u.ok, "条目 {id} 应成功: {u:?}");
        assert_eq!(u.direction, TransferDirection::Upload);
    }
    assert_eq!(
        std::fs::read(recv.path().join("资料夹").join("a.txt")).unwrap(),
        b"AAA"
    );
    assert_eq!(
        std::fs::read(recv.path().join("资料夹").join("sub").join("b.txt")).unwrap(),
        b"BBBB"
    );
    assert!(
        recv.path().join("资料夹").join("empty").is_dir(),
        "空目录应被创建"
    );
    session.close();
    host.stop();
}

#[test]
fn 发送目录到被控端剪贴板仅包含顶层目录条目() {
    let recv = TempDir::new("recv-dir-clip");
    let src = TempDir::new("src-dir-clip");
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) =
        start_test_host_with_dir(&backend, "880012", recv.path().to_path_buf());

    let bundle = src.path().join("资料夹");
    std::fs::create_dir_all(bundle.join("sub")).unwrap();
    std::fs::create_dir_all(bundle.join("empty")).unwrap();
    std::fs::write(bundle.join("a.txt"), b"AAA").unwrap();
    std::fs::write(bundle.join("sub").join("b.txt"), b"BBBB").unwrap();

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    let ids = session.send_files(&[bundle.clone()], true).unwrap();
    assert_eq!(ids.len(), 5, "ids={ids:?}");
    let finished = collect_finished_transfers(&session, ids.len(), Duration::from_secs(10));
    assert_eq!(finished.len(), ids.len());
    assert!(finished.values().all(|u| u.ok), "{finished:?}");

    // 被控端剪贴板只应包含顶层目录本身，不应混入嵌套文件或子目录
    assert!(
        wait_until(Duration::from_secs(3), || backend
            .clipboard()
            .lock()
            .unwrap()
            .get_files()
            .len()
            == 1),
        "被控端剪贴板应包含 1 个顶层目录"
    );
    let files = backend.clipboard().lock().unwrap().get_files();
    assert_eq!(files, vec![recv.path().join("资料夹")]);
    assert!(files[0].is_dir());
    assert_eq!(
        std::fs::read(recv.path().join("资料夹").join("sub").join("b.txt")).unwrap(),
        b"BBBB"
    );

    session.close();
    host.stop();
}

#[test]
fn 被控端剪贴板目录可递归拉取并保留目录结构() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let src = TempDir::new("remote-dir-clip");
    let bundle = src.path().join("资料夹");
    std::fs::create_dir_all(bundle.join("sub")).unwrap();
    std::fs::create_dir_all(bundle.join("empty")).unwrap();
    std::fs::write(bundle.join("a.txt"), b"AAA").unwrap();
    std::fs::write(bundle.join("sub").join("b.txt"), b"BBBB").unwrap();

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    backend
        .clipboard()
        .lock()
        .unwrap()
        .set_files(&[bundle.clone()]);
    let ev = wait_for(&session, Duration::from_secs(4), |e| {
        matches!(e, ClientEvent::RemoteClipboardFiles { .. })
    });
    let (batch, files) = match ev {
        Some(ClientEvent::RemoteClipboardFiles { batch, files }) => (batch, files),
        other => panic!("应收到远端剪贴板目录列表: {other:?}"),
    };
    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "资料夹",
            "资料夹/a.txt",
            "资料夹/empty",
            "资料夹/sub",
            "资料夹/sub/b.txt"
        ]
    );
    let flags: Vec<bool> = files.iter().map(|f| f.is_dir).collect();
    assert_eq!(flags, vec![true, false, true, true, false]);
    let sizes: Vec<u64> = files.iter().map(|f| f.size).collect();
    assert_eq!(sizes, vec![0, 3, 0, 0, 4]);

    // 模拟桌面端的顶层冲突映射：本机存在同名目录时整批映射到 "资料夹 (1)"
    let save = TempDir::new("dl-dir-clip");
    std::fs::create_dir_all(save.path().join("资料夹")).unwrap();
    let mut ids = Vec::new();
    for (idx, entry) in files.iter().enumerate() {
        let mapped = entry.name.replacen("资料夹", "资料夹 (1)", 1);
        let id = session
            .pull_remote_file_with_local_path(
                batch,
                idx as u32,
                None,
                save.path(),
                true,
                Some(Path::new(&mapped)),
            )
            .unwrap();
        ids.push((id, mapped));
    }
    let all = collect_finished_transfers(&session, ids.len(), Duration::from_secs(15));
    assert_eq!(all.len(), ids.len(), "所有目录/文件条目都应完成: {all:?}");
    let mut mapped_roots = Vec::new();
    for (id, mapped) in &ids {
        let u = all.get(id).expect("应收到条目完成事件");
        assert!(u.finished && u.ok, "条目 {mapped} 失败: {u:?}");
        assert_eq!(u.direction, TransferDirection::Download);
        if mapped == "资料夹 (1)" {
            mapped_roots.push(u.local_path.clone().expect("目录条目应带本地路径"));
        }
    }
    assert_eq!(mapped_roots, vec![save.path().join("资料夹 (1)")]);
    assert!(save.path().join("资料夹 (1)").join("empty").is_dir());
    assert_eq!(
        std::fs::read(save.path().join("资料夹 (1)").join("a.txt")).unwrap(),
        b"AAA"
    );
    assert_eq!(
        std::fs::read(save.path().join("资料夹 (1)").join("sub").join("b.txt")).unwrap(),
        b"BBBB"
    );
    assert!(
        !save.path().join("资料夹 (1)").join("a.txt").is_dir(),
        "嵌套文件应按目录结构落盘"
    );

    // 按路径直接下载目录仍应拒绝（仅剪贴板批次允许目录条目）
    let id = session
        .pull_remote_file(
            0,
            0,
            Some(bundle.to_string_lossy().to_string()),
            save.path(),
            false,
        )
        .unwrap();
    let got = collect_finished_transfers(&session, 1, Duration::from_secs(10));
    let u = got.get(&id).expect("应收到按路径下载失败事件");
    assert!(u.finished && !u.ok, "{u:?}");
    assert!(
        u.error
            .as_deref()
            .unwrap_or("")
            .contains("目标不是普通文件")
    );

    session.close();
    host.stop();
}

#[test]
fn 大文本剪贴板分块双向同步() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    // 超过单帧阈值的纯文本：主控端 -> 被控端应拆分为多块并在被控端完整重组
    let big_text = "大文本剪贴板测试-".repeat(900_000);
    assert!(big_text.len() > restdesk_protocol::MAX_FRAME_LEN);
    session.send_clipboard(&big_text).unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || backend
            .clipboard()
            .lock()
            .unwrap()
            .get_text()
            .as_deref()
            == Some(big_text.as_str())),
        "被控端应收到完整的大文本剪贴板"
    );

    // 被控端 -> 主控端：被控端复制大文本后应推送分块并经主控端重组为 Clipboard 事件
    let host_text = "被控端大文本-".repeat(1_000_000);
    assert!(host_text.len() > restdesk_protocol::MAX_FRAME_LEN);
    assert!(backend.clipboard().lock().unwrap().set_text(&host_text));
    let got = wait_for(&session, Duration::from_secs(15), |e| match e {
        ClientEvent::Clipboards(c) => c.text.as_deref() == Some(host_text.as_str()),
        _ => false,
    });
    assert!(got.is_some(), "主控端应收到完整的大文本剪贴板事件");

    session.close();
    host.stop();
}

#[test]
fn 大富文本剪贴板分块同步() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    let big_html = format!("<p>{}</p>", "富文本分块-".repeat(1_200_000));
    assert!(big_html.len() > restdesk_protocol::MAX_FRAME_LEN);
    session
        .send_clipboard_rich(Some(&big_html), None, Some("回退文本"), None, None)
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || {
            let cb = backend.clipboard();
            let mut cb = cb.lock().unwrap();
            cb.get_html().as_deref() == Some(big_html.as_str())
                && cb.get_text().as_deref() == Some("回退文本")
        }),
        "被控端应收到完整的大富文本剪贴板"
    );
    session.close();
    host.stop();
}

#[test]
fn unicode文本与修饰键事件原样送达被控端() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    session
        .send_input(&InputEvent::Text {
            text: "中文输入😀".into(),
        })
        .unwrap();
    session
        .send_input(&InputEvent::Modifiers {
            ctrl: true,
            shift: false,
            alt: false,
            meta: true,
            alt_right: false,
        })
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || backend
        .input_events()
        .len()
        >= 2));
    let events = backend.input_events();
    assert_eq!(
        events[0],
        InputEvent::Text {
            text: "中文输入😀".into()
        }
    );
    assert_eq!(
        events[1],
        InputEvent::Modifiers {
            ctrl: true,
            shift: false,
            alt: false,
            meta: true,
            alt_right: false,
        }
    );
    session.close();
    host.stop();
}

/// 在后台线程发起连接，便于主线程在被控端上处理点击审批。
fn connect_in_background(
    addr: std::net::SocketAddr,
    password: &str,
) -> mpsc::Receiver<Result<ClientSession, ConnectError>> {
    let (tx, rx) = mpsc::channel();
    let pwd = password.to_string();
    std::thread::spawn(move || {
        let result = ClientSession::connect(ConnectOptions::new(addr, pwd, "测试主控端"));
        let _ = tx.send(result);
    });
    rx
}

#[test]
fn 点击同意模式需本机接受且支持加密会话() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    state.set_approval_mode(ApprovalMode::Click);
    // 点击同意模式无需密码，客户端留空
    let rx = connect_in_background(addr, "");
    assert!(
        wait_until(Duration::from_secs(3), || state
            .pending_approval()
            .is_some()),
        "被控端应出现待审批请求"
    );
    let req = state.pending_approval().unwrap();
    assert_eq!(req.addr.ip().to_string(), "127.0.0.1");
    assert!(req.client_name.contains("测试主控端"));
    // 被控端操作者接受
    assert!(state.respond_approval(req.token, true));
    let mut session = rx
        .recv_timeout(Duration::from_secs(4))
        .expect("应收到连接结果")
        .expect("接受后应连接成功");
    assert!(session.is_encrypted(), "双方默认优先加密应协商启用");
    assert_eq!(session.permissions(), Permissions::all());
    // 等待审批占位已清理，且加密会话心跳正常
    assert!(state.pending_approval().is_none());
    let got = wait_for(&session, Duration::from_secs(6), |e| {
        matches!(e, ClientEvent::Latency(_))
    });
    assert!(got.is_some(), "审批通过后的加密会话应正常收发");
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 点击同意模式被拒绝返回明确原因() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    state.set_approval_mode(ApprovalMode::Click);
    let rx = connect_in_background(addr, "");
    assert!(wait_until(Duration::from_secs(3), || state
        .pending_approval()
        .is_some()));
    let token = state.pending_approval().unwrap().token;
    assert!(state.respond_approval(token, false));
    let err = match rx
        .recv_timeout(Duration::from_secs(4))
        .expect("应收到连接结果")
    {
        Ok(_) => panic!("拒绝后不应连接成功"),
        Err(e) => e,
    };
    assert_eq!(err, ConnectError::Auth(AuthFail::ApprovalDenied));
    assert!(err.zh_message().contains("拒绝"));
    assert!(!state.is_busy());
    host.stop();
}

#[test]
fn 密码加点击同意模式先验密码再等待审批() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    state.set_approval_mode(ApprovalMode::Both);
    // 密码错误时不弹出审批请求，直接拒绝
    let err = expect_connect_error(addr, "111111");
    assert_eq!(err, ConnectError::Auth(AuthFail::BadPassword));
    assert!(state.pending_approval().is_none());
    // 密码正确后进入待审批，接受后连接成功
    let rx = connect_in_background(addr, "880012");
    assert!(wait_until(Duration::from_secs(3), || state
        .pending_approval()
        .is_some()));
    let token = state.pending_approval().unwrap().token;
    assert!(state.respond_approval(token, true));
    let mut session = rx
        .recv_timeout(Duration::from_secs(4))
        .expect("应收到连接结果")
        .expect("密码与审批都通过后应连接成功");
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 临时密码在手动刷新前可复用并在刷新后失效() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    // 仅允许一次性密码，避免永久密码干扰
    state.set_verification(VerificationMethod::OneTime);
    let first = state.one_time_password();
    let mut session = ClientSession::connect(ConnectOptions::new(addr, first.clone(), "主控端"))
        .expect("使用一次性密码应连接成功");
    // 参照 RustDesk：成功登录不轮换临时密码，可继续用于同一主控端建立的独立登录会话
    assert_eq!(
        state.one_time_password(),
        first,
        "成功登录后临时密码不应自动轮换"
    );
    let got = wait_for(&session, Duration::from_secs(6), |e| {
        matches!(e, ClientEvent::Latency(_))
    });
    assert!(got.is_some());
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    // 成功登录不轮换，同一临时密码在手动刷新前可继续建立后续会话
    let mut second = ClientSession::connect(ConnectOptions::new(addr, first.clone(), "第二主控端"))
        .expect("成功登录后同一临时密码应可再次连接");
    second.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    // 手动刷新后旧密码失效，新密码可连接
    let rotated = state.refresh_password();
    assert_ne!(rotated, first);
    assert_eq!(
        expect_connect_error(addr, &first),
        ConnectError::Auth(AuthFail::BadPassword)
    );
    let mut third = ClientSession::connect(ConnectOptions::new(addr, rotated, "主控端"))
        .expect("手动刷新后的新临时密码应可连接");
    third.close();
    host.stop();
}

#[test]
fn 只读会话仍可显示我的光标白板且不注入输入() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut perms = Permissions::all();
    perms.set(PermissionKind::KeyboardMouse, false);
    state.set_default_permissions(perms);
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "只读主控端")).unwrap();
    session.send_show_my_cursor(true).unwrap();
    for x in 10..=13 {
        session
            .send_input(&InputEvent::MouseMove { x, y: 10 })
            .unwrap();
    }
    let got = wait_until(Duration::from_secs(4), || {
        backend
            .whiteboard_events()
            .iter()
            .any(|ev| matches!(ev, restdesk_platform::WhiteboardEvent::Cursor(c) if c.btns == 0))
    });
    assert!(got, "白板覆盖层应收到主控端光标移动事件");
    let events = backend.whiteboard_events();
    let Some(restdesk_platform::WhiteboardEvent::Cursor(cursor)) = events
        .iter()
        .find(|ev| matches!(ev, restdesk_platform::WhiteboardEvent::Cursor(_)))
    else {
        panic!("应记录光标事件");
    };
    assert_eq!((cursor.x, cursor.y), (13.0, 10.0));
    assert_eq!(cursor.text, "只读主控端");
    // 左键点击触发涟漪（btns=1），位置沿用最后一次光标位置
    session
        .send_input(&InputEvent::MouseButton {
            button: restdesk_protocol::MouseButton::Left,
            pressed: false,
            x: 13,
            y: 10,
        })
        .unwrap();
    let clicked = wait_until(Duration::from_secs(4), || {
        backend.whiteboard_events().iter().any(|ev| {
            matches!(
                ev,
                restdesk_platform::WhiteboardEvent::Cursor(c) if c.btns == 1
            )
        })
    });
    assert!(clicked, "左键点击应触发白板涟漪事件");
    // 关闭“显示我的光标”后覆盖层被清空
    session.send_show_my_cursor(false).unwrap();
    let cleared = wait_until(Duration::from_secs(4), || {
        backend
            .whiteboard_events()
            .iter()
            .any(|ev| matches!(ev, restdesk_platform::WhiteboardEvent::Clear))
    });
    assert!(cleared, "关闭显示我的光标应清空白板覆盖层");
    assert!(
        backend.input_events().is_empty(),
        "只读会话不应注入被控端输入"
    );
    session.close();
    host.stop();
}

#[test]
fn 会话权限限制键鼠与剪贴板并可实时恢复() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut perms = Permissions::all();
    perms.set(PermissionKind::KeyboardMouse, false);
    perms.set(PermissionKind::Clipboard, false);
    state.set_default_permissions(perms);
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    assert!(!session.permissions().keyboard_mouse);
    assert!(!session.permissions().clipboard);

    // 禁用键鼠：输入事件被被控端丢弃
    session
        .send_input(&InputEvent::MouseMove { x: 9, y: 9 })
        .unwrap();
    sleep(Duration::from_millis(250));
    assert!(backend.input_events().is_empty(), "未授权时不应注入输入");

    // 禁用剪贴板：主控端写入被忽略
    session.send_clipboard("blocked").unwrap();
    session
        .send_clipboard_rich(Some("<b>blocked</b>"), None, Some("blocked"), None, None)
        .unwrap();
    sleep(Duration::from_millis(250));
    assert_eq!(
        backend.clipboard().lock().unwrap().get_text().as_deref(),
        None,
        "未授权时不应写入剪贴板"
    );
    assert!(
        backend.clipboard().lock().unwrap().get_html().is_none(),
        "未授权时不应写入富文本剪贴板"
    );

    // 被控端实时开启权限后立即生效
    assert!(state.set_active_permission(PermissionKind::KeyboardMouse, true));
    assert!(state.set_active_permission(PermissionKind::Clipboard, true));
    session
        .send_input(&InputEvent::MouseMove { x: 7, y: 8 })
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        backend
            .input_events()
            .contains(&InputEvent::MouseMove { x: 7, y: 8 })
    }));
    session.send_clipboard("allowed").unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        backend.clipboard().lock().unwrap().get_text().as_deref() == Some("allowed")
    }));

    // 参照 RustDesk：按下按键/鼠标键期间被控端收回键鼠权限，必须立即补发释放（避免远端卡键）
    let key_down = InputEvent::Key {
        code: KeyCode::A,
        pressed: true,
        mode: restdesk_protocol::KeyboardMode::Translate,
    };
    let button_down = InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
        x: 11,
        y: 12,
    };
    session.send_input(&key_down).unwrap();
    session.send_input(&button_down).unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        backend.input_events().contains(&key_down) && backend.input_events().contains(&button_down)
    }));
    let before_revoke = backend.input_events().len();
    assert!(state.set_active_permission(PermissionKind::KeyboardMouse, false));
    assert!(
        wait_until(Duration::from_secs(3), || backend.input().release_count()
            >= 1),
        "收回键鼠权限应立即释放仍按下的按键与鼠标按键"
    );
    session
        .send_input(&InputEvent::MouseMove { x: 21, y: 22 })
        .unwrap();
    sleep(Duration::from_millis(250));
    assert_eq!(
        backend.input_events().len(),
        before_revoke,
        "收回键鼠权限后不应继续注入新的输入事件"
    );
    session.close();
    host.stop();
}

#[test]
fn 阻止用户输入可开关且权限收回与会话结束时恢复() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880024");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880024", "主控端")).unwrap();
    assert!(session.permissions().block_input);

    // 开启阻止用户输入：被控端执行并回执 BlkOnSucceeded
    session.send_block_input(true).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::BlockInputState {
                state: BlockInputState::OnSucceeded,
                ..
            }
        )
    });
    assert!(ev.is_some(), "应收到阻止用户输入成功回执");
    assert!(backend.block_input_active());
    assert_eq!(backend.block_input_calls(), vec![true]);

    // 关闭阻止：回执 BlkOffSucceeded
    session.send_block_input(false).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::BlockInputState {
                state: BlockInputState::OffSucceeded,
                ..
            }
        )
    });
    assert!(ev.is_some(), "应收到恢复用户输入成功回执");
    assert!(!backend.block_input_active());
    assert_eq!(backend.block_input_calls(), vec![true, false]);

    // 再次开启后被控端收回阻止输入权限：应立即恢复本机输入并回执
    session.send_block_input(true).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                ClientEvent::BlockInputState {
                    state: BlockInputState::OnSucceeded,
                    ..
                }
            )
        })
        .is_some()
    );
    assert!(state.set_active_permission(PermissionKind::BlockInput, false));
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::BlockInputState {
                state: BlockInputState::OffSucceeded,
                ..
            }
        )
    });
    assert!(ev.is_some(), "权限收回应触发恢复输入回执");
    assert!(
        wait_until(Duration::from_secs(3), || !backend.block_input_active()),
        "权限收回后必须恢复被控端本机输入"
    );
    assert_eq!(backend.block_input_calls(), vec![true, false, true, false]);

    // 恢复权限后再次开启，断开连接时被控端收尾必须兜底恢复输入
    assert!(state.set_active_permission(PermissionKind::BlockInput, true));
    session.send_block_input(true).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                ClientEvent::BlockInputState {
                    state: BlockInputState::OnSucceeded,
                    ..
                }
            )
        })
        .is_some()
    );
    assert!(backend.block_input_active());
    session.close();
    assert!(
        wait_until(Duration::from_secs(4), || {
            !state.is_busy() && !backend.block_input_active()
        }),
        "会话结束时必须恢复被控端本机输入并释放会话占位"
    );
    assert_eq!(
        backend.block_input_calls(),
        vec![true, false, true, false, true, false]
    );
    host.stop();
}

#[test]
fn 阻止用户输入失败与缺少权限时回执失败状态() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880025");
    backend.set_block_input_error(Some("拒绝访问 (os error 5)"));
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880025", "主控端")).unwrap();

    // 平台调用失败：回执 BlkOnFailed 并携带系统错误
    session.send_block_input(true).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::BlockInputState {
                state: BlockInputState::OnFailed,
                ..
            }
        )
    });
    match ev {
        Some(ClientEvent::BlockInputState { details, .. }) => {
            assert!(
                details.contains("拒绝访问"),
                "失败说明应包含系统错误: {details}"
            );
        }
        other => panic!("应收到阻止失败回执，实际 {other:?}"),
    }
    assert!(!backend.block_input_active());
    assert_eq!(backend.block_input_calls(), vec![true]);

    // 权限不足时不应调用平台，直接回执失败
    backend.set_block_input_error(None);
    assert!(state.set_active_permission(PermissionKind::KeyboardMouse, false));
    session.send_block_input(true).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::BlockInputState {
                state: BlockInputState::OnFailed,
                ..
            }
        )
    });
    match ev {
        Some(ClientEvent::BlockInputState { details, .. }) => {
            assert!(details.contains("无权限"), "应提示缺少权限: {details}");
        }
        other => panic!("应收到缺少权限回执，实际 {other:?}"),
    }
    assert_eq!(backend.block_input_calls(), vec![true]);
    session.close();
    host.stop();
}

#[test]
fn 虚拟显示器可增减全部拔出且会话结束后复位() {
    let backend = TestBackend::new(64, 48).with_virtual_display(1);
    let (mut host, state, addr) = start_test_host(&backend, "880091");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880091", "主控端")).unwrap();
    // 参照 RustDesk platform_additions：登录时上报支持与当前活动数量
    assert!(session.virtual_display_supported());
    assert_eq!(session.virtual_display_initial_count(), 1);

    // 增加一块：Amyuni 计数式，display 传 0 也按新增处理
    session.send_virtual_display(0, true).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::VirtualDisplay {
                on: true,
                ok: true,
                count: 2,
                ..
            }
        )
    });
    assert!(ev.is_some(), "应收到添加虚拟显示器成功回执");
    assert_eq!(backend.virtual_display_calls(), vec![(0, true)]);
    assert_eq!(backend.virtual_display_count_value(), 2);

    // 可连续增加到上限 4 块，第 5 次被拒绝且数量保持不变
    session.send_virtual_display(0, true).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                ClientEvent::VirtualDisplay {
                    on: true,
                    ok: true,
                    count: 3,
                    ..
                }
            )
        })
        .is_some()
    );
    session.send_virtual_display(0, true).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                ClientEvent::VirtualDisplay {
                    on: true,
                    ok: true,
                    count: 4,
                    ..
                }
            )
        })
        .is_some()
    );
    session.send_virtual_display(0, true).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::VirtualDisplay {
                on: true,
                ok: false,
                count: 4,
                ..
            }
        )
    });
    match ev {
        Some(ClientEvent::VirtualDisplay { error, .. }) => {
            assert!(error.contains("4"), "超过上限应返回明确错误: {error}");
        }
        other => panic!("应收到超过上限失败回执，实际 {other:?}"),
    }
    assert_eq!(backend.virtual_display_count_value(), 4);

    // 移除一块
    session.send_virtual_display(0, false).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                ClientEvent::VirtualDisplay {
                    on: false,
                    ok: true,
                    count: 3,
                    ..
                }
            )
        })
        .is_some(),
        "应收到移除虚拟显示器成功回执"
    );
    assert_eq!(backend.virtual_display_count_value(), 3);

    // 拔出全部（display=-1，对齐 RustDesk kAllVirtualDisplay）
    session.send_virtual_display(-1, false).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                ClientEvent::VirtualDisplay {
                    on: false,
                    ok: true,
                    count: 0,
                    ..
                }
            )
        })
        .is_some(),
        "应收到拔出全部虚拟显示器成功回执"
    );
    assert_eq!(backend.virtual_display_count_value(), 0);

    // 再次添加后断开会话：收尾必须复位全部虚拟显示器
    session.send_virtual_display(0, true).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                ClientEvent::VirtualDisplay {
                    on: true,
                    ok: true,
                    count: 1,
                    ..
                }
            )
        })
        .is_some()
    );
    session.close();
    assert!(
        wait_until(Duration::from_secs(4), || {
            !state.is_busy()
                && backend.virtual_display_count_value() == 0
                && backend.virtual_display_reset_calls() >= 1
        }),
        "会话结束时必须复位虚拟显示器并释放会话占位"
    );
    host.stop();
}

#[test]
fn 虚拟显示器失败与缺少权限时回执失败且不支持平台直接拒绝() {
    // 被控端不支持虚拟显示器（本地直连模式）：登录上报 false，操作直接返回错误
    let plain = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&plain, "880092");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880092", "主控端")).unwrap();
    assert!(!session.virtual_display_supported());
    assert_eq!(session.virtual_display_initial_count(), 0);
    session.send_virtual_display(0, true).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(ev, ClientEvent::VirtualDisplay { ok: false, .. })
    });
    match ev {
        Some(ClientEvent::VirtualDisplay { error, count, .. }) => {
            assert!(error.contains("不支持"), "应说明不支持原因: {error}");
            assert_eq!(count, 0);
        }
        other => panic!("应收到不支持回执，实际 {other:?}"),
    }
    assert!(plain.virtual_display_calls().is_empty());
    session.close();
    host.stop();

    // 被控端支持但平台调用失败、以及键鼠权限被收回时均回执失败且不执行操作
    let backend = TestBackend::new(64, 48).with_virtual_display(0);
    let (mut host, state, addr) = start_test_host(&backend, "880093");
    backend.set_virtual_display_error(Some("模拟驱动失败"));
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880093", "主控端")).unwrap();
    assert!(session.virtual_display_supported());

    session.send_virtual_display(0, true).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(ev, ClientEvent::VirtualDisplay { ok: false, .. })
    });
    match ev {
        Some(ClientEvent::VirtualDisplay { error, .. }) => {
            assert!(error.contains("模拟驱动失败"), "应回传平台错误: {error}");
        }
        other => panic!("应收到平台失败回执，实际 {other:?}"),
    }
    assert_eq!(backend.virtual_display_calls(), vec![(0, true)]);

    // 键鼠权限被收回后拒绝请求，不再调用平台
    backend.set_virtual_display_error(None);
    assert!(state.set_active_permission(PermissionKind::KeyboardMouse, false));
    session.send_virtual_display(0, true).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(ev, ClientEvent::VirtualDisplay { ok: false, .. })
    });
    match ev {
        Some(ClientEvent::VirtualDisplay { error, .. }) => {
            assert!(error.contains("键鼠"), "应说明缺少键鼠权限: {error}");
        }
        other => panic!("应收到权限拒绝回执，实际 {other:?}"),
    }
    assert_eq!(backend.virtual_display_calls(), vec![(0, true)]);
    session.close();
    host.stop();
}

#[test]
fn 文件传输会话中收回文件权限立即断开连接() {
    let backend = TestBackend::new(64, 48);
    let recv = TempDir::new("ft-revoke");
    let (mut host, state, addr) = start_test_host_with_options(
        &backend,
        "880023",
        "880023",
        "文件权限收回被控端",
        recv.path().to_path_buf(),
    );
    let session = ClientSession::connect(file_transfer_options(addr, "880023", "文件传输主控端"))
        .expect("文件传输连接应成功");
    assert!(session.is_file_transfer());
    assert!(session.permissions().file_transfer);
    // 参照 RustDesk：文件传输会话中关闭文件权限，主控端收到权限变化后立即结束会话
    assert!(state.set_active_permission(PermissionKind::FileTransfer, false));
    let disconnected = wait_for(
        &session,
        Duration::from_secs(3),
        |ev| matches!(ev, ClientEvent::Disconnected(reason) if reason.contains("文件传输权限")),
    );
    assert!(disconnected.is_some(), "收回文件传输权限应触发断开事件");
    assert!(
        wait_until(Duration::from_secs(4), || !state.is_busy()),
        "被控端应释放文件传输会话占位"
    );
    host.stop();
}

#[test]
fn ip黑名单拒绝连接且不进入密码校验() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    state.set_ip_rules(Vec::new(), vec!["127.0.0.0/8".to_string()]);
    let err = expect_connect_error(addr, "880012");
    assert_eq!(err, ConnectError::Auth(AuthFail::NotAllowed));
    assert!(err.zh_message().contains("IP"));
    host.stop();
}

#[test]
fn id白名单拒绝未授权设备码并支持通配符() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880013");
    // 空名单：默认不携带设备码的客户端仍可连接
    let mut anonymous = ClientSession::connect(ConnectOptions::new(addr, "880013", "匿名主控端"))
        .expect("空 ID 白名单应放行");
    anonymous.close();
    assert!(
        wait_until(Duration::from_secs(4), || !state.is_busy()),
        "匿名会话关闭后应释放占位"
    );

    state.set_id_whitelist(vec!["123456789".to_string()]);
    let mut blocked = ConnectOptions::new(addr, "880013", "被拒主控端");
    blocked.client_device_id = "987654321".to_string();
    let err = match ClientSession::connect(blocked) {
        Ok(_) => panic!("未在白名单内的设备码应被拒绝"),
        Err(e) => e,
    };
    assert_eq!(err, ConnectError::Auth(AuthFail::IdNotAllowed));
    assert!(err.zh_message().contains("ID 白名单"));

    // 支持 `*` / `?` 通配符与 `@服务器` 场景下的裸设备码匹配
    state.set_id_whitelist(vec!["987654*".to_string()]);
    let mut allowed = ConnectOptions::new(addr, "880013", "白名单主控端");
    allowed.client_device_id = "987654321".to_string();
    let mut session = ClientSession::connect(allowed).expect("通配符匹配的设备码应放行");
    assert!(wait_until(Duration::from_secs(3), || state.is_busy()));
    session.close();
    host.stop();
}

#[test]
fn id白名单对切换控制端免密回连同样生效() {
    use restdesk_protocol::generate_switch_uuid;

    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880014");
    let uuid = generate_switch_uuid();
    state
        .register_switch_expect("222222222", &uuid)
        .expect("登记切换期待应成功");
    state.set_id_whitelist(vec!["999999999".to_string()]);
    let mut options = ConnectOptions::new(addr, "", "切换回连主控端");
    options.client_device_id = "222222222".to_string();
    options.switch_uuid = uuid;
    let err = match ClientSession::connect(options) {
        Ok(_) => panic!("免密切换回连不能绕过 ID 白名单"),
        Err(e) => e,
    };
    assert_eq!(err, ConnectError::Auth(AuthFail::IdNotAllowed));
    host.stop();
}

#[test]
fn 永久密码模式仅接受永久密码() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    state.set_verification(VerificationMethod::Permanent);
    let one = state.one_time_password();
    let err = expect_connect_error(addr, &one);
    assert_eq!(err, ConnectError::Auth(AuthFail::BadPassword));
    let mut session = ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端"))
        .expect("永久密码应可连接");
    session.close();
    host.stop();
}

#[test]
fn 可切换到全部显示器合并视图并更新输入视口() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    let info = session.info();
    assert_eq!(info.displays.len(), 2);
    session.send_display(ALL_DISPLAYS_INDEX).unwrap();
    let merged = wait_for(
        &session,
        Duration::from_secs(3),
        |e| matches!(e, ClientEvent::Display(d) if d.index == ALL_DISPLAYS_INDEX),
    );
    let Some(ClientEvent::Display(d)) = merged else {
        panic!("应收到全部显示器合并视图信息");
    };
    // 主屏 64x48 位于 (0,0)，副屏 128x96 位于 (64,0)，合并后为 192x96
    assert_eq!((d.width, d.height), (192, 96));
    assert_eq!((d.origin_x, d.origin_y), (0, 0));
    assert_eq!(d.name, "全部显示器");
    assert_eq!(backend.input().viewport(), Some((0, 0, 192, 96)));

    // 切回单显示器后输入视口应恢复
    session.send_display(0).unwrap();
    let back = wait_for(
        &session,
        Duration::from_secs(3),
        |e| matches!(e, ClientEvent::Display(d) if d.index == 0),
    );
    assert!(back.is_some(), "应能切回主显示器");
    assert_eq!(backend.input().viewport(), Some((0, 0, 64, 48)));
    session.close();
    host.stop();
}

#[test]
fn 显示器热插拔推送列表并在当前显示器移除后自动回退主显示器() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    // 模拟热插入第三块显示器，被控端应在下次轮询时推送新的显示器列表
    {
        let handle = backend.displays_handle();
        let mut list = handle.lock().unwrap();
        list.push(restdesk_protocol::DisplayInfo {
            index: 2,
            name: "热插拔显示器".into(),
            width: 96,
            height: 72,
            origin_x: 192,
            origin_y: 0,
            primary: false,
        });
    }
    let list_event = wait_for(
        &session,
        Duration::from_secs(4),
        |e| matches!(e, ClientEvent::DisplayList(list) if list.iter().any(|d| d.index == 2)),
    );
    let Some(ClientEvent::DisplayList(list)) = list_event else {
        panic!("应收到热插拔后的显示器列表");
    };
    assert_eq!(list.len(), 3, "列表应包含原有两块与新增显示器");

    // 模拟拔掉当前正在观看的主显示器（0 号），副显示器成为主显示器
    {
        let handle = backend.displays_handle();
        let mut list = handle.lock().unwrap();
        list.retain(|d| d.index != 0);
        for d in list.iter_mut() {
            if d.index == 1 {
                d.primary = true;
            }
        }
    }
    let list_event = wait_for(
        &session,
        Duration::from_secs(4),
        |e| matches!(e, ClientEvent::DisplayList(list) if !list.iter().any(|d| d.index == 0)),
    );
    assert!(list_event.is_some(), "应收到移除主显示器后的列表");
    // 主控端自动请求回退显示器，被控端重建采集源并返回新显示器信息
    let switched = wait_for(
        &session,
        Duration::from_secs(4),
        |e| matches!(e, ClientEvent::Display(d) if d.index == 1),
    );
    let Some(ClientEvent::Display(info)) = switched else {
        panic!("当前显示器被移除后应自动切换到新的主显示器");
    };
    assert_eq!((info.width, info.height), (128, 96));
    assert!(wait_until(Duration::from_secs(2), || {
        backend.input().viewport() == Some((64, 0, 128, 96))
    }));
    session.close();
    host.stop();
}

#[test]
fn 富文本剪贴板可双向同步html与rtf() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    // 主控端 -> 被控端：HTML + RTF + 纯文本 + SVG + Excel XML 一次性写入
    let svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="4" height="4"/></svg>"#;
    let excel = r#"<?xml version="1.0"?><Workbook><Worksheet><Row><Cell><Data>1</Data></Cell></Row></Worksheet></Workbook>"#;
    session
        .send_clipboard_rich(
            Some("<p><b>主控端</b></p>"),
            Some(r"{\rtf1\b 主控端}"),
            Some("主控端"),
            Some(svg),
            Some(excel),
        )
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        let cb = backend.clipboard();
        let mut cb = cb.lock().unwrap();
        cb.get_html().as_deref() == Some("<p><b>主控端</b></p>")
            && cb.get_rtf().as_deref() == Some(r"{\rtf1\b 主控端}")
            && cb.get_text().as_deref() == Some("主控端")
            && cb.get_svg().as_deref() == Some(svg)
            && cb.get_excel_xml().as_deref() == Some(excel)
    }));

    // 被控端 -> 主控端：被控端复制富文本（含 SVG/Excel）后应推送 MultiClipboards 事件
    {
        let cb = backend.clipboard();
        let mut cb = cb.lock().unwrap();
        assert!(cb.set_rich_ext(
            Some("<i>被控端</i>"),
            Some(r"{\rtf1\i 被控端}"),
            Some("被控端"),
            Some("<svg><circle r=\"2\"/></svg>"),
            Some("<Workbook><Worksheet/></Workbook>")
        ));
    }
    let got = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(
            e,
            ClientEvent::Clipboards(c)
                if c.html.as_deref() == Some("<i>被控端</i>")
                    && c.rtf.as_deref() == Some(r"{\rtf1\i 被控端}")
                    && c.text.as_deref() == Some("被控端")
                    && c.svg.as_deref() == Some(r#"<svg><circle r="2"/></svg>"#)
                    && c.excel_xml.as_deref() == Some("<Workbook><Worksheet/></Workbook>")
        )
    });
    assert!(
        got.is_some(),
        "应收到被控端富文本剪贴板事件（含 SVG/Excel）"
    );

    // 仅 SVG 也属于有效富文本
    session
        .send_clipboard_rich(None, None, None, Some("<svg/>"), None)
        .unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        backend.clipboard().lock().unwrap().get_svg().as_deref() == Some("<svg/>")
    }));

    // 空富文本不允许发送
    assert!(
        session
            .send_clipboard_rich(None, None, None, None, None)
            .is_err()
    );
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !_state.is_busy()));
    host.stop();
}

#[test]
fn 多格式剪贴板在一次同步中同时保留文本富文本与图片() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    // 被控端 -> 主控端：一次写入并推送文本 + HTML + RTF + SVG + Excel XML + PNG
    let host_png = sample_png(4, 3, b"multi-host-image");
    {
        let cb = backend.clipboard();
        let mut cb = cb.lock().unwrap();
        assert!(cb.set_multi(
            Some("被控端文本"),
            Some("<b>被控端 HTML</b>"),
            Some(r"{\rtf1\b 被控端 RTF}"),
            Some("<svg><rect width=\"1\" height=\"1\"/></svg>"),
            Some("<Workbook><Worksheet/></Workbook>"),
            Some(&host_png),
        ));
    }
    let got = wait_for(
        &session,
        Duration::from_secs(4),
        |e| matches!(e, ClientEvent::Clipboards(c) if c.has_image()),
    );
    match got {
        Some(ClientEvent::Clipboards(content)) => {
            assert_eq!(content.text.as_deref(), Some("被控端文本"));
            assert_eq!(content.html.as_deref(), Some("<b>被控端 HTML</b>"));
            assert_eq!(content.rtf.as_deref(), Some(r"{\rtf1\b 被控端 RTF}"));
            assert_eq!(
                content.svg.as_deref(),
                Some("<svg><rect width=\"1\" height=\"1\"/></svg>")
            );
            assert_eq!(
                content.excel_xml.as_deref(),
                Some("<Workbook><Worksheet/></Workbook>")
            );
            assert_eq!(content.image_png.as_deref(), Some(host_png.as_slice()));
            assert_eq!((content.image_width, content.image_height), (4, 3));
            assert_eq!(content.format_count(), 6);
        }
        other => panic!("应收到包含全部格式的 MultiClipboards 事件: {other:?}"),
    }

    // 主控端 -> 被控端：一次发送同样 6 种格式，被控端应全部原子写入
    let client_png = sample_png(5, 2, b"multi-client-image");
    session
        .send_multi_clipboards(vec![
            ClipboardEntry::text(ClipboardFormat::Text, "主控端文本"),
            ClipboardEntry::text(ClipboardFormat::Rtf, r"{\rtf1 主控端 RTF}"),
            ClipboardEntry::text(ClipboardFormat::Html, "<i>主控端 HTML</i>"),
            ClipboardEntry::png(client_png.clone(), 5, 2),
            ClipboardEntry::text(ClipboardFormat::ImageSvg, "<svg/>"),
            ClipboardEntry::bytes(
                ClipboardFormat::Special,
                b"<Workbook/>".to_vec(),
                CLIPBOARD_FORMAT_EXCEL_XML,
            ),
        ])
        .unwrap();
    let ok = wait_until(Duration::from_secs(4), || {
        let cb = backend.clipboard();
        let mut cb = cb.lock().unwrap();
        cb.get_text().as_deref() == Some("主控端文本")
            && cb.get_html().as_deref() == Some("<i>主控端 HTML</i>")
            && cb.get_rtf().as_deref() == Some(r"{\rtf1 主控端 RTF}")
            && cb.get_svg().as_deref() == Some("<svg/>")
            && cb.get_excel_xml().as_deref() == Some("<Workbook/>")
            && cb.get_image_png().as_deref() == Some(client_png.as_slice())
    });
    if !ok {
        let cb = backend.clipboard();
        let mut cb = cb.lock().unwrap();
        panic!(
            "被控端剪贴板应同时保留主控端发来的全部格式，实际 text={:?} html={:?} rtf={:?} svg={:?} excel={:?} png={:?}",
            cb.get_text(),
            cb.get_html(),
            cb.get_rtf(),
            cb.get_svg(),
            cb.get_excel_xml(),
            cb.get_image_png()
        );
    }

    session.close();
    host.stop();
}

#[test]
fn 文件管理器可列目录新建删除并受文件传输权限限制() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let tmp = TempDir::new("fm");
    std::fs::create_dir(tmp.path().join("docs")).unwrap();
    std::fs::write(tmp.path().join("a.txt"), b"hello world").unwrap();
    std::fs::write(tmp.path().join(".hidden"), b"x").unwrap();
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    let base = tmp.path().to_string_lossy().to_string();

    let resp = session.list_remote_dir(&base).expect("列目录应成功");
    assert_eq!(resp.path, base);
    assert_eq!(resp.home.len() > 0, true);
    let names: Vec<&str> = resp.entries.iter().map(|e| e.name.as_str()).collect();
    // 文件夹优先；隐藏文件仍返回，由主控端界面开关过滤
    assert_eq!(names, vec!["docs", ".hidden", "a.txt"]);
    let a = resp.entries.iter().find(|e| e.name == "a.txt").unwrap();
    assert!(!a.is_dir);
    assert_eq!(a.size, 11);
    assert!(!a.hidden);
    assert!(resp.entries.iter().any(|e| e.name == ".hidden" && e.hidden));

    // 新建目录
    let sub = tmp.path().join("new").join("dir");
    std::fs::create_dir_all(tmp.path().join("new")).unwrap();
    session
        .create_remote_dir(&sub.to_string_lossy())
        .expect("新建目录应成功");
    assert!(sub.is_dir());
    // 重复创建失败
    assert!(session.create_remote_dir(&sub.to_string_lossy()).is_err());

    // 重命名文件与目录，拒绝覆盖已有条目与非法名称
    session
        .rename_remote_path(&tmp.path().join("a.txt").to_string_lossy(), "b.txt")
        .expect("重命名文件应成功");
    assert!(!tmp.path().join("a.txt").exists());
    assert!(tmp.path().join("b.txt").is_file());
    assert!(
        session
            .rename_remote_path(&tmp.path().join("b.txt").to_string_lossy(), "docs")
            .is_err()
    );
    assert!(
        session
            .rename_remote_path(&tmp.path().join("b.txt").to_string_lossy(), "bad/name")
            .is_err()
    );
    session
        .rename_remote_path(&tmp.path().join("docs").to_string_lossy(), "papers")
        .expect("重命名目录应成功");
    assert!(tmp.path().join("papers").is_dir());

    // 删除文件与递归删除目录
    session
        .delete_remote_path(&tmp.path().join("b.txt").to_string_lossy())
        .expect("删除文件应成功");
    assert!(!tmp.path().join("b.txt").exists());
    session
        .delete_remote_path(&tmp.path().join("papers").to_string_lossy())
        .expect("删除目录应成功");
    assert!(!tmp.path().join("papers").exists());

    // 相对路径被拒绝
    assert!(session.list_remote_dir("relative").is_err());

    // 被控端关闭文件传输权限后立即拒绝所有文件管理器操作
    assert!(state.set_active_permission(PermissionKind::FileTransfer, false));
    let err = session.list_remote_dir(&base).unwrap_err();
    assert!(err.contains("权限"), "应提示权限不足: {err}");
    assert!(session.delete_remote_path(&base).is_err());
    assert!(state.set_active_permission(PermissionKind::FileTransfer, true));
    assert!(session.list_remote_dir(&base).is_ok());

    session.close();
    host.stop();
}

#[test]
fn 文字聊天双向收发并校验空消息() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    // 空白消息与超长消息被拒绝
    assert!(session.send_chat("   ").is_err());
    assert!(
        session
            .send_chat(&"字".repeat(restdesk_protocol::ChatMsg::MAX_CHARS + 1))
            .is_err()
    );

    // 主控端 -> 被控端
    session.send_chat("  你好，被控端  ").unwrap();
    let mut host_entries = Vec::new();
    assert!(wait_until(Duration::from_secs(3), || {
        host_entries.extend(state.take_chat_entries());
        host_entries
            .iter()
            .any(|e| e.from_controller && e.text == "你好，被控端")
    }));

    // 被控端 -> 主控端（等待聊天发送通道注册完成）
    assert!(wait_until(Duration::from_secs(3), || {
        state.send_chat("收到，主控端").is_ok()
    }));
    let got = wait_for(
        &session,
        Duration::from_secs(3),
        |e| matches!(e, ClientEvent::Chat(t) if t == "收到，主控端"),
    );
    assert!(got.is_some(), "主控端应收到被控端聊天消息");
    // 被控端本机聊天记录中也应记录自己发出的消息
    assert!(wait_until(Duration::from_secs(3), || {
        host_entries.extend(state.take_chat_entries());
        host_entries
            .iter()
            .any(|e| !e.from_controller && e.text == "收到，主控端")
    }));

    session.close();
    host.stop();
}

#[test]
fn 上传文件到指定远端目录并保存到当前目录() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let tmp = TempDir::new("upload-dest");
    let dest = tmp.path().join("目标目录");
    std::fs::create_dir(&dest).unwrap();
    let local = TempDir::new("upload-src");
    let src = local.path().join("报告.txt");
    std::fs::write(&src, b"upload to current dir").unwrap();

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    let ids = session
        .send_files_to(&[src.clone()], &dest.to_string_lossy(), false)
        .expect("提交上传应成功");
    assert_eq!(ids.len(), 1);
    let expected = dest.join("报告.txt");
    assert!(
        wait_until(Duration::from_secs(5), || expected.is_file()),
        "文件应上传到指定远端目录"
    );
    assert_eq!(std::fs::read(&expected).unwrap(), b"upload to current dir");
    // 默认接收目录不应出现该文件
    assert!(!state.receive_dir().join("报告.txt").exists());

    // 目标目录不存在时被控端拒绝接收
    let missing = tmp.path().join("不存在");
    let _ = session
        .send_files_to(&[src.clone()], &missing.to_string_lossy(), false)
        .unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(ev, ClientEvent::FileTransfer(u) if u.finished && !u.ok)
        })
        .is_some(),
        "不存在的目标目录应返回失败事件"
    );

    // 相对目标目录在客户端直接拒绝
    assert!(session.send_files_to(&[src], "relative", false).is_err());

    session.close();
    host.stop();
}

#[test]
fn 双重认证需要并校验动态验证码() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
    state.set_totp_secret(secret);

    // 未提供验证码：提示需要双重认证
    assert!(matches!(
        expect_connect_error(addr, "880012"),
        ConnectError::Auth(AuthFail::TotpRequired)
    ));

    // 错误验证码
    let mut wrong = ConnectOptions::new(addr, "880012", "主控端");
    wrong.totp_code = "000000".to_string();
    assert!(matches!(
        ClientSession::connect(wrong),
        Err(ConnectError::Auth(AuthFail::BadTotp))
    ));

    // 正确验证码（按当前时间生成）
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let code = restdesk_protocol::totp::totp_code(secret, now).unwrap();
    let mut ok = ConnectOptions::new(addr, "880012", "主控端");
    ok.totp_code = code;
    let mut session = ClientSession::connect(ok).expect("携带正确验证码应连接成功");
    session.close();
    host.stop();
}

#[test]
fn 关闭受信任设备后令牌失效且不再颁发新令牌() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880015");
    let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
    state.set_totp_secret(secret);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let code = restdesk_protocol::totp::totp_code(secret, now).unwrap();

    // 先正常记住设备并取得令牌
    let mut first = ConnectOptions::new(addr, "880015", "主控端");
    first.totp_code = code.clone();
    first.client_device_id = "111222333".to_string();
    first.remember_device = true;
    let mut session = ClientSession::connect(first).expect("验证码正确应连接成功");
    let grant = session.trust_grant().cloned().expect("应颁发令牌");
    let host_device_id = session.info().device_id.clone();
    session.close();
    assert!(
        wait_until(Duration::from_secs(4), || !state.is_busy()),
        "首次会话关闭后应释放占位"
    );
    assert_eq!(state.trusted_clients().len(), 1);

    // 参照 RustDesk `enable-trusted-devices`：关闭后旧令牌不再跳过 2FA
    state.set_enable_trusted_devices(false);
    assert!(state.trusted_clients().is_empty());
    let mut with_old_token = ConnectOptions::new(addr, "880015", "主控端");
    with_old_token.client_device_id = "111222333".to_string();
    with_old_token
        .trust_tokens
        .insert(host_device_id.clone(), grant.clone());
    assert!(matches!(
        ClientSession::connect(with_old_token),
        Err(ConnectError::Auth(AuthFail::TotpRequired))
    ));

    // 关闭状态下即使通过验证码并勾选记住设备，也不会颁发新令牌
    let mut disabled_remember = ConnectOptions::new(addr, "880015", "主控端");
    disabled_remember.totp_code = code.clone();
    disabled_remember.client_device_id = "111222333".to_string();
    disabled_remember.remember_device = true;
    let mut session = ClientSession::connect(disabled_remember).expect("验证码正确应连接成功");
    assert!(session.trust_grant().is_none());
    session.close();
    assert!(
        wait_until(Duration::from_secs(4), || !state.is_busy()),
        "关闭状态下会话关闭后应释放占位"
    );
    assert!(state.trusted_clients().is_empty());

    // 重新开启后旧令牌仍无效，必须重新记住设备
    state.set_enable_trusted_devices(true);
    let mut still_old = ConnectOptions::new(addr, "880015", "主控端");
    still_old.client_device_id = "111222333".to_string();
    still_old.trust_tokens.insert(host_device_id, grant);
    assert!(matches!(
        ClientSession::connect(still_old),
        Err(ConnectError::Auth(AuthFail::TotpRequired))
    ));
    host.stop();
}

#[test]
fn 受信任设备可跳过双重认证且错误令牌无效() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
    state.set_totp_secret(secret);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let code = restdesk_protocol::totp::totp_code(secret, now).unwrap();

    // 首次通过验证码并勾选记住设备：应颁发受信任设备令牌
    let mut first = ConnectOptions::new(addr, "880012", "主控端");
    first.totp_code = code;
    first.client_device_id = "111222333".to_string();
    first.remember_device = true;
    let mut session = ClientSession::connect(first).expect("验证码正确应连接成功");
    let grant = session
        .trust_grant()
        .cloned()
        .expect("应颁发受信任设备令牌");
    assert!(grant.expires_at > now + 29 * 24 * 3600);
    let host_device_id = session.info().device_id.clone();
    session.close();
    assert!(
        wait_until(Duration::from_secs(4), || !state.is_busy()),
        "首次会话关闭后应释放会话占位"
    );

    // 被控端已记录该受信任设备（仅保存令牌摘要）
    let trusted = state.trusted_clients();
    assert_eq!(trusted.len(), 1);
    assert_eq!(trusted[0].device_id, "111222333");
    assert_ne!(trusted[0].token_hash, grant.token);

    // 携带受信任令牌、不提供验证码即可连接
    let mut second = ConnectOptions::new(addr, "880012", "主控端");
    second.client_device_id = "111222333".to_string();
    second
        .trust_tokens
        .insert(host_device_id.clone(), grant.clone());
    let mut session = ClientSession::connect(second).expect("受信任设备应免验证码连接");
    assert!(session.trust_grant().is_none());
    session.close();
    assert!(
        wait_until(Duration::from_secs(4), || !state.is_busy()),
        "免验证码会话关闭后应释放会话占位"
    );

    // 错误令牌仍要求验证码
    let mut bad = ConnectOptions::new(addr, "880012", "主控端");
    bad.client_device_id = "111222333".to_string();
    bad.trust_tokens.insert(
        host_device_id,
        restdesk_protocol::TrustGrant {
            token: "deadbeef".to_string(),
            expires_at: grant.expires_at,
        },
    );
    assert!(matches!(
        ClientSession::connect(bad),
        Err(ConnectError::Auth(AuthFail::TotpRequired))
    ));
    host.stop();
}

#[test]
fn 端口转发回环回显并拒绝非局域网目标() {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};

    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let echo_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_addr = echo_listener.local_addr().unwrap();
    let echo_thread = std::thread::spawn(move || {
        let (mut stream, _) = echo_listener.accept().unwrap();
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).unwrap();
        stream.write_all(&buf[..n]).unwrap();
        let _ = stream.flush();
        let _ = stream.shutdown(Shutdown::Both);
    });

    let mut pf_opts = ConnectOptions::new(addr, "880012", "主控端")
        .with_port_forward_target(echo_addr.ip().to_string(), echo_addr.port() as u32);
    pf_opts.conn_type = ConnType::PortForward;
    let mut session = ClientSession::connect(pf_opts).unwrap();
    assert!(session.is_port_forward());
    assert_eq!(
        session.port_forward_target(),
        Some(echo_addr.to_string().as_str())
    );
    let pf = session.port_forward();

    // 与登录目标不一致的远端目标由被控端拒绝
    let mismatch = pf.open("8.8.8.8:53").unwrap_err();
    assert!(
        mismatch.contains("未授权"),
        "应提示目标未授权，实际：{mismatch}"
    );

    // 回环目标经被控端转发，数据双向回显
    let (id, rx) = pf.open(&echo_addr.to_string()).expect("应建立端口转发");
    pf.send(id, b"hello port forward").unwrap();
    let data = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("应收到转发回传的数据");
    assert_eq!(data, b"hello port forward");
    pf.close(id);

    echo_thread.join().unwrap();
    session.close();
    host.stop();
}

#[test]
fn 端口转发多通道窗口流控并实时校验收回隧道权限() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let echo_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_addr = echo_listener.local_addr().unwrap();
    let accept_thread = std::thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = echo_listener.accept().unwrap();
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 || stream.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
            });
        }
    });

    let mut pf_opts = ConnectOptions::new(addr, "880012", "主控端")
        .with_port_forward_target(echo_addr.ip().to_string(), echo_addr.port() as u32);
    pf_opts.conn_type = ConnType::PortForward;
    let mut session = ClientSession::connect(pf_opts).unwrap();
    let pf = session.port_forward();

    // 第一条通道传输 1 MiB：超过单通道窗口，双方都必须依赖 window_update 推进
    let (id1, rx1) = pf
        .open(&echo_addr.to_string())
        .expect("应建立第一条端口转发");
    let payload: Vec<u8> = (0..1024 * 1024).map(|i| (i % 251) as u8).collect();
    let sender = pf.clone();
    let to_send = payload.clone();
    let send_thread = std::thread::spawn(move || {
        sender.send(id1, &to_send).expect("大流量发送应成功");
    });
    let mut received = Vec::with_capacity(payload.len());
    while received.len() < payload.len() {
        let chunk = rx1
            .recv_timeout(Duration::from_secs(8))
            .expect("应持续收到大流量回显数据");
        pf.confirm_drained(id1, chunk.len());
        received.extend_from_slice(&chunk);
    }
    send_thread.join().unwrap();
    assert_eq!(received, payload);

    // 第二条通道与第一条并发存在
    let (id2, rx2) = pf
        .open(&echo_addr.to_string())
        .expect("应建立第二条端口转发");
    pf.send(id2, b"second channel").unwrap();
    let chunk = rx2.recv_timeout(Duration::from_secs(3)).unwrap();
    pf.confirm_drained(id2, chunk.len());
    assert_eq!(chunk, b"second channel");

    // 会话中收回隧道权限：拒绝新通道，已建立通道继续转发
    state
        .active()
        .expect("应有活跃会话")
        .set_permission(PermissionKind::Tunnel, false);
    assert!(
        pf.open(&echo_addr.to_string()).is_err(),
        "收回权限后不应允许打开新通道"
    );
    pf.send(id2, b"still allowed").unwrap();
    let chunk = rx2.recv_timeout(Duration::from_secs(3)).unwrap();
    pf.confirm_drained(id2, chunk.len());
    assert_eq!(chunk, b"still allowed");

    pf.close(id1);
    pf.close(id2);
    accept_thread.join().unwrap();
    session.close();
    host.stop();
}

#[test]
fn 端口转发多映射可在主会话期间建立独立目标登录并受实时权限约束() {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener};

    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let spawn_echo = || {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let echo_addr = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 64];
            let n = stream.read(&mut buf).unwrap();
            stream.write_all(&buf[..n]).unwrap();
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Both);
        });
        (echo_addr, thread)
    };
    let (first_addr, first_thread) = spawn_echo();
    let (second_addr, second_thread) = spawn_echo();

    let mut first_opts = ConnectOptions::new(addr, "880012", "主控端")
        .with_port_forward_target(first_addr.ip().to_string(), first_addr.port() as u32);
    first_opts.conn_type = ConnType::PortForward;
    let mut first = ClientSession::connect(first_opts).expect("首个端口转发登录应成功");
    assert!(state.is_busy());
    // 主会话自身目标正常转发
    let first_pf = first.port_forward();
    let (first_id, first_rx) = first_pf
        .open(&first_addr.to_string())
        .expect("应建立主目标通道");
    first_pf.send(first_id, b"first target").unwrap();
    let first_data = first_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("应收到主目标回显");
    assert_eq!(first_data, b"first target");
    first_pf.close(first_id);

    // 主会话在线期间，为另一目标建立独立登录会话
    let mut second_opts = ConnectOptions::new(addr, "880012", "主控端")
        .with_port_forward_target(second_addr.ip().to_string(), second_addr.port() as u32);
    second_opts.conn_type = ConnType::PortForward;
    let mut second = ClientSession::connect(second_opts).expect("附加目标登录应成功");
    assert!(state.is_busy(), "附加隧道会话不应释放主会话占位");
    let pf = second.port_forward();
    let (id, rx) = pf
        .open(&second_addr.to_string())
        .expect("应建立第二目标通道");
    pf.send(id, b"second target").unwrap();
    let data = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("应收到第二目标回显");
    assert_eq!(data, b"second target");
    pf.close(id);

    // 主会话实时收回隧道权限后，附加会话的新通道也被拒绝
    assert!(state.set_active_permission(PermissionKind::Tunnel, false));
    let err = pf.open(&second_addr.to_string()).unwrap_err();
    assert!(
        err.contains("未允许") || err.contains("未授权"),
        "应拒绝新通道，实际：{err}"
    );

    second.close();
    first.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    first_thread.join().unwrap();
    second_thread.join().unwrap();
    host.stop();
}

#[test]
fn 端口转发登录时校验隧道权限并拒绝非法目标() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");

    // 被控端收回端口转发权限后，独立端口转发连接在登录阶段即被拒绝
    let mut perms = Permissions::all();
    perms.tunnel = false;
    state.set_default_permissions(perms);
    let mut denied =
        ConnectOptions::new(addr, "880012", "主控端").with_port_forward_target("127.0.0.1", 80);
    denied.conn_type = ConnType::PortForward;
    assert!(matches!(
        ClientSession::connect(denied),
        Err(ConnectError::Auth(AuthFail::TunnelNotAllowed))
    ));
    assert!(
        wait_until(Duration::from_secs(2), || !state.is_busy()),
        "被拒绝的登录不应残留会话占位"
    );
    // 权限恢复后，端口为 0 的非法目标在主控端登录前即被拒绝，不发起网络连接
    state.set_default_permissions(Permissions::all());
    let mut invalid =
        ConnectOptions::new(addr, "880012", "主控端").with_port_forward_target("127.0.0.1", 0);
    invalid.conn_type = ConnType::PortForward;
    match ClientSession::connect(invalid) {
        Err(ConnectError::Protocol(msg)) => {
            assert!(msg.contains("1-65535"), "意外错误：{msg}");
        }
        Ok(_) => panic!("非法目标不应连接成功"),
        Err(e) => panic!("期望目标端口校验失败，实际 {e}"),
    }
    assert!(!state.is_busy(), "非法目标登录不应残留会话占位");
    host.stop();
}

#[test]
fn rdp连接复用端口转发隧道并默认转发本机3389() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880094");

    // 被控端关闭端口转发权限时，RDP 连接在登录阶段即被拒绝
    let mut perms = Permissions::all();
    perms.tunnel = false;
    state.set_default_permissions(perms);
    let mut denied =
        ConnectOptions::new(addr, "880094", "主控端").with_port_forward_target("RDP", 0);
    denied.conn_type = ConnType::Rdp;
    assert!(matches!(
        ClientSession::connect(denied),
        Err(ConnectError::Auth(AuthFail::TunnelNotAllowed))
    ));
    assert!(
        wait_until(Duration::from_secs(2), || !state.is_busy()),
        "被拒绝的 RDP 登录不应残留会话占位"
    );

    // 恢复权限后登录成功：RDP 复用端口转发隧道，目标规范为被控端 localhost:3389
    state.set_default_permissions(Permissions::all());
    let mut opts = ConnectOptions::new(addr, "880094", "主控端").with_port_forward_target("RDP", 0);
    opts.conn_type = ConnType::Rdp;
    let mut session = ClientSession::connect(opts).expect("RDP 连接应成功");
    assert!(session.is_rdp());
    assert!(session.is_port_forward());
    assert_eq!(session.info().conn_type, ConnType::Rdp);
    assert_eq!(session.port_forward_target(), Some("localhost:3389"));
    assert!(session.permissions().tunnel);
    assert!(!session.permissions().keyboard_mouse);
    session.close();
    assert!(wait_until(Duration::from_secs(8), || !state.is_busy()));
    host.stop();
}

#[test]
fn 会话结束后锁定选项在断开时按权限锁定被控端() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");

    // 开启“会话结束后锁定”，主动断开会话后被控端执行锁定动作
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    session.send_lock_after_session_end(true).unwrap();
    session.close();
    assert!(wait_until(Duration::from_secs(8), || !state.is_busy()));
    assert_eq!(backend.system_actions(), vec![SystemActionKind::Lock]);

    // 被控端键鼠权限关闭时，即使开启选项也不会锁定
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    state
        .active()
        .expect("应有活跃会话")
        .set_permission(PermissionKind::KeyboardMouse, false);
    session.send_lock_after_session_end(true).unwrap();
    session.close();
    assert!(wait_until(Duration::from_secs(8), || !state.is_busy()));
    assert_eq!(backend.system_actions(), vec![SystemActionKind::Lock]);

    // 开启后中途关闭选项，断开会话不锁定
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    session.send_lock_after_session_end(true).unwrap();
    session.send_lock_after_session_end(false).unwrap();
    session.close();
    assert!(wait_until(Duration::from_secs(8), || !state.is_busy()));
    assert_eq!(backend.system_actions(), vec![SystemActionKind::Lock]);

    host.stop();
}

#[test]
fn 系统快捷动作按权限执行并回传结果() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();

    // 默认键鼠权限开启：动作到达被控端后端并回传成功
    session
        .send_system_action(SystemActionKind::CtrlAltDel)
        .unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::SystemAction {
                action: SystemActionKind::CtrlAltDel,
                ..
            }
        )
    })
    .expect("应收到系统动作结果");
    assert!(matches!(ev, ClientEvent::SystemAction { ok: true, .. }));
    assert_eq!(backend.system_actions(), vec![SystemActionKind::CtrlAltDel]);

    // 关闭键鼠权限后，被控端拒绝执行且不触发后端副作用
    state
        .active()
        .expect("应有活跃会话")
        .set_permission(PermissionKind::KeyboardMouse, false);
    session.send_system_action(SystemActionKind::Lock).unwrap();
    let ev = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::SystemAction {
                action: SystemActionKind::Lock,
                ..
            }
        )
    })
    .expect("应收到拒绝结果");
    match ev {
        ClientEvent::SystemAction { ok, error, .. } => {
            assert!(!ok);
            assert!(error.unwrap_or_default().contains("权限"));
        }
        _ => unreachable!(),
    }
    assert_eq!(backend.system_actions(), vec![SystemActionKind::CtrlAltDel]);

    session.close();
    wait_until(Duration::from_secs(4), || !state.is_busy());
    host.stop();
}

#[test]
fn 远程音频采集发送与开关和权限控制() {
    let backend = TestBackend::new(64, 48).with_audio();
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    assert!(session.permissions().audio, "默认应授予远程音频权限");

    // 首次连接：被控端立即下发音频格式并持续发送 Opus 音频帧
    let fmt = wait_for(&session, Duration::from_secs(5), |ev| {
        matches!(ev, ClientEvent::AudioFormat { .. })
    })
    .expect("应收到音频格式");
    match fmt {
        ClientEvent::AudioFormat {
            sample_rate,
            channels,
        } => {
            assert_eq!(sample_rate, 48_000);
            assert_eq!(channels, 2);
        }
        _ => unreachable!(),
    }
    let frame = wait_for(
        &session,
        Duration::from_secs(5),
        |ev| matches!(ev, ClientEvent::AudioFrame(data) if !data.is_empty()),
    )
    .expect("应收到音频帧");
    match frame {
        ClientEvent::AudioFrame(data) => {
            assert!(data.len() <= 16 * 1024, "单个音频包不应超过协议上限");
        }
        _ => unreachable!(),
    }

    // 主控端关闭声音：不再收到音频帧
    session.send_audio_control(false).unwrap();
    sleep(Duration::from_millis(450));
    while session.events().try_recv().is_ok() {}
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut got_audio = false;
    while Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ClientEvent::AudioFrame(_)) => {
                got_audio = true;
                break;
            }
            Ok(_) => {}
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    assert!(!got_audio, "关闭声音后不应继续收到音频帧");

    // 重新开启声音：被控端重新下发格式并恢复音频帧
    session.send_audio_control(true).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(5), |ev| {
            matches!(ev, ClientEvent::AudioFormat { .. })
        })
        .is_some(),
        "恢复声音后应重新收到音频格式"
    );
    assert!(
        wait_for(&session, Duration::from_secs(5), |ev| {
            matches!(ev, ClientEvent::AudioFrame(data) if !data.is_empty())
        })
        .is_some(),
        "恢复声音后应重新收到音频帧"
    );

    // 被控端实时关闭“远程音频”权限：暂停采集
    state
        .active()
        .expect("应有活跃会话")
        .set_permission(PermissionKind::Audio, false);
    sleep(Duration::from_millis(450));
    while session.events().try_recv().is_ok() {}
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut got_audio = false;
    while Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ClientEvent::AudioFrame(_)) | Ok(ClientEvent::AudioFormat { .. }) => {
                got_audio = true;
                break;
            }
            Ok(_) => {}
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    assert!(!got_audio, "被控端关闭音频权限后不应再发送音频");

    // 被控端重新开启权限：恢复音频
    state
        .active()
        .expect("应有活跃会话")
        .set_permission(PermissionKind::Audio, true);
    assert!(
        wait_for(&session, Duration::from_secs(5), |ev| {
            matches!(ev, ClientEvent::AudioFormat { .. })
        })
        .is_some(),
        "重新授予音频权限后应恢复音频格式"
    );
    assert!(
        wait_for(&session, Duration::from_secs(5), |ev| {
            matches!(ev, ClientEvent::AudioFrame(data) if !data.is_empty())
        })
        .is_some(),
        "重新授予音频权限后应恢复音频帧"
    );

    // 默认采集系统声音；被控端设置音频输入设备后应重建采集并重新下发音频格式
    assert!(
        backend.audio_inputs().iter().all(|name| name.is_empty()),
        "默认音频输入应为空（系统声音环回）: {:?}",
        backend.audio_inputs()
    );
    state.set_audio_input("测试麦克风");
    assert!(
        wait_for(&session, Duration::from_secs(5), |ev| {
            matches!(ev, ClientEvent::AudioFormat { .. })
        })
        .is_some(),
        "切换音频输入设备后应重新收到音频格式"
    );
    assert!(
        wait_for(&session, Duration::from_secs(5), |ev| {
            matches!(ev, ClientEvent::AudioFrame(data) if !data.is_empty())
        })
        .is_some(),
        "切换音频输入设备后应继续收到音频帧"
    );
    assert!(
        wait_until(Duration::from_secs(2), || {
            backend.audio_inputs().last().map(String::as_str) == Some("测试麦克风")
        }),
        "音频线程应按新设备名重建采集: {:?}",
        backend.audio_inputs()
    );

    session.close();
    wait_until(Duration::from_secs(4), || !state.is_busy());
    host.stop();
}

#[test]
fn 语音通话请求可拒绝或接听并在挂断后恢复() {
    let backend = TestBackend::new(64, 48).with_audio();
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    // 排空初始远程声音事件
    sleep(Duration::from_millis(200));
    while session.events().try_recv().is_ok() {}

    // 发起语音通话 -> 被控端出现待接听请求；拒绝后返回 accepted=false
    session.start_voice_call().unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || state
            .pending_voice_call()
            .is_some()),
        "被控端应收到待接听的语音通话请求"
    );
    assert!(state.respond_voice_call(false));
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                ClientEvent::VoiceCallResponse {
                    accepted: false,
                    ..
                }
            )
        })
        .is_some()
    );
    assert!(!state.is_voice_call_active());
    assert!(!session.is_voice_call_active());

    // 再次发起 -> 接听：被控端音频源切换为默认输入设备并回发应答
    session.start_voice_call().unwrap();
    assert!(wait_until(Duration::from_secs(3), || {
        state.pending_voice_call().is_some()
    }));
    assert!(state.respond_voice_call(true));
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| {
            matches!(ev, ClientEvent::VoiceCallResponse { accepted: true, .. })
        })
        .is_some()
    );
    assert!(state.is_voice_call_active());
    assert!(
        wait_until(Duration::from_secs(3), || {
            backend.audio_inputs().iter().any(|name| name == "<voice>")
        }),
        "接听后应使用默认输入设备采集: {:?}",
        backend.audio_inputs()
    );
    assert!(
        wait_for(&session, Duration::from_secs(4), |ev| {
            matches!(ev, ClientEvent::AudioFrame(data) if !data.is_empty())
        })
        .is_some(),
        "语音通话中应收到被控端麦克风音频帧"
    );

    // 挂断：停止麦克风并清除被控端通话状态
    session.stop_voice_call().unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || !state.is_voice_call_active()),
        "挂断后被控端应退出语音通话状态"
    );
    assert!(!session.is_voice_call_active());

    session.close();
    wait_until(Duration::from_secs(4), || !state.is_busy());
    host.stop();
}

#[test]
fn 被控端未授予音频权限时不发送音频() {
    let backend = TestBackend::new(64, 48).with_audio();
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut perms = Permissions::all();
    perms.set(PermissionKind::Audio, false);
    state.set_default_permissions(perms);
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).unwrap();
    assert!(!session.permissions().audio);
    let deadline = Instant::now() + Duration::from_millis(800);
    let mut got_audio = false;
    while Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ClientEvent::AudioFrame(_)) | Ok(ClientEvent::AudioFormat { .. }) => {
                got_audio = true;
                break;
            }
            Ok(_) => {}
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    assert!(!got_audio, "未授予音频权限时不应发送音频");
    session.close();
    wait_until(Duration::from_secs(4), || !state.is_busy());
    host.stop();
}

#[test]
fn 切换控制端支持免密回连一次性授权与切回() {
    use restdesk_protocol::generate_switch_uuid;

    // 两台设备：A 初始为主控端，B 初始为被控端
    let backend_a = TestBackend::new(64, 48);
    let backend_b = TestBackend::new(64, 48);
    let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let recv_a =
        std::env::temp_dir().join(format!("restdesk-it-switch-a-{}-{}", std::process::id(), n));
    let recv_b =
        std::env::temp_dir().join(format!("restdesk-it-switch-b-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&recv_a);
    let _ = std::fs::remove_dir_all(&recv_b);
    let (mut host_a, state_a, addr_a) =
        start_test_host_with_options(&backend_a, "111111", "111111111", "HOST-A", recv_a.clone());
    let (mut host_b, state_b, addr_b) =
        start_test_host_with_options(&backend_b, "222222", "222222222", "HOST-B", recv_b.clone());

    // A 使用密码连接并控制 B
    let mut options = ConnectOptions::new(addr_b, "222222", "A-PC");
    options.client_device_id = "111111111".to_string();
    let mut session_a = ClientSession::connect(options).unwrap();
    assert!(wait_until(Duration::from_secs(3), || state_b.is_busy()));
    // 普通被控会话不允许直接切回控制端
    assert!(state_b.send_switch_back().is_err());

    // 非桌面连接类型携带合法切换 UUID 也必须被拒绝（参照 RustDesk SwitchSidesResponse 限制）
    let bad_uuid = generate_switch_uuid();
    state_a
        .register_switch_expect("222222222", &bad_uuid)
        .unwrap();
    let mut bad_type = ConnectOptions::new(addr_a, "", "B-PC");
    bad_type.client_device_id = "222222222".to_string();
    bad_type.conn_type = restdesk_protocol::ConnType::FileTransfer;
    bad_type.switch_uuid = bad_uuid;
    assert!(matches!(
        ClientSession::connect(bad_type),
        Err(ConnectError::Auth(AuthFail::SwitchRejected))
    ));

    // A 登记一次性切换 UUID 并把切换请求发给 B，随后关闭当前会话
    let uuid = generate_switch_uuid();
    state_a.register_switch_expect("222222222", &uuid).unwrap();
    assert!(session_a.send_switch_sides("bad", 0).is_err());
    session_a.send_switch_sides(&uuid, addr_a.port()).unwrap();
    session_a.close();

    // B 收到切换请求后生成待回连任务，并结束旧会话释放占用
    let mut outbound = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && outbound.is_none() {
        outbound = state_b.take_switch_outbound();
        if outbound.is_none() {
            sleep(Duration::from_millis(10));
        }
    }
    let outbound = outbound.expect("B 应登记待回连任务");
    assert_eq!(outbound.uuid, uuid);
    assert_eq!(outbound.target_addr, addr_a);
    assert_eq!(outbound.peer_device_id, "111111111");
    assert_eq!(outbound.peer_name, "A-PC");
    assert!(wait_until(Duration::from_secs(4), || !state_b.is_busy()));

    // B 携带 UUID 反向连接 A：即使 A 设有访问密码且默认密码模式，也应免密通过
    let mut reverse = ConnectOptions::new(outbound.target_addr, "", "B-PC");
    reverse.client_device_id = "222222222".to_string();
    reverse.switch_uuid = uuid.clone();
    let mut session_b = ClientSession::connect(reverse).unwrap();
    assert!(session_b.is_switch_back_allowed());
    assert_eq!(session_b.info().device_id, "111111111");
    assert_eq!(session_b.info().hostname, "HOST-A");
    assert!(
        wait_until(Duration::from_secs(3), || {
            state_a
                .active()
                .map(|c| c.is_from_switch())
                .unwrap_or(false)
        }),
        "A 本机页应识别为切换控制端会话"
    );

    // UUID 已消费：重放或伪造的切换 UUID 均被拒绝
    let mut replay = ConnectOptions::new(addr_a, "", "B-PC");
    replay.client_device_id = "222222222".to_string();
    replay.switch_uuid = uuid.clone();
    assert!(matches!(
        ClientSession::connect(replay),
        Err(ConnectError::Auth(AuthFail::SwitchRejected))
    ));
    let mut forged = ConnectOptions::new(addr_a, "", "B-PC");
    forged.client_device_id = "222222222".to_string();
    forged.switch_uuid = generate_switch_uuid();
    assert!(matches!(
        ClientSession::connect(forged),
        Err(ConnectError::Auth(AuthFail::SwitchRejected))
    ));

    // A 本机页点击“切回控制端”：B 收到 SwitchBack；重复下发只生效一次
    state_a.send_switch_back().unwrap();
    assert!(
        wait_for(&session_b, Duration::from_secs(3), |ev| {
            matches!(ev, ClientEvent::SwitchBack)
        })
        .is_some(),
        "B 应收到切回控制端请求"
    );
    assert!(!session_b.is_switch_back_allowed());
    state_a.send_switch_back().unwrap();
    assert!(
        wait_for(&session_b, Duration::from_millis(400), |ev| {
            matches!(ev, ClientEvent::SwitchBack)
        })
        .is_none(),
        "同一次切换回连只允许处理一次 SwitchBack"
    );

    // B 收到切回后再次发起切换：B 登记新 UUID 并请求 A 回连，形成来回切换闭环
    let uuid2 = generate_switch_uuid();
    state_b.register_switch_expect("111111111", &uuid2).unwrap();
    session_b.send_switch_sides(&uuid2, addr_b.port()).unwrap();
    session_b.close();
    let mut outbound2 = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && outbound2.is_none() {
        outbound2 = state_a.take_switch_outbound();
        if outbound2.is_none() {
            sleep(Duration::from_millis(10));
        }
    }
    let outbound2 = outbound2.expect("A 应登记第二次待回连任务");
    assert_eq!(outbound2.uuid, uuid2);
    assert_eq!(outbound2.target_addr, addr_b);
    assert!(wait_until(Duration::from_secs(4), || !state_a.is_busy()));

    let mut reverse2 = ConnectOptions::new(outbound2.target_addr, "", "A-PC");
    reverse2.client_device_id = "111111111".to_string();
    reverse2.switch_uuid = uuid2;
    let session_a2 = ClientSession::connect(reverse2).unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || {
            state_b
                .active()
                .map(|c| c.is_from_switch())
                .unwrap_or(false)
        }),
        "B 本机页应识别为第二次切换控制端会话"
    );

    drop(session_a2);
    wait_until(Duration::from_secs(4), || !state_b.is_busy());
    host_a.stop();
    host_b.stop();
    let _ = std::fs::remove_dir_all(&recv_a);
    let _ = std::fs::remove_dir_all(&recv_b);
}

/// 手动冒烟测试：使用真实 Windows 系统后端（真实屏幕 + WASAPI 环回采集）验证远程音频端到端链路。
/// 运行方式：`cargo test -p restdesk-client --test integration -- --ignored --nocapture 真实系统后端音频`
#[test]
#[ignore = "需要真实屏幕与音频设备，手动执行"]
fn 真实系统后端音频端到端冒烟() {
    let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let recv_dir =
        std::env::temp_dir().join(format!("restdesk-real-audio-{}-{}", std::process::id(), n));
    let _ = std::fs::remove_dir_all(&recv_dir);
    std::fs::create_dir_all(&recv_dir).unwrap();
    let mut cfg = HostConfig::new("123456789", "REAL-HOST", 0);
    cfg.password = "880012".to_string();
    cfg.fps = 2;
    cfg.quality = 30;
    cfg.receive_dir = recv_dir.clone();
    let backend: Arc<dyn HostBackend> = Arc::new(SystemBackend);
    let mut host = HostService::start(cfg, backend).expect("启动真实被控端失败");
    let addr = std::net::SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        host.local_addr().port(),
    );
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "真实音频冒烟")).unwrap();
    let fmt = wait_for(&session, Duration::from_secs(5), |ev| {
        matches!(ev, ClientEvent::AudioFormat { .. })
    })
    .expect("真实系统后端应在 5 秒内下发音频格式");
    let (sample_rate, channels) = match fmt {
        ClientEvent::AudioFormat {
            sample_rate,
            channels,
        } => (sample_rate, channels),
        _ => unreachable!(),
    };
    println!("真实系统音频格式: {sample_rate} Hz / {channels} 声道");
    let packet = wait_for(
        &session,
        Duration::from_secs(5),
        |ev| matches!(ev, ClientEvent::AudioFrame(data) if !data.is_empty()),
    )
    .expect("真实系统后端应在 5 秒内发送音频帧");
    let data = match packet {
        ClientEvent::AudioFrame(data) => data,
        _ => unreachable!(),
    };
    println!("收到真实音频包: {} 字节", data.len());
    // 走一遍真实输出设备的解码播放（播放当前系统声音，若系统静音则为静音）
    let mut playback = AudioPlayback::new();
    playback.set_format(sample_rate, channels);
    playback.handle_frame(&data);
    session.close();
    wait_until(Duration::from_secs(4), || !host.state().is_busy());
    host.stop();
    let _ = std::fs::remove_dir_all(&recv_dir);
}

#[test]
fn 会话录制将远端画面写入_mjpeg_avi_并在停止时收尾() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880013");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880013", "录制主控端")).unwrap();
    assert!(session.permissions().recording);
    // 连接建立后到开始录制前可能已有初始画面进入事件队列，先排空避免被计入录制帧数
    while session.events().try_recv().is_ok() {}
    let tmp = TempDir::new("recording");
    let dir = tmp.path().join("rec");
    session.start_recording_in(&dir).unwrap();
    assert!(session.is_recording());
    // 重复开始应返回错误
    assert!(session.start_recording_in(&dir).is_err());

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut frames = 0;
    while frames < 3 && Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ClientEvent::Frame(_)) => frames += 1,
            Ok(_) => {}
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    assert!(frames >= 3, "应在录制期间收到至少 3 帧，实际 {frames}");

    // 录像需满 1 秒才会保留（RustDesk MIN_SECS 规则），期间继续读取事件避免队列堆积
    let deadline = Instant::now() + Duration::from_millis(1300);
    while Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ClientEvent::Frame(_)) => frames += 1,
            Ok(_) => {}
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    let summary = session.stop_recording().unwrap();
    assert!(!session.is_recording());
    assert!(summary.files.len() >= 1, "应至少生成一个录像文件");
    // 开始录制与事件队列排空之间存在边界：录制启动前最后一帧可能已在录制线程跳过写入后
    // 才投递到事件队列，被测试循环计入 frames，因此允许最多 1 帧的统计偏差。
    assert!(
        summary.frames + 1 >= frames,
        "录制帧数应不少于测试期间取出的画面帧数（允许 1 帧边界偏差）：录制 {}，取出 {frames}",
        summary.frames
    );
    assert!(summary.duration_ms > 0);
    assert!(
        summary.errors.is_empty(),
        "不应有录制错误: {:?}",
        summary.errors
    );

    let path = &summary.files[0];
    let name = path.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("outgoing_123456789_"), "文件名: {name}");
    assert!(
        name.contains("_display0_"),
        "文件名应包含显示器序号: {name}"
    );
    assert!(name.ends_with("_mjpeg.avi"), "文件名: {name}");
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"AVI ");
    assert!(
        bytes.windows(4).any(|w| w == b"idx1"),
        "应收尾写入 idx1 索引"
    );
    assert!(bytes.windows(4).any(|w| w == b"00dc"), "应包含 JPEG 数据块");

    // 停止后再次停止应报错
    assert!(session.stop_recording().is_err());
    session.close();
    wait_until(Duration::from_secs(4), || !state.is_busy());
    host.stop();
}

#[test]
fn 被控端实时收回录制权限时主控端立即停止录制并更新权限快照() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880031");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880031", "录制主控端")).unwrap();
    assert!(session.permissions().recording);
    let tmp = TempDir::new("recording-revoke");
    let dir = tmp.path().join("rec");
    session.start_recording_in(&dir).unwrap();
    assert!(session.is_recording());
    // 至少收到两帧再收回权限，确保录制线程已实际收到画面
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut frames = 0;
    while frames < 2 && Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ClientEvent::Frame(_)) => frames += 1,
            Ok(_) => {}
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    assert!(frames >= 2, "录制期间应收到画面帧，实际 {frames}");

    // 被控端在会话进行中关闭“会话录制”权限
    assert!(state.set_active_permission(PermissionKind::Recording, false));
    let revoked = wait_for(
        &session,
        Duration::from_secs(4),
        |ev| matches!(ev, ClientEvent::PermissionsChanged(p) if !p.recording),
    );
    assert!(revoked.is_some(), "主控端应实时收到权限变更推送");
    assert!(!session.permissions().recording);
    assert!(
        !session.is_recording(),
        "被控端收回录制权限后主控端应立即停止录制"
    );
    // 权限收回后不可再开启录制
    assert!(
        session
            .start_recording_in(&dir)
            .unwrap_err()
            .contains("未授予")
    );

    // 重新授予权限后应再次推送权限快照，并允许重新开始录制
    assert!(state.set_active_permission(PermissionKind::Recording, true));
    let restored = wait_for(
        &session,
        Duration::from_secs(4),
        |ev| matches!(ev, ClientEvent::PermissionsChanged(p) if p.recording),
    );
    assert!(restored.is_some(), "重新授予权限后应收到权限变更推送");
    assert!(session.permissions().recording);
    session.start_recording_in(&dir).unwrap();
    assert!(session.is_recording());
    session.stop_recording().unwrap();

    session.close();
    wait_until(Duration::from_secs(4), || !state.is_busy());
    host.stop();
}

#[test]
fn 断开会话时自动收尾正在进行的录像() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880014");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880014", "录制主控端")).unwrap();
    let tmp = TempDir::new("recording-close");
    let dir = tmp.path().join("rec");
    session.start_recording_in(&dir).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(5), |ev| matches!(
            ev,
            ClientEvent::Frame(_)
        ))
        .is_some(),
        "应收到视频帧"
    );
    // 未手动停止录制，持续超过 1 秒后直接关闭会话：close/Drop 应自动收尾并写入索引
    sleep(Duration::from_millis(1300));
    session.close();
    let files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "avi"))
        .collect();
    assert_eq!(files.len(), 1, "应留下一个已收尾的录像文件");
    let bytes = std::fs::read(&files[0]).unwrap();
    assert!(
        bytes.windows(4).any(|w| w == b"idx1"),
        "关闭会话时应写入索引"
    );
    wait_until(Duration::from_secs(4), || !state.is_busy());
    host.stop();
}

/// 启动测试被控端并指定传入会话自动录制目录（开启/关闭由调用方配置）。
fn start_test_host_with_recording_dir(
    backend: &TestBackend,
    password: &str,
    auto_record_incoming: bool,
    recording_dir: PathBuf,
) -> (HostService, Arc<HostState>, std::net::SocketAddr) {
    let mut cfg = HostConfig::new("123456789", "TEST-HOST", 0);
    cfg.password = password.to_string();
    cfg.fps = 25;
    cfg.quality = 80;
    cfg.receive_dir = std::env::temp_dir().join(format!("restdesk-it-recv-{}", std::process::id()));
    cfg.auto_record_incoming = auto_record_incoming;
    cfg.recording_dir = recording_dir;
    let backend_arc: Arc<dyn HostBackend> = Arc::new(backend.clone());
    let host = HostService::start(cfg, backend_arc).expect("启动被控端失败");
    let addr = std::net::SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        host.local_addr().port(),
    );
    let state = host.state();
    (host, state, addr)
}

#[test]
fn 被控端开启传入会话自动录制时写入_incoming_录像且不依赖主控端录制() {
    let backend = TestBackend::new(64, 48);
    let tmp = TempDir::new("host-incoming-rec");
    let dir = tmp.path().join("rec");
    let (mut host, state, addr) =
        start_test_host_with_recording_dir(&backend, "880016", true, dir.clone());
    assert!(state.auto_record_incoming());
    assert_eq!(state.recording_dir(), dir);
    let mut perms = Permissions::all();
    perms.set(PermissionKind::Recording, false);
    state.set_default_permissions(perms);
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880016", "普通主控端")).unwrap();
    assert!(
        !session.permissions().recording,
        "主控端录制权限关闭不影响被控端本机录制"
    );
    assert!(
        wait_for(&session, Duration::from_secs(5), |ev| matches!(
            ev,
            ClientEvent::Frame(_)
        ))
        .is_some(),
        "应收到视频帧"
    );
    // 被控端传入录制需满 1 秒才会保留（RustDesk MIN_SECS 规则）
    sleep(Duration::from_millis(1300));
    session.close();
    assert!(
        wait_until(Duration::from_secs(4), || !state.is_busy()),
        "会话收尾后应释放占位"
    );
    let files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "avi"))
        .collect();
    assert_eq!(files.len(), 1, "应生成一个传入会话录像文件");
    let name = files[0].file_name().unwrap().to_string_lossy().to_string();
    assert!(name.starts_with("incoming_123456789_"), "文件名: {name}");
    assert!(name.contains("_display0_"), "文件名: {name}");
    assert!(name.ends_with("_mjpeg.avi"), "文件名: {name}");
    let bytes = std::fs::read(&files[0]).unwrap();
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"AVI ");
    assert!(
        bytes.windows(4).any(|w| w == b"idx1"),
        "收尾应写入 idx1 索引"
    );
    assert!(bytes.windows(4).any(|w| w == b"00dc"), "应包含 JPEG 数据块");
    host.stop();
}

#[test]
fn 被控端默认关闭传入会话自动录制时不产生录像() {
    let backend = TestBackend::new(64, 48);
    let tmp = TempDir::new("host-incoming-off");
    let dir = tmp.path().join("rec");
    let (mut host, state, addr) =
        start_test_host_with_recording_dir(&backend, "880017", false, dir.clone());
    assert!(!state.auto_record_incoming());
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880017", "普通主控端")).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(5), |ev| matches!(
            ev,
            ClientEvent::Frame(_)
        ))
        .is_some(),
        "应收到视频帧"
    );
    session.close();
    wait_until(Duration::from_secs(4), || !state.is_busy());
    assert!(!dir.exists(), "默认关闭时不应创建录像目录");
    host.stop();
}

#[test]
fn 被控端未授予录制权限时拒绝开始录制() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880015");
    let mut perms = Permissions::all();
    perms.set(PermissionKind::Recording, false);
    state.set_default_permissions(perms);
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880015", "录制主控端")).unwrap();
    assert!(!session.permissions().recording);
    let tmp = TempDir::new("recording-denied");
    let dir = tmp.path().join("rec");
    let err = session.start_recording_in(&dir).unwrap_err();
    assert!(err.contains("未授予会话录制权限"), "错误信息: {err}");
    assert!(!session.is_recording());
    assert!(!dir.exists(), "被拒绝时不应创建录像目录");
    session.close();
    wait_until(Duration::from_secs(4), || !state.is_busy());
    host.stop();
}

/// 构造查看摄像头连接参数。
fn view_camera_options(
    addr: std::net::SocketAddr,
    password: &str,
    client_name: &str,
) -> ConnectOptions {
    let mut opts = ConnectOptions::new(addr, password, client_name);
    opts.conn_type = ConnType::ViewCamera;
    opts
}

#[test]
fn 查看摄像头会话仅授予摄像头权限并可切换摄像头() {
    let backend = TestBackend::new(320, 240).with_cameras(&[(160, 120), (64, 48)]);
    let (mut host, state, addr) = start_test_host(&backend, "880020");
    let mut session = ClientSession::connect(view_camera_options(addr, "880020", "摄像头主控端"))
        .expect("摄像头连接应成功");
    assert!(session.is_view_camera());
    assert_eq!(session.info().conn_type, ConnType::ViewCamera);
    assert_eq!(session.info().screen_width, 160);
    assert_eq!(session.info().screen_height, 120);
    assert_eq!(session.info().display_index, 0);
    assert_eq!(session.info().displays.len(), 2);
    assert_eq!(session.info().displays[0].name, "测试摄像头 1");
    let perms = session.permissions();
    assert!(perms.camera);
    assert!(perms.recording);
    assert!(!perms.keyboard_mouse, "摄像头会话不应开放键鼠控制");
    assert!(!perms.clipboard, "摄像头会话不应开放剪贴板同步");
    assert!(!perms.file_transfer, "摄像头会话不应开放文件传输");
    assert!(!perms.privacy_mode, "摄像头会话不应开放隐私屏");
    assert!(!perms.audio, "摄像头会话不应开放远程音频");
    assert!(
        state.active().is_some_and(|active| active.is_view_camera()),
        "被控端应标记为查看摄像头会话"
    );
    assert_eq!(
        backend.screen_created_count(),
        0,
        "摄像头会话不应创建屏幕采集源"
    );
    assert_eq!(backend.camera_created_count(), 1);

    // 收到摄像头画面：尺寸与摄像头一致，JPEG 合法
    let frame = match wait_for(&session, Duration::from_secs(5), |ev| {
        matches!(ev, ClientEvent::Frame(_))
    }) {
        Some(ClientEvent::Frame(frame)) => frame,
        _ => panic!("应收到摄像头画面"),
    };
    assert_eq!((frame.width, frame.height), (160, 120));
    assert_eq!(frame.codec, restdesk_protocol::VideoCodecKind::Jpeg);
    let frame_jpeg = frame.jpeg().expect("视频帧应为 JPEG");
    assert_eq!(&frame_jpeg[..2], &[0xFF, 0xD8]);
    assert_eq!(&frame_jpeg[frame_jpeg.len() - 2..], &[0xFF, 0xD9]);

    // 主控端侧拒绝发送输入，被控端也不产生输入事件
    let input_err = session
        .send_input(&InputEvent::MouseMove { x: 10, y: 10 })
        .unwrap_err();
    assert!(input_err.contains("查看摄像头"), "错误信息: {input_err}");
    sleep(Duration::from_millis(120));
    assert!(
        backend.input_events().is_empty(),
        "摄像头会话不应注入键鼠事件"
    );

    // 被控端动态权限也不能把摄像头会话切换成桌面控制权限
    assert!(state.set_active_permission(PermissionKind::KeyboardMouse, true));
    let active = state.active().expect("应有活跃摄像头会话");
    assert!(!active.permissions().keyboard_mouse);
    assert!(active.permissions().camera);

    // 切换到第二台摄像头
    session.send_display(1).unwrap();
    let display = wait_for(
        &session,
        Duration::from_secs(5),
        |ev| matches!(ev, ClientEvent::Display(info) if info.index == 1),
    );
    match display {
        Some(ClientEvent::Display(info)) => {
            assert_eq!(info.name, "测试摄像头 2");
            assert_eq!((info.width, info.height), (64, 48));
        }
        _ => panic!("应收到第二台摄像头的显示切换响应"),
    }
    let second_frame = wait_for(
        &session,
        Duration::from_secs(5),
        |ev| matches!(ev, ClientEvent::Frame(frame) if frame.width == 64 && frame.height == 48),
    );
    assert!(second_frame.is_some(), "切换后应收到第二台摄像头尺寸的画面");
    assert!(
        wait_until(Duration::from_secs(2), || backend.camera_created_count()
            >= 2),
        "切换摄像头应创建新的摄像头采集源"
    );
    assert_eq!(backend.screen_created_count(), 0);

    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 查看摄像头在未授权或无摄像头时返回明确原因() {
    // 未授权查看摄像头
    let backend = TestBackend::new(64, 48).with_camera(160, 120);
    let (mut host, state, addr) = start_test_host(&backend, "880021");
    let mut perms = Permissions::all();
    perms.set(PermissionKind::Camera, false);
    state.set_default_permissions(perms);
    let err = match ClientSession::connect(view_camera_options(addr, "880021", "无权限主控端"))
    {
        Ok(mut s) => {
            s.close();
            panic!("未授权摄像头时本应连接失败");
        }
        Err(e) => e,
    };
    assert!(matches!(
        err,
        ConnectError::Auth(AuthFail::CameraNotAllowed)
    ));
    assert!(wait_until(Duration::from_secs(3), || !state.is_busy()));
    assert_eq!(backend.camera_created_count(), 0);
    assert_eq!(backend.screen_created_count(), 0);
    host.stop();

    // 被控端没有摄像头
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880022");
    let err = match ClientSession::connect(view_camera_options(addr, "880022", "无摄像头主控端"))
    {
        Ok(mut s) => {
            s.close();
            panic!("没有摄像头时本应连接失败");
        }
        Err(e) => e,
    };
    assert!(matches!(
        err,
        ConnectError::Auth(AuthFail::CameraUnavailable)
    ));
    assert!(wait_until(Duration::from_secs(3), || !state.is_busy()));
    assert_eq!(backend.camera_created_count(), 0);
    assert_eq!(backend.screen_created_count(), 0);
    host.stop();
}

/// 构造独立文件传输连接参数。
fn file_transfer_options(
    addr: std::net::SocketAddr,
    password: &str,
    client_name: &str,
) -> ConnectOptions {
    let mut opts = ConnectOptions::new(addr, password, client_name);
    opts.conn_type = ConnType::FileTransfer;
    opts
}

#[test]
fn 文件传输连接仅开放文件权限且不采集屏幕并可上传下载() {
    let backend = TestBackend::new(64, 48);
    let recv = TempDir::new("ft-recv");
    let (mut host, state, addr) = start_test_host_with_options(
        &backend,
        "880023",
        "880023",
        "文件传输被控端",
        recv.path().to_path_buf(),
    );
    let mut session =
        ClientSession::connect(file_transfer_options(addr, "880023", "文件传输主控端"))
            .expect("文件传输连接应成功");
    assert!(session.is_file_transfer());
    assert_eq!(session.info().conn_type, ConnType::FileTransfer);
    assert!(
        session.info().displays.is_empty(),
        "文件传输会话不枚举显示器"
    );
    let perms = session.permissions();
    assert!(perms.file_transfer);
    assert!(!perms.keyboard_mouse, "文件传输会话不应开放键鼠控制");
    assert!(!perms.clipboard, "文件传输会话不应开放剪贴板同步");
    assert!(!perms.privacy_mode, "文件传输会话不应开放隐私屏");
    assert!(!perms.audio, "文件传输会话不应开放远程音频");
    assert!(!perms.recording, "文件传输会话不应开放会话录制");
    assert!(!perms.camera, "文件传输会话不应开放查看摄像头");
    assert!(
        state
            .active()
            .is_some_and(|active| active.is_file_transfer()),
        "被控端应标记为独立文件传输会话"
    );
    assert_eq!(
        backend.screen_created_count(),
        0,
        "文件传输会话不应创建屏幕采集源"
    );
    assert_eq!(backend.camera_created_count(), 0);

    // 文件传输会话不推流
    assert!(
        wait_for(&session, Duration::from_millis(250), |ev| matches!(
            ev,
            ClientEvent::Frame(_)
        ))
        .is_none(),
        "文件传输会话不应收到视频帧"
    );

    // 主控端侧拒绝输入与剪贴板，被控端也不注入键鼠
    let input_err = session
        .send_input(&InputEvent::MouseMove { x: 10, y: 10 })
        .unwrap_err();
    assert!(input_err.contains("文件传输"), "错误信息: {input_err}");
    let clip_err = session.send_clipboard("hidden").unwrap_err();
    assert!(clip_err.contains("文件传输"), "错误信息: {clip_err}");
    sleep(Duration::from_millis(120));
    assert!(
        backend.input_events().is_empty(),
        "文件传输会话不应注入键鼠事件"
    );

    // 目录浏览、上传与按路径下载均可正常工作
    let base = recv.path().to_string_lossy().to_string();
    let resp = session.list_remote_dir(&base).expect("列目录应成功");
    assert_eq!(resp.path, base);
    let dest = recv.path().join("上传目录");
    std::fs::create_dir(&dest).unwrap();
    let local = TempDir::new("ft-src");
    let src = local.path().join("资料.txt");
    std::fs::write(&src, b"file transfer session").unwrap();
    session
        .send_files_to(&[src], &dest.to_string_lossy(), false)
        .expect("提交上传应成功");
    let expected = dest.join("资料.txt");
    assert!(
        wait_until(Duration::from_secs(5), || expected.is_file()),
        "文件应上传到指定目录"
    );
    assert_eq!(std::fs::read(&expected).unwrap(), b"file transfer session");

    let save = TempDir::new("ft-dl");
    let id = session
        .pull_remote_file(
            0,
            0,
            Some(expected.to_string_lossy().to_string()),
            save.path(),
            false,
        )
        .unwrap();
    let u = match wait_for(
        &session,
        Duration::from_secs(10),
        |ev| matches!(ev, ClientEvent::FileTransfer(u) if u.id == id && u.finished),
    ) {
        Some(ClientEvent::FileTransfer(u)) => u,
        other => panic!("应收到下载完成事件: {other:?}"),
    };
    assert!(u.ok, "{u:?}");
    let local_path = u.local_path.clone().expect("下载成功应带本地路径");
    assert_eq!(
        std::fs::read(&local_path).unwrap(),
        b"file transfer session"
    );

    // 被控端可实时收回文件传输权限，但不能借此开启其它会话权限
    assert!(state.set_active_permission(PermissionKind::FileTransfer, false));
    assert!(session.list_remote_dir(&base).is_err());
    assert!(state.set_active_permission(PermissionKind::KeyboardMouse, true));
    let active = state.active().expect("应有活跃文件传输会话");
    assert!(!active.permissions().file_transfer);
    assert!(
        !active.permissions().keyboard_mouse,
        "文件传输会话不应被开启键鼠权限"
    );
    assert!(state.set_active_permission(PermissionKind::FileTransfer, true));
    assert!(session.list_remote_dir(&base).is_ok());

    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 文件传输连接在未授权时返回明确原因() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880024");
    let mut perms = Permissions::all();
    perms.set(PermissionKind::FileTransfer, false);
    state.set_default_permissions(perms);
    let err = match ClientSession::connect(file_transfer_options(addr, "880024", "无权限主控端"))
    {
        Ok(mut s) => {
            s.close();
            panic!("未授权文件传输时本应连接失败");
        }
        Err(e) => e,
    };
    assert!(matches!(
        err,
        ConnectError::Auth(AuthFail::FileTransferNotAllowed)
    ));
    assert!(wait_until(Duration::from_secs(3), || !state.is_busy()));
    assert_eq!(backend.screen_created_count(), 0);
    assert_eq!(backend.camera_created_count(), 0);
    host.stop();
}

/// 真实终端 shell 测试串行锁：与平台层终端测试一致，避免并行拉起多个 ConPTY/PowerShell
/// 时系统负载过高导致命令回显在超时前未能到达。
fn terminal_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 周期性向真实 shell 重发 `echo <marker>` 并收集输出，直到收到回显标记或超时。
///
/// Windows ConPTY/PowerShell 启动时会发出光标位置查询（ESC[6n），需像终端模拟器一样
/// 回复光标位置报告（ESC[1;1R），否则在部分 Windows 版本上 shell 会一直等待而无法处理
/// 后续输入；初始化阶段可能清空早期输入，因此从开始就按固定间隔重发命令，直到 shell
/// 就绪并完成回显。不能等收到新输出后才发命令：重连场景下既有输出已被重放消费完，
/// 新 shell 提示符也在重放缓存里，等待新输出会互相等待直到超时。
fn wait_for_shell_echo(
    session: &ClientSession,
    terminal_id: i32,
    marker: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    let command = format!("echo {marker}\r\n");
    let mut collected = Vec::new();
    let mut last_sent: Option<Instant> = None;
    let mut answered_dsr = 0usize;
    loop {
        loop {
            match session.events().try_recv() {
                Ok(ClientEvent::Terminal(TerminalResponseMsg::Data(data))) => {
                    assert_eq!(data.terminal_id, terminal_id);
                    assert!(!data.compressed, "主控端读线程应完成解压");
                    collected.extend_from_slice(&data.data);
                    let dsr_count = collected
                        .windows(4)
                        .filter(|window| *window == b"\x1b[6n")
                        .count();
                    while answered_dsr < dsr_count {
                        if session
                            .send_terminal_data(terminal_id, b"\x1b[1;1R")
                            .is_err()
                        {
                            return String::from_utf8_lossy(&collected).into_owned();
                        }
                        answered_dsr += 1;
                    }
                    if String::from_utf8_lossy(&collected).contains(marker) {
                        return String::from_utf8_lossy(&collected).into_owned();
                    }
                }
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    return String::from_utf8_lossy(&collected).into_owned();
                }
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return String::from_utf8_lossy(&collected).into_owned();
        }
        if last_sent.is_none_or(|sent| now.duration_since(sent) >= Duration::from_millis(200)) {
            if session
                .send_terminal_data(terminal_id, command.as_bytes())
                .is_err()
            {
                return String::from_utf8_lossy(&collected).into_owned();
            }
            last_sent = Some(now);
        }
        sleep(Duration::from_millis(10));
    }
}

/// 构造远程终端连接参数。
fn terminal_options(
    addr: std::net::SocketAddr,
    password: &str,
    client_name: &str,
) -> ConnectOptions {
    let mut opts = ConnectOptions::new(addr, password, client_name);
    opts.conn_type = ConnType::Terminal;
    opts
}

#[test]
fn 远程终端连接仅开放终端权限并可交互与收回权限() {
    let _guard = terminal_test_guard();
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880026");
    let mut session = ClientSession::connect(terminal_options(addr, "880026", "终端主控端"))
        .expect("远程终端连接应成功");
    assert!(session.is_terminal());
    assert_eq!(session.info().conn_type, ConnType::Terminal);
    assert!(session.info().displays.is_empty(), "终端会话不枚举显示器");
    let perms = session.permissions();
    assert!(perms.terminal);
    assert!(!perms.keyboard_mouse, "终端会话不应开放键鼠控制");
    assert!(!perms.clipboard, "终端会话不应开放剪贴板同步");
    assert!(!perms.file_transfer, "终端会话不应开放文件传输");
    assert!(!perms.privacy_mode, "终端会话不应开放隐私屏");
    assert!(!perms.audio, "终端会话不应开放远程音频");
    assert!(!perms.recording, "终端会话不应开放会话录制");
    assert!(!perms.camera, "终端会话不应开放查看摄像头");
    assert!(
        state.active().is_some_and(|active| active.is_terminal()),
        "被控端应标记为远程终端会话"
    );
    assert_eq!(
        backend.screen_created_count(),
        0,
        "终端会话不应创建屏幕采集源"
    );
    assert_eq!(backend.camera_created_count(), 0);

    // 不推流、不接受普通键鼠与剪贴板
    assert!(
        wait_for(&session, Duration::from_millis(200), |ev| matches!(
            ev,
            ClientEvent::Frame(_)
        ))
        .is_none(),
        "终端会话不应收到视频帧"
    );
    let input_err = session
        .send_input(&InputEvent::MouseMove { x: 10, y: 10 })
        .unwrap_err();
    assert!(input_err.contains("远程终端"), "错误信息: {input_err}");
    let clip_err = session.send_clipboard("hidden").unwrap_err();
    assert!(clip_err.contains("远程终端"), "错误信息: {clip_err}");
    assert!(
        backend.input_events().is_empty(),
        "终端会话不应注入键鼠事件"
    );

    // 打开真实本地 shell，发送命令并收到回显输出
    session
        .send_terminal_open(0, 24, 80)
        .expect("发送打开终端请求应成功");
    let opened = match wait_for(&session, Duration::from_secs(8), |ev| {
        matches!(
            ev,
            ClientEvent::Terminal(TerminalResponseMsg::Opened(o)) if o.success
        )
    }) {
        Some(ClientEvent::Terminal(TerminalResponseMsg::Opened(opened))) => opened,
        other => panic!("应收到 TerminalOpened: {other:?}"),
    };
    let terminal_id = opened.terminal_id;
    assert!(terminal_id > 0, "被控端应分配终端编号");
    assert!(opened.pid > 0, "被控端应返回 shell 进程号");

    // PowerShell/PSReadLine 启动阶段会先输出光标位置查询并可能清空此时写入的输入；
    // 周期重发命令直到收到回显，避免 CI 冷启动较慢或高负载时单次发送被丢弃。
    let marker = "RESTDESK_TERMINAL_E2E_8842";
    let text = wait_for_shell_echo(&session, terminal_id, marker, Duration::from_secs(45));
    assert!(
        text.contains(marker),
        "终端输出中未找到回显标记，已收到: {text:?}"
    );

    // 调整窗口尺寸并关闭终端
    session
        .send_terminal_resize(terminal_id, 30, 100)
        .expect("发送调整尺寸请求应成功");
    session
        .send_terminal_close(terminal_id)
        .expect("发送关闭终端请求应成功");
    let closed = wait_for(&session, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            ClientEvent::Terminal(TerminalResponseMsg::Closed(c)) if c.terminal_id == terminal_id
        )
    });
    assert!(closed.is_some(), "应收到终端关闭响应");

    // 被控端可实时收回远程终端权限，收回后拒绝新的终端操作并清理会话
    session
        .send_terminal_open(0, 24, 80)
        .expect("再次打开终端请求应成功");
    let second = match wait_for(&session, Duration::from_secs(8), |ev| {
        matches!(
            ev,
            ClientEvent::Terminal(TerminalResponseMsg::Opened(o)) if o.success
        )
    }) {
        Some(ClientEvent::Terminal(TerminalResponseMsg::Opened(opened))) => opened,
        other => panic!("应收到第二次 TerminalOpened: {other:?}"),
    };
    assert!(state.set_active_permission(PermissionKind::Terminal, false));
    let mut saw_permission_revoked = false;
    let mut saw_terminal_revoked = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_permission_revoked && saw_terminal_revoked) {
        match wait_for(&session, Duration::from_millis(200), |ev| {
            matches!(
                ev,
                ClientEvent::PermissionsChanged(p) if !p.terminal
            ) || matches!(
                ev,
                ClientEvent::Terminal(TerminalResponseMsg::Error(e))
                    if e.terminal_id == second.terminal_id
            )
        }) {
            Some(ClientEvent::PermissionsChanged(p)) => {
                assert!(!p.terminal);
                saw_permission_revoked = true;
            }
            Some(ClientEvent::Terminal(TerminalResponseMsg::Error(e))) => {
                assert!(e.message.contains("终端"), "错误信息: {}", e.message);
                saw_terminal_revoked = true;
            }
            _ => {}
        }
    }
    assert!(saw_permission_revoked, "主控端应实时收到终端权限收回");
    assert!(
        saw_terminal_revoked,
        "不发送任何终端操作，被控端也应主动推送终端错误并销毁终端服务"
    );
    session
        .send_terminal_data(second.terminal_id, b"echo nope\r\n")
        .expect("发送输入帧应成功");
    let denied = wait_for(&session, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            ClientEvent::Terminal(TerminalResponseMsg::Error(e))
                if e.terminal_id == second.terminal_id
        )
    });
    match denied {
        Some(ClientEvent::Terminal(TerminalResponseMsg::Error(e))) => {
            assert!(e.message.contains("终端"), "错误信息: {}", e.message);
        }
        other => panic!("应收到终端权限已关闭的错误响应: {other:?}"),
    }
    // 终端会话不能借机开启其他权限
    assert!(state.set_active_permission(PermissionKind::KeyboardMouse, true));
    let active = state.active().expect("应有活跃终端会话");
    assert!(!active.permissions().terminal);
    assert!(
        !active.permissions().keyboard_mouse,
        "终端会话不应被开启键鼠权限"
    );

    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 远程终端连接在未授权时返回明确原因() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880027");
    let mut perms = Permissions::all();
    perms.set(PermissionKind::Terminal, false);
    state.set_default_permissions(perms);
    let err = match ClientSession::connect(terminal_options(addr, "880027", "无权限主控端")) {
        Ok(mut s) => {
            s.close();
            panic!("未授权远程终端时本应连接失败");
        }
        Err(e) => e,
    };
    assert!(matches!(
        err,
        ConnectError::Auth(AuthFail::TerminalNotAllowed)
    ));
    assert!(wait_until(Duration::from_secs(3), || !state.is_busy()));
    assert_eq!(backend.screen_created_count(), 0);
    assert_eq!(backend.camera_created_count(), 0);
    host.stop();
}

#[test]
fn 远端光标位置与形状按变化增量同步() {
    let backend = TestBackend::new(64, 48).with_cursor(TestBackend::synthetic_cursor(32, 24, true));
    let initial_shape = backend
        .cursor_snapshot()
        .and_then(|snap| snap.shape)
        .expect("测试后端应带合成光标形状");
    let initial_id = initial_shape.content_id();
    let (mut host, state, addr) = start_test_host(&backend, "880025");
    let mut session = ClientSession::connect(ConnectOptions::new(addr, "880025", "光标测试主控端"))
        .expect("连接被控端失败");

    // 首次同步：发送一次当前位置与一次完整形状，之后位置/形状不变时不重复发送
    let mut events = collect_events_until(&session, Duration::from_secs(3), |events| {
        let has_pos = events
            .iter()
            .any(|ev| matches!(ev, ClientEvent::CursorPosition { .. }));
        let has_shape = events
            .iter()
            .any(|ev| matches!(ev, ClientEvent::CursorData(_)));
        has_pos && has_shape
    });
    events.extend(collect_events_for(&session, Duration::from_millis(150)));
    let positions: Vec<_> = events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::CursorPosition { x, y, visible } => Some((*x, *y, *visible)),
            _ => None,
        })
        .collect();
    let shapes: Vec<CursorDataMsg> = events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::CursorData(msg) => Some(msg.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(positions, vec![(32, 24, true)], "光标位置应只发送一次");
    assert_eq!(shapes.len(), 1, "光标形状应只发送一次");
    assert_eq!(shapes[0].id, initial_id);
    assert_eq!((shapes[0].width, shapes[0].height), (2, 2));
    assert_eq!((shapes[0].hot_x, shapes[0].hot_y), (0, 0));
    assert_eq!(shapes[0].rgba, initial_shape.rgba);
    assert!(shapes[0].is_valid());

    // 仅位置变化（包含负坐标，覆盖多显示器虚拟桌面左侧）：只发位置，不重发形状
    backend.set_cursor_snapshot(Some(TestBackend::synthetic_cursor(-12, 500, true)));
    let mut events = collect_events_until(&session, Duration::from_secs(3), |events| {
        events
            .iter()
            .any(|ev| matches!(ev, ClientEvent::CursorPosition { .. }))
    });
    events.extend(collect_events_for(&session, Duration::from_millis(150)));
    let positions: Vec<_> = events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::CursorPosition { x, y, visible } => Some((*x, *y, *visible)),
            _ => None,
        })
        .collect();
    assert_eq!(positions, vec![(-12, 500, true)], "应收到新的绝对坐标");
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, ClientEvent::CursorData(_))),
        "形状未变化不应重复发送 CursorData"
    );

    // 隐藏光标：visible=false，不发送形状
    backend.set_cursor_snapshot(Some(TestBackend::synthetic_cursor(40, 30, false)));
    let mut events = collect_events_until(&session, Duration::from_secs(3), |events| {
        events
            .iter()
            .any(|ev| matches!(ev, ClientEvent::CursorPosition { .. }))
    });
    events.extend(collect_events_for(&session, Duration::from_millis(150)));
    let positions: Vec<_> = events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::CursorPosition { x, y, visible } => Some((*x, *y, *visible)),
            _ => None,
        })
        .collect();
    assert_eq!(positions, vec![(40, 30, false)], "隐藏状态应随位置一起下发");
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, ClientEvent::CursorData(_))),
        "隐藏光标不携带形状"
    );

    // 形状变化：发送新形状与新的可见状态，不改用旧 id
    let changed = CursorSnapshot {
        x: 40,
        y: 30,
        visible: true,
        shape: Some(CursorShape {
            width: 1,
            height: 1,
            hot_x: 1,
            hot_y: 1,
            rgba: vec![10, 20, 30, 255],
        }),
    };
    let changed_id = changed.shape.as_ref().unwrap().content_id();
    backend.set_cursor_snapshot(Some(changed));
    let mut events = collect_events_until(&session, Duration::from_secs(3), |events| {
        let has_pos = events
            .iter()
            .any(|ev| matches!(ev, ClientEvent::CursorPosition { .. }));
        let has_shape = events
            .iter()
            .any(|ev| matches!(ev, ClientEvent::CursorData(_)));
        has_pos && has_shape
    });
    events.extend(collect_events_for(&session, Duration::from_millis(150)));
    let positions: Vec<_> = events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::CursorPosition { x, y, visible } => Some((*x, *y, *visible)),
            _ => None,
        })
        .collect();
    let shapes: Vec<CursorDataMsg> = events
        .iter()
        .filter_map(|ev| match ev {
            ClientEvent::CursorData(msg) => Some(msg.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(positions, vec![(40, 30, true)], "恢复可见应下发位置");
    assert_eq!(shapes.len(), 1, "形状变化应只发送一次新形状");
    assert_eq!(shapes[0].id, changed_id);
    assert_ne!(shapes[0].id, initial_id);
    assert_eq!((shapes[0].width, shapes[0].height), (1, 1));
    assert_eq!(shapes[0].rgba, vec![10, 20, 30, 255]);

    // 位置与形状均稳定：不再产生任何光标帧
    let events = collect_events_for(&session, Duration::from_millis(150));
    assert!(
        !events.iter().any(|ev| matches!(
            ev,
            ClientEvent::CursorPosition { .. } | ClientEvent::CursorData(_)
        )),
        "稳定状态不应重复发送光标帧"
    );

    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 跟随远端光标与窗口焦点在跨显示器时下发切换通知() {
    let backend = TestBackend::new(64, 48).with_cursor(TestBackend::synthetic_cursor(32, 24, true));
    let (mut host, state, addr) = start_test_host(&backend, "880027");
    let mut session = ClientSession::connect(ConnectOptions::new(addr, "880027", "跟随测试主控端"))
        .expect("连接被控端失败");
    let _ = collect_events_for(&session, Duration::from_millis(150));
    let follow_targets = |events: &[ClientEvent]| -> Vec<u32> {
        events
            .iter()
            .filter_map(|ev| match ev {
                ClientEvent::FollowCurrentDisplay(display) => Some(*display),
                _ => None,
            })
            .collect()
    };

    // 开启“跟随远端光标”：先通知当前光标所在显示器（0 号），重复位置不重复通知
    session
        .send_follow_remote_cursor(true)
        .expect("发送跟随远端光标选项失败");
    let events = collect_events_for(&session, Duration::from_millis(250));
    assert_eq!(follow_targets(&events), vec![0]);
    backend.set_cursor_snapshot(Some(TestBackend::synthetic_cursor(10, 10, true)));
    let events = collect_events_for(&session, Duration::from_millis(200));
    assert!(
        follow_targets(&events).is_empty(),
        "光标仍在同一显示器时不应重复通知"
    );

    // 光标跨到 1 号显示器（x >= 64）：下发切换通知；继续在 1 号内移动不重复通知
    backend.set_cursor_snapshot(Some(TestBackend::synthetic_cursor(120, 40, true)));
    let events = collect_events_for(&session, Duration::from_millis(250));
    assert_eq!(follow_targets(&events), vec![1]);
    backend.set_cursor_snapshot(Some(TestBackend::synthetic_cursor(150, 80, true)));
    let events = collect_events_for(&session, Duration::from_millis(200));
    assert!(follow_targets(&events).is_empty());

    // 关闭“跟随远端光标”后光标回 0 号显示器不再通知
    session
        .send_follow_remote_cursor(false)
        .expect("关闭跟随远端光标失败");
    let _ = collect_events_for(&session, Duration::from_millis(150));
    backend.set_cursor_snapshot(Some(TestBackend::synthetic_cursor(20, 20, true)));
    let events = collect_events_for(&session, Duration::from_millis(200));
    assert!(
        follow_targets(&events).is_empty(),
        "关闭后不应再下发光标跟随通知"
    );

    // 开启“跟随远端窗口焦点”：前台窗口中心在 1 号显示器时通知切换，移到 0 号后再次通知
    backend.set_focused_window_center(Some((120, 40)));
    session
        .send_follow_remote_window(true)
        .expect("发送跟随远端窗口选项失败");
    let events = collect_events_for(&session, Duration::from_millis(250));
    assert_eq!(follow_targets(&events), vec![1]);
    backend.set_focused_window_center(Some((10, 10)));
    let events = collect_events_for(&session, Duration::from_millis(250));
    assert_eq!(follow_targets(&events), vec![0]);

    // 关闭后窗口焦点再次变化不再通知
    session
        .send_follow_remote_window(false)
        .expect("关闭跟随远端窗口失败");
    let _ = collect_events_for(&session, Duration::from_millis(150));
    backend.set_focused_window_center(Some((120, 40)));
    let events = collect_events_for(&session, Duration::from_millis(200));
    assert!(follow_targets(&events).is_empty());

    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 延迟探针回传画质状态含目标码率() {
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880106");
    let mut session = ClientSession::connect(ConnectOptions::new(addr, "880106", "画质监测主控端"))
        .expect("连接被控端失败");
    let ev = wait_for(&session, Duration::from_secs(5), |ev| {
        matches!(ev, ClientEvent::QualityStatus { .. })
    })
    .expect("应在收到被控端 TestDelay 探针后上报画质状态");
    match ev {
        ClientEvent::QualityStatus {
            delay_ms,
            target_bitrate,
        } => {
            assert!(delay_ms < 10_000, "延迟应处于合理范围，实际 {delay_ms}ms");
            assert!(
                target_bitrate > 0,
                "目标码率应大于 0，实际 {target_bitrate}"
            );
        }
        _ => unreachable!(),
    }
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 文件传输与摄像头会话不发送远端光标帧() {
    // 独立文件传输会话：被控端不启动光标线程
    let backend = TestBackend::new(64, 48).with_cursor(TestBackend::synthetic_cursor(10, 10, true));
    let recv = TempDir::new("cursor-no-ft");
    let (mut host, state, addr) = start_test_host_with_options(
        &backend,
        "880026",
        "880026",
        "无光标文件传输被控端",
        recv.path().to_path_buf(),
    );
    let mut session = ClientSession::connect(file_transfer_options(addr, "880026", "文件主控端"))
        .expect("文件传输连接应成功");
    let events = collect_events_for(&session, Duration::from_millis(250));
    assert!(
        !events.iter().any(|ev| matches!(
            ev,
            ClientEvent::CursorPosition { .. } | ClientEvent::CursorData(_)
        )),
        "文件传输会话不应发送远端光标帧"
    );
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();

    // 摄像头会话：同样不启动光标线程
    let camera_backend = TestBackend::new(64, 48)
        .with_camera(32, 24)
        .with_cursor(TestBackend::synthetic_cursor(12, 12, true));
    let (mut host, state, addr) = start_test_host(&camera_backend, "880027");
    let mut opts = ConnectOptions::new(addr, "880027", "摄像头主控端");
    opts.conn_type = ConnType::ViewCamera;
    let mut session = ClientSession::connect(opts).expect("摄像头连接应成功");
    let events = collect_events_for(&session, Duration::from_millis(250));
    assert!(
        !events.iter().any(|ev| matches!(
            ev,
            ClientEvent::CursorPosition { .. } | ClientEvent::CursorData(_)
        )),
        "摄像头会话不应发送远端光标帧"
    );
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 被控端长期身份可持久化且主控端按设备码固定指纹() {
    let loopback = |svc: &HostService| {
        std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            svc.local_addr().port(),
        )
    };
    let secret_a = "11".repeat(32);
    let secret_b = "22".repeat(32);

    // 使用固定身份种子启动被控端：每次连接 Challenge 中的长期公钥应一致
    let mut cfg = HostConfig::new("123456789", "IDENTITY-HOST", 0);
    cfg.identity_secret_hex = secret_a.clone();
    cfg.password = "880012".into();
    let mut svc = HostService::start(cfg, Arc::new(TestBackend::new(64, 48))).unwrap();
    let addr = loopback(&svc);
    let host_pub = svc.state().host_identity_public_hex();
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "固定端")).unwrap();
    assert_eq!(session.host_identity_pub(), host_pub);
    assert!(session.host_identity_fingerprint().is_some());
    assert!(session.is_encrypted(), "默认应使用前向保密加密会话");
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !svc
        .state()
        .is_busy()));
    svc.stop();

    // 相同种子重启后身份公钥保持不变，固定指纹的主控端可以继续连接
    let mut cfg = HostConfig::new("123456789", "IDENTITY-HOST", 0);
    cfg.identity_secret_hex = secret_a;
    cfg.password = "880012".into();
    let mut svc = HostService::start(cfg, Arc::new(TestBackend::new(64, 48))).unwrap();
    let addr = loopback(&svc);
    assert_eq!(svc.state().host_identity_public_hex(), host_pub);
    let pinned: HashMap<String, String> = [("123456789".to_string(), host_pub.clone())].into();
    let mut session = ClientSession::connect(
        ConnectOptions::new(addr, "880012", "固定端").with_pinned_host_identities(pinned.clone()),
    )
    .expect("身份公钥与固定值一致时应允许连接");
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !svc
        .state()
        .is_busy()));
    svc.stop();

    // 更换身份（例如被伪装或重装）后，同一设备码的固定指纹不匹配必须拒绝连接
    let mut cfg = HostConfig::new("123456789", "IDENTITY-HOST", 0);
    cfg.identity_secret_hex = secret_b;
    cfg.password = "880012".into();
    let mut svc = HostService::start(cfg, Arc::new(TestBackend::new(64, 48))).unwrap();
    let addr = loopback(&svc);
    let err = match ClientSession::connect(
        ConnectOptions::new(addr, "880012", "固定端").with_pinned_host_identities(pinned),
    ) {
        Ok(_) => panic!("身份公钥变化必须拒绝连接"),
        Err(err) => err,
    };
    assert!(
        matches!(&err, ConnectError::Protocol(msg) if msg.contains("身份") && msg.contains("拒绝")),
        "应返回身份不匹配错误，实际: {err:?}"
    );
    svc.stop();
    // 未固定该设备的主控端仍可按 TOFU 接受新身份，并取得其公钥用于下次固定
    let backend = TestBackend::new(64, 48);
    let mut cfg = HostConfig::new("123456789", "IDENTITY-HOST", 0);
    cfg.identity_secret_hex = "33".repeat(32);
    cfg.password = "880012".into();
    let mut svc = HostService::start(cfg, Arc::new(backend)).unwrap();
    let addr = loopback(&svc);
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "首次端")).unwrap();
    assert_ne!(session.host_identity_pub(), host_pub);
    session.close();
    svc.stop();
}

#[test]
fn 视频编解码协商优先首选共同格式并收到解码rgb帧() {
    use restdesk_platform::{
        VideoCodec, supported_video_decode_codecs, supported_video_encode_codecs,
    };
    let dec = supported_video_decode_codecs();
    let enc = supported_video_encode_codecs();
    let expected_platform = [
        VideoCodec::Hevc,
        VideoCodec::H264,
        VideoCodec::Av1,
        VideoCodec::Vp9,
        VideoCodec::Vp8,
    ]
    .into_iter()
    .find(|c| dec.contains(c) && enc.contains(c));
    let expected = match expected_platform {
        Some(VideoCodec::H264) => restdesk_protocol::VideoCodecKind::H264,
        Some(VideoCodec::Hevc) => restdesk_protocol::VideoCodecKind::Hevc,
        Some(VideoCodec::Av1) => restdesk_protocol::VideoCodecKind::Av1,
        Some(VideoCodec::Vp9) => restdesk_protocol::VideoCodecKind::Vp9,
        Some(VideoCodec::Vp8) => restdesk_protocol::VideoCodecKind::Vp8,
        _ => panic!("软件 VP8/VP9/AV1 编解码始终可用，不应没有共同格式"),
    };

    let backend = TestBackend::new(320, 240);
    let (mut host, state, addr) = start_test_host(&backend, "880012");
    let mut session = ClientSession::connect(
        ConnectOptions::new(addr, "880012", "多格式主控端").with_video_codecs(true),
    )
    .expect("视频编码协商连接应成功");
    assert_eq!(
        session.video_codec(),
        expected,
        "双方共有格式时应协商为主控端列出的第一个支持格式"
    );

    let frame = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::Frame(frame) if frame.codec == expected && frame.rgb.is_some()),
    );
    let Some(ClientEvent::Frame(frame)) = frame else {
        panic!(
            "应收到主控端解码后的 RGB 画面，协商编码={:?}，已收帧统计={}",
            session.video_codec(),
            state
                .active()
                .map_or(0, |a| a.frames.load(Ordering::Relaxed))
        );
    };
    assert_eq!(frame.codec, expected);
    assert_eq!((frame.width, frame.height), (320, 240));
    assert!(frame.jpeg().is_none());
    let rgb = frame.rgb.expect("非 JPEG 编码帧应带主控端解码出的 RGB");
    assert_eq!(rgb.len(), 320 * 240 * 3);
    assert!(frame.data.len() > 4, "原始压缩码流应非空");
    // 颜色不应全黑/全白（测试源是渐变色合成画面）
    assert!(rgb.iter().any(|&v| v > 30 && v < 230));
    session.close();
    host.stop();
}

#[test]
fn 关闭视频编码协商时始终回退jpeg() {
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "回退主控端")).unwrap();
    assert_eq!(
        session.video_codec(),
        restdesk_protocol::VideoCodecKind::Jpeg
    );
    let frame = wait_for(&session, Duration::from_secs(5), |ev| {
        matches!(ev, ClientEvent::Frame(_))
    });
    match frame {
        Some(ClientEvent::Frame(frame)) => {
            assert_eq!(frame.codec, restdesk_protocol::VideoCodecKind::Jpeg);
            assert!(frame.jpeg().is_some());
            assert!(frame.rgb.is_none());
        }
        _ => panic!("关闭视频编码协商后应收到 JPEG 画面"),
    }
    session.close();
    host.stop();
}

#[test]
fn 关闭硬件编解码时协商软件编码并收到解码帧() {
    use restdesk_platform::{
        VideoCodec, supported_video_decode_codecs, supported_video_encode_codecs,
    };
    let dec = supported_video_decode_codecs();
    let enc = supported_video_encode_codecs();
    let expected = [VideoCodec::Av1, VideoCodec::Vp9, VideoCodec::Vp8]
        .into_iter()
        .find(|c| dec.contains(c) && enc.contains(c))
        .expect("软件视频编解码应可用");
    let expected = match expected {
        VideoCodec::Av1 => restdesk_protocol::VideoCodecKind::Av1,
        VideoCodec::Vp9 => restdesk_protocol::VideoCodecKind::Vp9,
        VideoCodec::Vp8 => restdesk_protocol::VideoCodecKind::Vp8,
        other => panic!("关闭硬件编解码后不应协商硬件格式: {}", other.name()),
    };
    let backend = TestBackend::new(96, 64);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session = ClientSession::connect(
        ConnectOptions::new(addr, "880012", "软件编码主控端")
            .with_video_codecs(true)
            .with_hardware_codec(false),
    )
    .expect("关闭硬件编解码后的连接应成功");
    assert_eq!(
        session.video_codec(),
        expected,
        "关闭硬件后应按软件顺序 AV1 > VP9 > VP8 协商"
    );
    let frame = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::Frame(frame) if frame.codec == expected && frame.rgb.is_some()),
    );
    match frame {
        Some(ClientEvent::Frame(frame)) => {
            assert_eq!(frame.codec, expected);
            assert!(frame.jpeg().is_none());
            let rgb = frame.rgb.expect("软件解码帧应带 RGB");
            assert_eq!(rgb.len(), 96 * 64 * 3);
            assert!(rgb.iter().any(|&v| v > 20));
        }
        _ => panic!("关闭硬件编解码后应收到软件编码解码帧"),
    }
    session.close();
    host.stop();
}

#[test]
fn 指定视频编解码器偏好时优先选择该格式() {
    let backend = TestBackend::new(96, 64);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session = ClientSession::connect(
        ConnectOptions::new(addr, "880012", "偏好主控端")
            .with_video_codecs(true)
            .with_video_codec_preference(restdesk_protocol::VideoCodecPreference::Vp8),
    )
    .expect("指定偏好编码连接应成功");
    assert_eq!(
        session.video_codec(),
        restdesk_protocol::VideoCodecKind::Vp8,
        "指定 VP8 偏好后应协商 VP8"
    );
    let frame = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::Frame(frame) if frame.codec == restdesk_protocol::VideoCodecKind::Vp8),
    );
    match frame {
        Some(ClientEvent::Frame(frame)) => {
            assert_eq!(frame.codec, restdesk_protocol::VideoCodecKind::Vp8);
            assert!(frame.rgb.is_some(), "VP8 帧应已解码为 RGB");
        }
        _ => panic!("指定 VP8 偏好后应收到 VP8 解码帧"),
    }
    session.close();
    host.stop();
}

#[test]
fn 会话内切换视频编解码器无需重连并收到新编码解码帧() {
    use restdesk_protocol::{VideoCodecKind, VideoCodecPreference};
    let backend = TestBackend::new(96, 64);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session = ClientSession::connect(
        ConnectOptions::new(addr, "880012", "会话内切换主控端")
            .with_video_codecs(true)
            .with_video_codec_preference(VideoCodecPreference::Vp8),
    )
    .expect("指定 VP8 偏好连接应成功");
    assert_eq!(session.video_codec(), VideoCodecKind::Vp8);
    assert_eq!(session.video_codec_preference(), VideoCodecPreference::Vp8);
    let first = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::Frame(frame) if frame.codec == VideoCodecKind::Vp8 && frame.rgb.is_some()),
    );
    assert!(matches!(first, Some(ClientEvent::Frame(_))));

    // 同一连接内切换为 VP9：不重连、不重新认证，被控端重建编码器后继续推流
    session
        .send_video_codec_preference(VideoCodecPreference::Vp9)
        .expect("会话内发送编解码器偏好应成功");
    assert_eq!(session.video_codec_preference(), VideoCodecPreference::Vp9);
    let changed = wait_for(&session, Duration::from_secs(15), |ev| {
        matches!(ev, ClientEvent::VideoCodecChanged(VideoCodecKind::Vp9))
    });
    assert!(
        matches!(
            changed,
            Some(ClientEvent::VideoCodecChanged(VideoCodecKind::Vp9))
        ),
        "应收到切换为 VP9 的编码变更通知"
    );
    let frame = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::Frame(frame) if frame.codec == VideoCodecKind::Vp9 && frame.rgb.is_some()),
    );
    match frame {
        Some(ClientEvent::Frame(frame)) => {
            assert_eq!(frame.codec, VideoCodecKind::Vp9);
            assert!(frame.jpeg().is_none());
            let rgb = frame.rgb.expect("切换后的 VP9 帧应带主控端解码出的 RGB");
            assert_eq!(rgb.len(), 96 * 64 * 3);
            assert!(rgb.iter().any(|&v| v > 20));
        }
        _ => panic!("会话内切换为 VP9 后应收到 VP9 解码帧"),
    }
    assert_eq!(session.video_codec(), VideoCodecKind::Vp9);

    session.close();
    host.stop();

    // 未启用编解码协商的会话拒绝会话内切换请求
    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session = ClientSession::connect(ConnectOptions::new(addr, "880012", "JPEG 主控端"))
        .expect("关闭编解码协商连接应成功");
    assert!(!session.video_codecs_enabled());
    assert!(
        session
            .send_video_codec_preference(VideoCodecPreference::Vp8)
            .is_err()
    );
    session.close();
    host.stop();
}

#[test]
fn 真彩色4_4_4连接协商与会话内切换回填帧色度() {
    use restdesk_protocol::{VideoCodecKind, VideoCodecPreference};
    let backend = TestBackend::new(96, 64);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session = ClientSession::connect(
        ConnectOptions::new(addr, "880012", "真彩色主控端")
            .with_video_codecs(true)
            .with_video_codec_preference(VideoCodecPreference::Vp9)
            .with_i444(true),
    )
    .expect("请求 4:4:4 真彩色连接应成功");
    assert!(session.prefer_i444());

    let first = wait_for(&session, Duration::from_secs(15), |ev| {
        matches!(
            ev,
            ClientEvent::Frame(frame)
                if frame.codec == VideoCodecKind::Vp9 && frame.rgb.is_some() && frame.chroma_444
        )
    });
    match first {
        Some(ClientEvent::Frame(frame)) => {
            assert_eq!(frame.codec, VideoCodecKind::Vp9);
            assert!(frame.chroma_444, "4:4:4 连接的首帧应标记为真彩色");
            assert_eq!(frame.rgb.as_ref().map(Vec::len), Some(96 * 64 * 3));
        }
        _ => panic!("启用 4:4:4 后应收到带 4:4:4 标记的 VP9 解码帧"),
    }

    // 会话内关闭真彩色：被控端重建 4:2:0 编码器，后续帧不再带 4:4:4 标记
    session.send_i444(false).expect("会话内关闭 4:4:4 应成功");
    assert!(!session.prefer_i444());
    let downgraded = wait_for(&session, Duration::from_secs(15), |ev| {
        matches!(
            ev,
            ClientEvent::Frame(frame)
                if frame.codec == VideoCodecKind::Vp9 && frame.rgb.is_some() && !frame.chroma_444
        )
    });
    assert!(
        matches!(downgraded, Some(ClientEvent::Frame(_))),
        "关闭 4:4:4 后应收到 4:2:0 解码帧"
    );

    // 重新开启并切到 VP8：VP8 不支持 4:4:4，帧应回退为 4:2:0
    session.send_i444(true).expect("会话内开启 4:4:4 应成功");
    session
        .send_video_codec_preference(VideoCodecPreference::Vp8)
        .expect("切换为 VP8 应成功");
    let vp8 = wait_for(&session, Duration::from_secs(15), |ev| {
        matches!(
            ev,
            ClientEvent::Frame(frame) if frame.codec == VideoCodecKind::Vp8 && frame.rgb.is_some()
        )
    });
    match vp8 {
        Some(ClientEvent::Frame(frame)) => {
            assert_eq!(frame.codec, VideoCodecKind::Vp8);
            assert!(!frame.chroma_444, "VP8 不支持 4:4:4，帧应保持 4:2:0");
        }
        _ => panic!("切换为 VP8 后应收到 VP8 解码帧"),
    }

    session.close();
    host.stop();
}

#[test]
fn 会话内热切换硬件编解码开关并收到解码帧() {
    use restdesk_protocol::{VideoCodecKind, VideoCodecPreference};
    let backend = TestBackend::new(96, 64);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");
    let mut session = ClientSession::connect(
        ConnectOptions::new(addr, "880012", "硬件热切换主控端")
            .with_video_codecs(true)
            .with_video_codec_preference(VideoCodecPreference::Auto),
    )
    .expect("自动编解码偏好连接应成功");
    assert!(session.hardware_codec_enabled());
    let initial = session.video_codec();
    let hardware = [VideoCodecKind::Hevc, VideoCodecKind::H264];
    let software = [
        VideoCodecKind::Av1,
        VideoCodecKind::Vp9,
        VideoCodecKind::Vp8,
    ];
    if !hardware.contains(&initial) {
        // 当前机器没有可用的硬件 H.264/H.265 编码器/解码器时，自动偏好本身已落在软件编码
        let first = wait_for(
            &session,
            Duration::from_secs(15),
            |ev| matches!(ev, ClientEvent::Frame(frame) if frame.rgb.is_some()),
        );
        assert!(matches!(first, Some(ClientEvent::Frame(_))));
        session.close();
        host.stop();
        return;
    }
    let first = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::Frame(frame) if frame.codec == initial && frame.rgb.is_some()),
    );
    assert!(
        matches!(first, Some(ClientEvent::Frame(_))),
        "初始硬件编码应收到解码帧"
    );

    // 同一连接内关闭硬件编解码：应立即切换为软件 AV1/VP9/VP8，无需重连
    session
        .send_video_codec_options(VideoCodecPreference::Auto, false)
        .expect("会话内关闭硬件编解码应成功");
    assert!(!session.hardware_codec_enabled());
    let changed = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::VideoCodecChanged(codec) if software.contains(codec)),
    );
    let Some(ClientEvent::VideoCodecChanged(software_codec)) = changed else {
        panic!("关闭硬件后应收到软件编码变更通知");
    };
    let frame = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::Frame(frame) if frame.codec == software_codec && frame.rgb.is_some()),
    );
    match frame {
        Some(ClientEvent::Frame(frame)) => {
            assert_eq!(frame.codec, software_codec);
            assert!(frame.jpeg().is_none());
            let rgb = frame.rgb.expect("软件编码帧应带主控端解码出的 RGB");
            assert_eq!(rgb.len(), 96 * 64 * 3);
        }
        _ => panic!("关闭硬件后应收到软件编码解码帧"),
    }
    assert_eq!(session.video_codec(), software_codec);

    // 再次开启硬件编解码：应切回硬件 H.264/H.265
    session
        .send_video_codec_options(VideoCodecPreference::Auto, true)
        .expect("会话内重新开启硬件编解码应成功");
    assert!(session.hardware_codec_enabled());
    let changed = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::VideoCodecChanged(codec) if hardware.contains(codec)),
    );
    let Some(ClientEvent::VideoCodecChanged(hardware_codec)) = changed else {
        panic!("重新开启硬件后应收到硬件编码变更通知");
    };
    let frame = wait_for(
        &session,
        Duration::from_secs(15),
        |ev| matches!(ev, ClientEvent::Frame(frame) if frame.codec == hardware_codec && frame.rgb.is_some()),
    );
    match frame {
        Some(ClientEvent::Frame(frame)) => {
            assert_eq!(frame.codec, hardware_codec);
            assert!(frame.rgb.is_some(), "硬件编码帧应带主控端解码出的 RGB");
        }
        _ => panic!("重新开启硬件后应收到硬件编码解码帧"),
    }
    assert_eq!(session.video_codec(), hardware_codec);

    session.close();
    host.stop();
}

#[test]
fn 持久远程终端断线后重连恢复同一会话并重放输出() {
    let _guard = terminal_test_guard();
    let backend = TestBackend::new(64, 48);
    let (mut host, state, addr) = start_test_host(&backend, "880028");

    let mut first = ClientSession::connect(terminal_options(addr, "880028", "持久终端主控端"))
        .expect("首次终端连接应成功");
    first
        .send_terminal_open(0, 24, 80)
        .expect("发送打开终端请求应成功");
    let opened = match wait_for(&first, Duration::from_secs(8), |ev| {
        matches!(
            ev,
            ClientEvent::Terminal(TerminalResponseMsg::Opened(o)) if o.success
        )
    }) {
        Some(ClientEvent::Terminal(TerminalResponseMsg::Opened(o))) => o,
        other => panic!("应收到 TerminalOpened: {other:?}"),
    };
    let service_id = opened.service_id.clone();
    assert!(!service_id.is_empty(), "被控端应分配持久终端服务编号");
    assert_eq!(first.terminal_service_id(), service_id);
    let terminal_id = opened.terminal_id;
    let pid = opened.pid;

    // 首次连接同样等待真实 shell 完成初始化并回显标记
    let marker = "RESTDESK_PERSIST_E2E_5173";
    let text = wait_for_shell_echo(&first, terminal_id, marker, Duration::from_secs(45));
    assert!(
        text.contains(marker),
        "首次连接应收到命令回显，已收到: {text:?}"
    );

    // 断开连接但请求保留持久终端
    first.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));

    // 新连接携带上次 service_id 重连：open(0) 应恢复同一 shell 并重放断线前输出
    let mut opts = terminal_options(addr, "880028", "重连终端主控端");
    opts.terminal_service_id = service_id.clone();
    opts.terminal_persistent = true;
    let mut second = ClientSession::connect(opts).expect("重连终端连接应成功");
    second
        .send_terminal_open(0, 24, 80)
        .expect("发送重连打开终端请求应成功");
    let reopened = match wait_for(&second, Duration::from_secs(8), |ev| {
        matches!(
            ev,
            ClientEvent::Terminal(TerminalResponseMsg::Opened(o)) if o.success
        )
    }) {
        Some(ClientEvent::Terminal(TerminalResponseMsg::Opened(o))) => o,
        other => panic!("应收到重连 TerminalOpened: {other:?}"),
    };
    assert_eq!(reopened.terminal_id, terminal_id, "应恢复原终端编号");
    assert_eq!(reopened.pid, pid, "应恢复同一 shell 进程");
    assert_eq!(reopened.service_id, service_id);
    assert!(reopened.replay_terminal_output, "应标记重放缓存输出");

    let mut replayed = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match second.events().try_recv() {
            Ok(ClientEvent::Terminal(TerminalResponseMsg::Data(data))) => {
                assert_eq!(data.terminal_id, terminal_id);
                replayed.extend_from_slice(&data.data);
                if String::from_utf8_lossy(&replayed).contains(marker) {
                    break;
                }
            }
            Ok(_) => sleep(Duration::from_millis(5)),
            Err(TryRecvError::Empty) => sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    assert!(
        String::from_utf8_lossy(&replayed).contains(marker),
        "重连后应重放断线前的命令输出，已收到: {:?}",
        String::from_utf8_lossy(&replayed)
    );

    // 重连后继续在同一 shell 中执行命令
    let marker2 = "RESTDESK_PERSIST_E2E_AFTER";
    let text = wait_for_shell_echo(&second, terminal_id, marker2, Duration::from_secs(30));
    assert!(
        text.contains(marker2),
        "重连后的同一 shell 应继续输出命令回显，已收到: {text:?}"
    );

    // 显式关闭终端结束持久会话
    second
        .send_terminal_close(terminal_id)
        .expect("发送关闭终端请求应成功");
    assert!(
        wait_for(&second, Duration::from_secs(5), |ev| matches!(
            ev,
            ClientEvent::Terminal(TerminalResponseMsg::Closed(c)) if c.terminal_id == terminal_id
        ))
        .is_some(),
        "应收到终端关闭响应"
    );
    second.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 多_windows_会话下发列表并可按选择切换() {
    use restdesk_protocol::WindowsSession;
    let sessions = vec![
        WindowsSession {
            sid: 1,
            name: "Console:Administrator".into(),
        },
        WindowsSession {
            sid: 2,
            name: "RDP-Tcp:User".into(),
        },
    ];
    // 选择当前会话：继续推流并收到视频帧
    let backend = TestBackend::new(64, 48).with_windows_sessions(sessions.clone(), 1);
    let (mut host, state, addr) = start_test_host(&backend, "880092");
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880092", "主控端")).unwrap();
    let ws = session
        .info()
        .windows_sessions
        .as_ref()
        .expect("多会话时应下发 windows_sessions");
    assert_eq!(ws.current_sid, 1);
    assert_eq!(ws.sessions.len(), 2);
    session.send_selected_sid(1).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| matches!(
            ev,
            ClientEvent::Frame(_)
        ))
        .is_some(),
        "选择当前会话后应继续收到画面"
    );
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();

    // 选择其它会话：请求服务切换并结束当前连接
    let backend = TestBackend::new(64, 48).with_windows_sessions(sessions, 1);
    let (mut host, state, addr) = start_test_host(&backend, "880093");
    let session = ClientSession::connect(ConnectOptions::new(addr, "880093", "主控端")).unwrap();
    session.send_selected_sid(2).unwrap();
    assert!(
        wait_for(&session, Duration::from_secs(3), |ev| matches!(
            ev,
            ClientEvent::Disconnected(_)
        ))
        .is_some(),
        "切换会话后应断开当前连接"
    );
    assert_eq!(backend.switched_windows_sessions(), vec![2]);
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}

#[test]
fn 传入桌面会话按设置移除并在结束后恢复桌面壁纸() {
    let backend = TestBackend::new(64, 48).with_remove_wallpaper();
    let (mut host, state, addr) = start_test_host(&backend, "880101");
    // 默认关闭：桌面会话不应触碰壁纸
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880101", "主控端")).unwrap();
    sleep(Duration::from_millis(150));
    assert!(
        backend.wallpaper_calls().is_empty(),
        "未开启设置时不应移除壁纸"
    );
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();

    // 开启设置：桌面会话授权后移除壁纸，会话结束后恢复
    let backend = TestBackend::new(64, 48).with_remove_wallpaper();
    let (mut host, state, addr) = start_test_host(&backend, "880102");
    state.set_remove_wallpaper_incoming(true);
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880102", "主控端")).unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || {
            backend.wallpaper_calls() == vec![true]
        }),
        "桌面会话建立后应移除壁纸，实际记录 {:?}",
        backend.wallpaper_calls()
    );
    session.close();
    assert!(
        wait_until(Duration::from_secs(4), || {
            backend.wallpaper_calls() == vec![true, false] && !state.is_busy()
        }),
        "会话结束后应恢复壁纸并释放占用，实际记录 {:?}",
        backend.wallpaper_calls()
    );
    host.stop();
}

#[test]
fn 服务模式仅主窗口打开时允许连接() {
    // 服务模式 + 主窗口未打开：开启限制时拒绝连接
    let backend = TestBackend::new(64, 48).with_service_window(true, false);
    let (mut host, state, addr) = start_test_host(&backend, "880103");
    state.set_only_allow_conn_window_open(true);
    assert_eq!(
        expect_connect_error(addr, "880103"),
        ConnectError::Auth(AuthFail::NotAllowed)
    );
    host.stop();

    // 服务模式 + 主窗口打开：允许连接
    let backend = TestBackend::new(64, 48).with_service_window(true, true);
    let (mut host, state, addr) = start_test_host(&backend, "880104");
    state.set_only_allow_conn_window_open(true);
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880104", "主控端")).unwrap();
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();

    // 本地直连模式（非服务进程）：即使窗口检测失败也不受该限制影响
    let backend = TestBackend::new(64, 48).with_service_window(false, false);
    let (mut host, state, addr) = start_test_host(&backend, "880105");
    state.set_only_allow_conn_window_open(true);
    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880105", "主控端")).unwrap();
    session.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    host.stop();
}
