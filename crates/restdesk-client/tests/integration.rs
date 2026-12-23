//! 被控端 + 主控端端到端集成测试。
//!
//! 全部走回环 TCP（127.0.0.1），被控端使用测试替身后端（合成屏幕 + 记录型输入 + 内存剪贴板），
//! 不触碰真实屏幕、鼠标与系统剪贴板。

use std::sync::Arc;
use std::sync::mpsc::TryRecvError;
use std::thread::sleep;
use std::time::{Duration, Instant};

use restdesk_client::{ClientEvent, ClientSession, ConnectError, ConnectOptions};
use restdesk_platform::ClipboardAccess;
use restdesk_host::testing::TestBackend;
use restdesk_host::{HostBackend, HostConfig, HostService, HostState};
use restdesk_protocol::{AuthFail, FrameKind, InputEvent, KeyCode, MouseButton, OwnedVideoFrame};
use restdesk_transport::Conn;

/// 启动一台使用测试后端的被控端（端口由系统分配）。
fn start_test_host(backend: &TestBackend, password: &str) -> (HostService, Arc<HostState>, std::net::SocketAddr) {
    let mut cfg = HostConfig::new("123456789", "TEST-HOST", 0);
    cfg.password = password.to_string();
    cfg.fps = 25;
    cfg.quality = 80;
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

/// 在超时时间内等待某个条件成立。
fn wait_until<F: Fn() -> bool>(timeout: Duration, pred: F) -> bool {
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

    let mut session =
        ClientSession::connect(ConnectOptions::new(addr, "880012", "测试主控端")).expect("应连接成功");
    // 会话信息
    assert_eq!(session.info().hostname, "TEST-HOST");
    assert_eq!(session.info().device_id, "123456789");
    assert_eq!(session.info().screen_width, 320);
    assert_eq!(session.info().screen_height, 240);
    assert_eq!(session.info().fps, 25);
    assert_eq!(session.info().quality, 80);
    assert!(session.is_connected());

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
    assert_eq!(&frames[0].jpeg[..2], &[0xFF, 0xD8], "视频帧应为 JPEG");
    assert_eq!(&frames[0].jpeg[frames[0].jpeg.len() - 2..], &[0xFF, 0xD9]);
    assert!(frames[1].seq > frames[0].seq, "帧序号应递增");

    // ---- 被控端状态：忙碌、客户端名称、采集源创建一次 ----
    let active = state.active().expect("应有活跃会话");
    assert_eq!(active.name, "测试主控端");
    assert!(active.addr.ip().is_loopback());
    assert!(state.is_busy());
    assert_eq!(backend.screen_created_count(), 1);
    // 推流统计应有更新
    assert!(
        wait_until(Duration::from_secs(3), || active.frames.load(std::sync::atomic::Ordering::Relaxed) >= 2),
        "被控端推流帧计数应递增"
    );

    // ---- 键鼠输入：主控端发送 -> 被控端执行 ----
    session.send_input(&InputEvent::MouseMove { x: 100, y: 80 }).unwrap();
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
            pressed: true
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
    let got = wait_for(&session, Duration::from_secs(3), |e| {
        matches!(e, ClientEvent::Clipboard(t) if t == "来自被控端的剪贴板")
    });
    assert!(got.is_some(), "主控端应收到被控端剪贴板变化");

    // ---- 防回环：主控端写入被控端的内容不应被再推回主控端 ----
    let deadline = Instant::now() + Duration::from_millis(800);
    let mut looped_back = false;
    while Instant::now() < deadline {
        if let Ok(ClientEvent::Clipboard(t)) = session.events().try_recv() {
            if t == "来自主控端的剪贴板" {
                looped_back = true;
            }
        } else {
            sleep(Duration::from_millis(5));
        }
    }
    assert!(!looped_back, "被控端不应回发主控端刚写入的剪贴板内容");

    // ---- 画质调整不报错 ----
    session.send_quality(30, 90).unwrap();

    // ---- 心跳延迟（读线程每 2 秒发一次 Ping）----
    let latency = wait_for(&session, Duration::from_secs(5), |e| matches!(e, ClientEvent::Latency(_)));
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
        assert_eq!(err, ConnectError::Auth(AuthFail::BadPassword), "第 {} 次", i + 1);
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

    let mut first = ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端一")).expect("第一路应成功");
    assert!(state.is_busy());

    let err = expect_connect_error(addr, "880012");
    assert_eq!(err, ConnectError::Auth(AuthFail::Busy));
    assert!(err.zh_message().contains("正在被其他主控端控制"));

    // 第一路断开后，第二路可以成功连接
    first.close();
    assert!(wait_until(Duration::from_secs(4), || !state.is_busy()));
    let mut second = ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端二")).expect("断开后应可重连");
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
    let mut session = ClientSession::connect(ConnectOptions::new(addr, "880012", "主控端")).expect("恢复后应可连接");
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
    let challenge: restdesk_protocol::Challenge = restdesk_protocol::decode_json(&payload).unwrap();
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
        AuthRequest, AuthResult, Challenge, PROTOCOL_VERSION, decode_json, encode_json,
    };

    let backend = TestBackend::new(64, 48);
    let (mut host, _state, addr) = start_test_host(&backend, "880012");

    let mut conn = Conn::connect(addr, Some(Duration::from_secs(3))).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let (kind, payload) = conn.read_frame().unwrap();
    assert_eq!(kind, FrameKind::Challenge);
    let challenge: Challenge = decode_json(&payload).unwrap();
    assert_eq!(challenge.protocol, PROTOCOL_VERSION);

    let hmac = compute_hmac_hex("880012", &challenge.nonce);
    let req = AuthRequest {
        client_name: "手工客户端".into(),
        hmac,
        want_control: true,
    };
    conn.write_frame(FrameKind::Auth, &encode_json(&req).unwrap()).unwrap();

    let (kind, payload) = conn.read_frame().unwrap();
    assert_eq!(kind, FrameKind::AuthResult);
    let result: AuthResult = decode_json(&payload).unwrap();
    assert!(result.ok);
    let info = result.info.unwrap();
    assert_eq!(info.screen_width, 64);
    assert_eq!(info.screen_height, 48);

    // 首帧视频应为合法 JPEG
    let (kind, payload) = conn.read_frame().unwrap();
    assert_eq!(kind, FrameKind::VideoFrame);
    let frame = restdesk_protocol::decode_video_payload(&payload).unwrap();
    assert_eq!(frame.width, 64);
    assert_eq!(frame.height, 48);
    assert_eq!(&frame.jpeg[..2], &[0xFF, 0xD8]);

    // 发 Bye 正常结束
    let bye = restdesk_protocol::ByeMsg { reason: "测试结束".into() };
    conn.write_frame(FrameKind::Bye, &encode_json(&bye).unwrap()).unwrap();
    host.stop();
}