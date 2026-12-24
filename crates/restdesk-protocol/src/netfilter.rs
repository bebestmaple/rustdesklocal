//! IP 访问控制：支持 IPv4/IPv6 单地址、CIDR 网段与 IPv4 通配符（如 `192.168.1.*`）。
//!
//! 规则用于被控端的白名单/黑名单判断，参照 RustDesk 的 IP 白名单/黑名单设置。

use std::net::IpAddr;

/// 单条已解析的 IP 规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpRule {
    /// 单地址或 CIDR 网段
    Cidr { addr: IpAddr, prefix: u8 },
    /// IPv4 通配符规则（每段为 `None` 表示 `*`）
    V4Wildcard([Option<u8>; 4]),
}

impl IpRule {
    /// 判断 IP 是否命中本规则。
    pub fn matches(&self, ip: IpAddr) -> bool {
        match self {
            Self::Cidr { addr, prefix } => cidr_matches(*addr, *prefix, ip),
            Self::V4Wildcard(parts) => match ip {
                IpAddr::V4(v4) => {
                    let octets = v4.octets();
                    parts
                        .iter()
                        .zip(octets.iter())
                        .all(|(pat, got)| pat.is_none_or(|p| p == *got))
                }
                IpAddr::V6(_) => false,
            },
        }
    }
}

/// 解析单条 IP 规则；非法时返回中文原因。
pub fn parse_ip_rule(rule: &str) -> Result<IpRule, String> {
    let s = rule.trim();
    if s.is_empty() {
        return Err("IP 规则不能为空".to_string());
    }
    // IPv4 通配符：192.168.1.* 或 192.168.*.*
    if s.contains('*') {
        let parts: Vec<&str> = s.split('.').collect();
        if parts.len() != 4 {
            return Err(format!("通配符规则格式错误：{s}（示例 192.168.1.*）"));
        }
        let mut out = [None; 4];
        for (i, part) in parts.iter().enumerate() {
            let p = part.trim();
            if p == "*" {
                continue;
            }
            let n: u8 = p
                .parse()
                .map_err(|_| format!("通配符规则中的段无效：{s}"))?;
            out[i] = Some(n);
        }
        return Ok(IpRule::V4Wildcard(out));
    }
    // 单地址或 CIDR
    let (addr_text, prefix_text) = match s.split_once('/') {
        Some((a, p)) => (a.trim(), Some(p.trim())),
        None => (s, None),
    };
    let addr: IpAddr = addr_text.parse().map_err(|_| format!("IP 地址无效：{s}"))?;
    let max_prefix = match addr {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    let prefix = match prefix_text {
        Some(p) => p.parse::<u8>().map_err(|_| format!("CIDR 前缀无效：{s}"))?,
        None => max_prefix,
    };
    if prefix > max_prefix {
        return Err(format!("CIDR 前缀超出范围：{s}（最大 /{max_prefix}）"));
    }
    Ok(IpRule::Cidr { addr, prefix })
}

fn cidr_matches(net: IpAddr, prefix: u8, ip: IpAddr) -> bool {
    match (net, ip) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let mask = if prefix == 0 {
                0u32
            } else {
                u32::MAX << (32 - u32::from(prefix.min(32)))
            };
            (u32::from(a) & mask) == (u32::from(b) & mask)
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let a = u128::from(a);
            let b = u128::from(b);
            let mask = if prefix == 0 {
                0u128
            } else {
                u128::MAX << (128 - u32::from(prefix.min(128)))
            };
            (a & mask) == (b & mask)
        }
        _ => false,
    }
}

/// 裁剪并去重规则列表（保留原有顺序），同时过滤空项。
pub fn normalize_ip_rules(rules: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in rules {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        if !out.iter().any(|x| x == s) {
            out.push(s.to_string());
        }
    }
    out
}

/// 校验规则列表，返回第一条非法规则的错误说明。
pub fn validate_ip_rules(rules: &[String]) -> Result<(), String> {
    for raw in rules {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        parse_ip_rule(s)?;
    }
    Ok(())
}

/// 判断 IP 是否命中规则列表中的任意一条（忽略非法规则，避免异常配置误伤）。
pub fn ip_matches_rules(ip: IpAddr, rules: &[String]) -> bool {
    rules
        .iter()
        .filter_map(|r| parse_ip_rule(r).ok())
        .any(|rule| rule.matches(ip))
}

