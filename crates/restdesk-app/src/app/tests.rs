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
