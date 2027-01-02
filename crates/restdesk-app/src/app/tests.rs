use super::*;
use restdesk_protocol::DEFAULT_DISCOVERY_PORT;
use std::net::{Ipv4Addr, SocketAddr};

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

#[test]
fn id白名单文本支持多种分隔与通配符并拒绝控制字符() {
    let ids = parse_id_whitelist_text(" 123456789\n987654*\n123*, 123456?, abc ").unwrap();
    assert_eq!(ids, vec!["123456789", "987654*", "123*", "123456?", "abc"]);
    assert!(parse_id_whitelist_text("   \n\t ").unwrap().is_empty());
    // 中英文逗号、分号都可作为分隔符
    assert_eq!(
        parse_id_whitelist_text("a,b；c;d").unwrap(),
        vec!["a", "b", "c", "d"]
    );
    assert!(parse_id_whitelist_text("abc\u{0007}def").is_err());
    assert!(parse_id_whitelist_text("abc\u{007f}").is_err());
}

#[test]
fn 新连接独立窗口仅影响桌面会话() {
    use super::windows::{
        session_window_title, session_window_viewport_id, should_check_existing_session,
        should_open_in_new_window,
    };
    use restdesk_protocol::ConnType;

    // 默认在标签页中打开：任何连接类型都不开独立窗口
    for conn_type in [
        ConnType::Desktop,
        ConnType::ViewCamera,
        ConnType::FileTransfer,
        ConnType::Terminal,
        ConnType::PortForward,
        ConnType::Rdp,
    ] {
        assert!(!should_open_in_new_window(true, conn_type));
    }
    // 关闭“在新标签页中打开新连接”后：仅桌面远程连接使用独立窗口
    assert!(should_open_in_new_window(false, ConnType::Desktop));
    for conn_type in [
        ConnType::ViewCamera,
        ConnType::FileTransfer,
        ConnType::Terminal,
        ConnType::PortForward,
        ConnType::Rdp,
    ] {
        assert!(
            !should_open_in_new_window(false, conn_type),
            "{conn_type:?} 应继续使用标签页"
        );
    }
    assert_eq!(
        session_window_title("123456789", "DESKTOP-A"),
        "123456789@DESKTOP-A - RustDeskLocal"
    );
    assert_eq!(session_window_title("", ""), "远程会话 - RustDeskLocal");
    assert_ne!(session_window_viewport_id(1), session_window_viewport_id(2));
    // 参照 RustDesk `windows.length > 1 || !openInTabs`：标签页模式且只有主窗口时
    // 不检查已有会话；关闭标签页或存在独立/非活动窗口时优先复用同对端会话。
    assert!(!should_check_existing_session(true, false));
    assert!(should_check_existing_session(true, true));
    assert!(should_check_existing_session(false, false));
    assert!(should_check_existing_session(false, true));
}

#[test]
fn 关闭多个标签确认规则参照rustdesk() {
    use super::tabs::should_confirm_closing_tabs;
    assert!(!should_confirm_closing_tabs(0, true));
    assert!(!should_confirm_closing_tabs(1, true));
    assert!(should_confirm_closing_tabs(2, true));
    assert!(!should_confirm_closing_tabs(2, false));
}

#[test]
fn 解锁pin长度限制与空值关闭() {
    assert_eq!(normalize_unlock_pin("  2468  ").unwrap(), "2468");
    assert_eq!(normalize_unlock_pin("   ").unwrap(), "");
    assert!(normalize_unlock_pin("123").is_err());
    assert!(normalize_unlock_pin(&"x".repeat(65)).is_err());
    assert_eq!(
        normalize_unlock_pin(&"x".repeat(64)).unwrap(),
        "x".repeat(64)
    );
    // 验证按字符计数而不是按字节计数（4 个中文字符合法）
    assert_eq!(normalize_unlock_pin("密码锁屏").unwrap(), "密码锁屏");
    assert!(normalize_unlock_pin("一二三").is_err());
}

#[test]
fn 会话标签标题参照rustdesk追加主机名() {
    use super::tabs::tab_label;
    assert_eq!(tab_label("123456789", "DESKTOP-A"), "123456789@DESKTOP-A");
    assert_eq!(tab_label("123456789", ""), "123456789");
    // 主机名已包含在标签中时不重复追加（忽略大小写，与 RustDesk 一致）
    assert_eq!(tab_label("desktop-a", "Desktop-A"), "desktop-a");
    assert_eq!(
        tab_label("123456789", "  DESKTOP-A  "),
        "123456789@DESKTOP-A"
    );
    assert_eq!(tab_label("", "HOST-ONLY"), "HOST-ONLY");
    assert_eq!(tab_label("", ""), "远程会话");
}

#[test]
fn 会话标签过长时按字符截断() {
    use super::tabs::truncate_tab_label;
    assert_eq!(truncate_tab_label("123456@HOST", 28), "123456@HOST");
    assert_eq!(truncate_tab_label("123456@HOST", 6), "12345…");
    assert_eq!(truncate_tab_label("远程会话", 3), "远程…");
    assert_eq!(truncate_tab_label("abc", 0), "…");
    assert_eq!(truncate_tab_label("abc", 1), "…");
}