/// 综合黑白名单判断来源 IP 是否允许连接。
///
/// - 命中黑名单：拒绝；
/// - 白名单为空：允许其余全部地址；
/// - 白名单非空：必须命中白名单才允许。
pub fn is_ip_allowed(ip: IpAddr, whitelist: &[String], blacklist: &[String]) -> bool {
    if ip_matches_rules(ip, blacklist) {
        return false;
    }
    if whitelist.iter().all(|r| r.trim().is_empty()) {
        return true;
    }
    ip_matches_rules(ip, whitelist)
}

/// 生成一段用于界面提示的示例规则文本。
pub fn example_rules_hint() -> &'static str {
    "每行一条，例如 192.168.1.20、192.168.1.0/24、192.168.2.*（支持 IPv4/IPv6 与 CIDR）"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse::<Ipv4Addr>().unwrap())
    }

    #[test]
    fn 单地址与_cidr_匹配() {
        let rule = parse_ip_rule("192.168.1.0/24").unwrap();
        assert!(rule.matches(v4("192.168.1.1")));
        assert!(rule.matches(v4("192.168.1.254")));
        assert!(!rule.matches(v4("192.168.2.1")));
        let rule = parse_ip_rule("10.0.0.5").unwrap();
        assert!(rule.matches(v4("10.0.0.5")));
        assert!(!rule.matches(v4("10.0.0.6")));
        // /0 匹配全部 IPv4
        let any = parse_ip_rule("0.0.0.0/0").unwrap();
        assert!(any.matches(v4("1.2.3.4")));
        assert!(!any.matches("fe80::1".parse().unwrap()));
    }

    #[test]
    fn 通配符匹配() {
        let rule = parse_ip_rule("192.168.1.*").unwrap();
        assert!(rule.matches(v4("192.168.1.99")));
        assert!(!rule.matches(v4("192.168.2.99")));
        assert!(!rule.matches("fe80::1".parse().unwrap()));
        let rule = parse_ip_rule("10.*.3.4").unwrap();
        assert!(rule.matches(v4("10.9.3.4")));
        assert!(!rule.matches(v4("10.9.4.4")));
    }

    #[test]
    fn ipv6_匹配() {
        let rule = parse_ip_rule("fd00::/8").unwrap();
        assert!(rule.matches("fd12::1".parse().unwrap()));
        assert!(!rule.matches("fe80::1".parse().unwrap()));
        let rule = parse_ip_rule("fd00::1").unwrap();
        assert!(rule.matches("fd00::1".parse().unwrap()));
        assert!(!rule.matches("fd00::2".parse().unwrap()));
    }

    #[test]
    fn 非法规则给出错误() {
        assert!(parse_ip_rule("").is_err());
        assert!(parse_ip_rule("999.1.1.1").is_err());
        assert!(parse_ip_rule("192.168.1.1/33").is_err());
        assert!(parse_ip_rule("192.168.*").is_err());
        assert!(parse_ip_rule("abc").is_err());
        assert!(validate_ip_rules(&["192.168.1.0/24".into(), "bad".into()]).is_err());
        assert!(validate_ip_rules(&["192.168.1.0/24".into(), "".into()]).is_ok());
    }

    #[test]
    fn 黑白名单组合判断() {
        let white = vec!["192.168.1.0/24".to_string()];
        let black = vec!["192.168.1.50".to_string()];
        assert!(is_ip_allowed(v4("192.168.1.10"), &white, &black));
        assert!(!is_ip_allowed(v4("192.168.1.50"), &white, &black));
        assert!(!is_ip_allowed(v4("192.168.2.10"), &white, &black));
        // 空白名单允许除黑名单外全部
        assert!(is_ip_allowed(v4("192.168.2.10"), &[], &black));
        assert!(!is_ip_allowed(v4("192.168.1.50"), &[], &black));
        // 空规则和非法规则不误伤
        assert!(is_ip_allowed(
            v4("192.168.2.10"),
            &["".into()],
            &["bad".into()]
        ));
    }

    #[test]
    fn 规则去重保留顺序() {
        let rules = vec![
            "  192.168.1.0/24 ".to_string(),
            "".to_string(),
            "192.168.1.0/24".to_string(),
            "10.0.0.1".to_string(),
        ];
        assert_eq!(
            normalize_ip_rules(&rules),
            vec!["192.168.1.0/24".to_string(), "10.0.0.1".to_string()]
        );
        assert!(!example_rules_hint().is_empty());
    }
}
