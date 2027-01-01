use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText};
use restdesk_protocol::{normalize_id_whitelist, normalize_ip_rules, parse_ip_rule};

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

/// 解析设置页 ID 白名单文本（支持空白、逗号、分号与换行分隔）。
///
/// 参照 RustDesk `changeIdWhiteList`：允许通配符 `*` / `?` 和任意可见 Unicode 字符，
/// 拒绝控制字符（U+0000..U+001F、U+007F..U+009F）。
pub fn parse_id_whitelist_text(text: &str) -> Result<Vec<String>, String> {
    let raw: Vec<String> = text
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '，' | '；'))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    for entry in &raw {
        if entry
            .chars()
            .any(|c| c <= '\u{1f}' || ('\u{7f}'..='\u{9f}').contains(&c))
        {
            return Err(format!("包含非法控制字符：{entry}"));
        }
    }
    Ok(normalize_id_whitelist(&raw))
}

/// 校验设置页解锁 PIN：去除首尾空白后允许为空（表示关闭），非空需 4-64 个字符。
///
/// 对应 RustDesk `set_unlock_pin` 的长度限制（最少 4 个字符）。
pub fn normalize_unlock_pin(text: &str) -> Result<String, String> {
    let pin = text.trim();
    let len = pin.chars().count();
    if pin.is_empty() {
        return Ok(String::new());
    }
    if len < 4 {
        return Err("PIN 码至少需要 4 个字符".to_string());
    }
    if len > 64 {
        return Err("PIN 码不能超过 64 个字符".to_string());
    }
    Ok(pin.to_string())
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
pub(super) fn error_banner(ui: &mut egui::Ui, text: &str) {
    Frame::NONE
        .fill(Color32::from_rgb(127, 29, 29))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(format!("× {text}")).color(Color32::from_rgb(254, 226, 226)));
        });
}