#[test]
fn 关闭会话标签后活动标签优先右侧其次左侧() {
    use super::tabs::active_after_close;
    let ids = [11, 22, 33, 44];

    // 关闭当前标签：优先右侧
    assert_eq!(active_after_close(&ids, Some(22), 22), Some(33));
    // 关闭当前最后一个标签：退回左侧
    assert_eq!(active_after_close(&ids, Some(44), 44), Some(33));
    // 关闭非当前标签：当前标签保持不变
    assert_eq!(active_after_close(&ids, Some(33), 11), Some(33));
    assert_eq!(active_after_close(&ids, Some(11), 44), Some(11));
    // 关闭唯一标签回到主页
    assert_eq!(active_after_close(&[7], Some(7), 7), None);
    // 当前在主页时关闭后台标签仍停留主页
    assert_eq!(active_after_close(&ids, None, 22), None);
}

#[test]
fn 快捷键循环切换标签页且单标签或独立会话不动作() {
    use super::tabs::cyclic_tab_target;
    let ids = [11, 22, 33];

    assert_eq!(cyclic_tab_target(&ids, 11, true), Some(22));
    assert_eq!(cyclic_tab_target(&ids, 33, true), Some(11));
    assert_eq!(cyclic_tab_target(&ids, 11, false), Some(33));
    assert_eq!(cyclic_tab_target(&ids, 22, false), Some(11));
    // 仅一个标签不切换，当前标签不在主窗口（独立窗口会话）不切换
    assert_eq!(cyclic_tab_target(&[7], 7, true), None);
    assert_eq!(cyclic_tab_target(&ids, 99, true), None);
    assert_eq!(cyclic_tab_target(&[], 1, false), None);
}

