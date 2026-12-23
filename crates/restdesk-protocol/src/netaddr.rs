//! 局域网地址判断：RustDeskLocal 仅允许私有/链路本地/回环地址之间建立连接。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// 判断任意 IP 是否属于本地局域网允许的范围。
///
/// - IPv4：`127.0.0.0/8`、`10.0.0.0/8`、`172.16.0.0/12`、`192.168.0.0/16`、`169.254.0.0/16`
/// - IPv6：回环 `::1`、链路本地 `fe80::/10`、唯一本地地址 `fc00::/7`、
///   以及 IPv4 映射地址（`::ffff:a.b.c.d`，按内嵌 IPv4 判断）
pub fn is_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_lan_ipv4(v4),
        IpAddr::V6(v6) => is_lan_ipv6(v6),
    }
}

/// 判断 IPv4 地址是否属于局域网范围。
pub fn is_lan_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10
        || a == 127
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 169 && b == 254)
}

/// 判断 IPv6 地址是否属于局域网范围。
pub fn is_lan_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_lan_ipv4(v4);
    }
    if ip.is_loopback() {
        return true;
    }
    let [first, ..] = ip.segments();
    // fe80::/10 链路本地
    if first & 0xffc0 == 0xfe80 {
        return true;
    }
    // fc00::/7 唯一本地地址
    if first & 0xfe00 == 0xfc00 {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    #[test]
    fn 私有网段被允许() {
        for s in [
            "10.0.0.1",
            "10.255.255.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.0.1",
            "192.168.1.100",
            "192.168.255.255",
            "169.254.1.1",
            "127.0.0.1",
            "127.255.255.254",
        ] {
            assert!(is_lan_ipv4(v4(s)), "{s} 应被允许");
            assert!(is_lan_ip(IpAddr::V4(v4(s))));
        }
    }

    #[test]
    fn 公网与其他保留地址被拒绝() {
        for s in [
            "8.8.8.8",
            "1.1.1.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.167.1.1",
            "192.169.1.1",
            "11.0.0.1",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "169.253.0.1",
        ] {
            assert!(!is_lan_ipv4(v4(s)), "{s} 应被拒绝");
            assert!(!is_lan_ip(IpAddr::V4(v4(s))));
        }
    }

    #[test]
    fn ipv6_局域网范围判断() {
        let ok: [&str; 5] = [
            "::1",
            "fe80::1",
            "febf::abcd",
            "fc00::1",
            "fd12:3456:789a::1",
        ];
        for s in ok {
            let ip: Ipv6Addr = s.parse().unwrap();
            assert!(is_lan_ipv6(ip), "{s} 应被允许");
        }
        let bad: [&str; 4] = ["2001:4860:4860::8888", "2400::1", "fec0::1", "ff02::1"];
        for s in bad {
            let ip: Ipv6Addr = s.parse().unwrap();
            assert!(!is_lan_ipv6(ip), "{s} 应被拒绝");
        }
        // IPv4 映射地址按内嵌 IPv4 判断
        let mapped_private: Ipv6Addr = "::ffff:192.168.1.5".parse().unwrap();
        assert!(is_lan_ipv6(mapped_private));
        let mapped_public: Ipv6Addr = "::ffff:8.8.8.8".parse().unwrap();
        assert!(!is_lan_ipv6(mapped_public));
    }
}