#[test]
fn 服务模式快照待回连任务经桌面回连参数完成免密切换与切回() {
    use super::host_link::build_switch_connect_options;
    use crate::infra::service::ipc::PendingSwitchView;
    use crate::infra::service::{HostSnapshot, fill_snapshot_from_service};
    use restdesk_client::{ClientEvent, ClientSession, ConnectOptions};
    use restdesk_host::{HostBackend, HostConfig, HostService, testing::TestBackend};
    use restdesk_protocol::generate_switch_uuid;
    use std::sync::Arc;
    use std::sync::mpsc::TryRecvError;
    use std::time::{Duration, Instant};

    let loopback = |svc: &HostService| {
        SocketAddr::new(
            std::net::IpAddr::V4(Ipv4Addr::LOCALHOST),
            svc.local_addr().port(),
        )
    };
    let tag = format!("restdesk-app-switch-{}", std::process::id());
    let recv_a = std::env::temp_dir().join(format!("{tag}-a"));
    let recv_b = std::env::temp_dir().join(format!("{tag}-b"));
    let _ = std::fs::remove_dir_all(&recv_a);
    let _ = std::fs::remove_dir_all(&recv_b);
    std::fs::create_dir_all(&recv_a).unwrap();
    std::fs::create_dir_all(&recv_b).unwrap();

    // A 为初始主控方，B 为运行在服务模式下的被控方
    let mut cfg_a = HostConfig::new("111111111", "HOST-A", 0);
    cfg_a.password = "111111".into();
    cfg_a.receive_dir = recv_a.clone();
    let backend_a: Arc<dyn HostBackend> = Arc::new(TestBackend::new(64, 48));
    let mut host_a = HostService::start(cfg_a, backend_a).unwrap();
    let addr_a = loopback(&host_a);
    let state_a = host_a.state();

    let mut cfg_b = HostConfig::new("222222222", "HOST-B", 0);
    cfg_b.password = "222222".into();
    cfg_b.receive_dir = recv_b.clone();
    let backend_b: Arc<dyn HostBackend> = Arc::new(TestBackend::new(64, 48));
    let mut host_b = HostService::start(cfg_b, backend_b).unwrap();
    let addr_b = loopback(&host_b);
    let state_b = host_b.state();

    let mut options = ConnectOptions::new(addr_b, "222222", "A-PC");
    options.client_device_id = "111111111".into();
    let mut session_a = ClientSession::connect(options).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !state_b.is_busy() {
        std::thread::sleep(Duration::from_millis(10));
    }

    // A 登记一次性 UUID 后请求切换到 B，B 应通过服务模式快照暴露待回连任务
    let uuid = generate_switch_uuid();
    state_a.register_switch_expect("222222222", &uuid).unwrap();
    session_a.send_switch_sides(&uuid, addr_a.port()).unwrap();
    session_a.close();
    let mut pending: Option<(PendingSwitchView, HostSnapshot)> = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && pending.is_none() {
        let mut snap = HostSnapshot::default();
        fill_snapshot_from_service(&mut snap, &host_b, true);
        if let Some(req) = snap.pending_switch.clone() {
            pending = Some((req, snap));
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let (pending, snap) = pending.expect("服务模式快照应携带切换回连任务");
    assert!(snap.service_mode);
    // 等 A 侧原会话收尾释放单会话占位，避免并行测试负载下回连撞上忙碌拒绝/超时
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && state_a.is_busy() {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(snap.device_id, "222222222");
    assert_eq!(pending.uuid, uuid);
    assert_eq!(pending.target_addr, addr_a.to_string());
    assert_eq!(pending.peer_device_id, "111111111");
    assert_eq!(pending.peer_name, "A-PC");

    // 桌面端用同一组参数构造连接：不携带密码，仅凭一次性 UUID 回连 A
    let mut cfg = AppConfig::default();
    cfg.device_id = "222222222".into();
    let opts = build_switch_connect_options(
        &pending,
        "HOST-B",
        &cfg.device_id,
        cfg.pinned_host_identities.clone(),
    )
    .unwrap();
    assert!(opts.password.is_empty());
    let mut reverse = ClientSession::connect(opts).unwrap();
    assert!(reverse.is_switch_back_allowed());
    let info = reverse.info().clone();
    assert_eq!(info.device_id, "111111111");
    assert_eq!(info.hostname, "HOST-A");
    // 切换回连同样遵循 TOFU：桌面端会记录本次取得的被控端身份公钥
    let pubkey = reverse.host_identity_pub().to_string();
    assert_eq!(pubkey, state_a.host_identity_public_hex());
    cfg.pinned_host_identities
        .insert(info.device_id.clone(), pubkey);

    // A 本机页识别为切换控制端会话，随后下发切回事件给 B 桌面端
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if state_a
            .active()
            .map(|c| c.is_from_switch())
            .unwrap_or(false)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        state_a
            .active()
            .map(|c| c.is_from_switch())
            .unwrap_or(false),
        "A 应识别来自服务模式 B 的切换控制端会话"
    );
    let mut switch_back_sent = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !switch_back_sent {
        match state_a.send_switch_back() {
            Ok(()) => switch_back_sent = true,
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    assert!(switch_back_sent, "应能向回连会话下发切回控制端请求");
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_switch_back = false;
    while Instant::now() < deadline && !got_switch_back {
        match reverse.events().try_recv() {
            Ok(ClientEvent::SwitchBack) => got_switch_back = true,
            Ok(_) => {}
            Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(10)),
            Err(TryRecvError::Disconnected) => break,
        }
    }
    assert!(got_switch_back, "B 桌面端回连会话应收到 SwitchBack 事件");

    // 非法回连地址直接给出中文错误，不启动连接
    let bad = PendingSwitchView {
        target_addr: "not-an-addr".into(),
        ..pending
    };
    let err =
        build_switch_connect_options(&bad, "HOST-B", "222222222", Default::default()).unwrap_err();
    assert!(err.contains("回连地址无效"), "实际错误: {err}");

    reverse.close();
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && (state_a.is_busy() || state_b.is_busy()) {
        std::thread::sleep(Duration::from_millis(10));
    }
    host_a.stop();
    host_b.stop();
    let _ = std::fs::remove_dir_all(&recv_a);
    let _ = std::fs::remove_dir_all(&recv_b);
}

#[test]
fn windows会话切换重连动作判定() {
    use super::connect::{WindowsReconnectAction, windows_reconnect_action};
    use restdesk_protocol::{ConnType, SessionInfo, WindowsSession, WindowsSessions};

    let info_with = |current_sid: u32, sids: &[u32]| SessionInfo {
        windows_sessions: Some(WindowsSessions {
            sessions: sids
                .iter()
                .map(|sid| WindowsSession {
                    sid: *sid,
                    name: format!("会话 {sid}"),
                })
                .collect(),
            current_sid,
        }),
        device_id: "123456789".to_string(),
        hostname: "HOST".to_string(),
        screen_width: 1920,
        screen_height: 1080,
        fps: 30,
        quality: 80,
        display_index: 0,
        displays: Vec::new(),
        conn_type: ConnType::Desktop,
    };

    // 重连到新 worker 所在目标会话：自动发送 SelectedSid 继续推流
    assert_eq!(
        windows_reconnect_action(&info_with(2, &[1, 2]), 2),
        WindowsReconnectAction::AutoSelect
    );
    // 仍连在旧 worker 上且目标会话仍存在：再次请求切换并等待重连
    assert_eq!(
        windows_reconnect_action(&info_with(1, &[1, 2]), 2),
        WindowsReconnectAction::SwitchAgain
    );
    // 目标会话已不存在或单会话：不再重试，保留当前连接
    assert_eq!(
        windows_reconnect_action(&info_with(1, &[1]), 2),
        WindowsReconnectAction::Continue
    );
    let mut no_sessions = info_with(1, &[1]);
    no_sessions.windows_sessions = None;
    assert_eq!(
        windows_reconnect_action(&no_sessions, 2),
        WindowsReconnectAction::Continue
    );
}
