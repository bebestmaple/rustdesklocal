//! ID 白名单匹配（照搬 RustDesk `check_id_whitelist` / `id_whitelist_allows`）。
//!
//! 白名单为空时允许所有客户端；非空时按不区分大小写的通配符匹配对端上报的设备码：
//! `*` 匹配任意数量字符（含空串），`?` 匹配恰好一个字符。
//! 参照 RustDesk，对端设备码若带 `@服务器` 后缀（例如跨服务器场景），
//! 除完整形式外还会用 `@` 之前的裸设备码参与匹配。

/// 清理 ID 白名单条目：去除首尾空白并丢弃空项。
pub fn normalize_id_whitelist(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// 判断客户端上报的设备码是否被 ID 白名单允许。
///
/// 白名单为空（或仅包含空白项）时允许所有客户端，与 RustDesk 行为一致。
pub fn id_whitelist_allows(whitelist: &[String], my_id: &str) -> bool {
    let entries: Vec<&str> = whitelist
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if entries.is_empty() {
        return true;
    }
    let bare_id = my_id.split('@').next().unwrap_or(my_id);
    entries
        .iter()
        .any(|pattern| wildcard_match(pattern, my_id) || wildcard_match(pattern, bare_id))
}

/// 简单 glob 匹配：`*` 匹配任意序列，`?` 匹配单个字符；大小写不敏感。
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.trim().to_lowercase().chars().collect();
    let t: Vec<char> = text.trim().to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi + 1, ti));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn 空白名单允许所有客户端() {
        assert!(id_whitelist_allows(&[], "123456789"));
        assert!(normalize_id_whitelist(&list(&["", "  "])).is_empty());
        assert!(id_whitelist_allows(&list(&["", "  "]), "123456789"));
        assert_eq!(
            normalize_id_whitelist(&list(&[" 123456789 ", "", "abc*"])),
            vec!["123456789", "abc*"]
        );
    }

    #[test]
    fn 白名单精确匹配与拒绝() {
        assert!(id_whitelist_allows(&list(&["123456789"]), "123456789"));
        assert!(!id_whitelist_allows(&list(&["123456789"]), "987654321"));
        assert!(id_whitelist_allows(
            &list(&["111111111", "123456789", "222222222"]),
            "123456789"
        ));
    }

    #[test]
    fn 跨服务器设备码同时匹配裸设备码与完整形式() {
        assert!(id_whitelist_allows(
            &list(&["123456789"]),
            "123456789@example.com:21116"
        ));
        assert!(id_whitelist_allows(
            &list(&["123456789"]),
            "123456789@wss://example.com:21118/ws/id"
        ));
        assert!(!id_whitelist_allows(
            &list(&["123456789"]),
            "987654321@example.com:21116"
        ));
        assert!(id_whitelist_allows(
            &list(&["123456789@example.com:21116"]),
            "123456789@example.com:21116"
        ));
        assert!(!id_whitelist_allows(
            &list(&["123456789@example.com:21116"]),
            "123456789@other.com:21116"
        ));
        assert!(!id_whitelist_allows(
            &list(&["123456789@example.com:21116"]),
            "123456789"
        ));
    }

    #[test]
    fn 支持通配符且大小写不敏感() {
        assert!(wildcard_match("abc*", "abcdef"));
        assert!(wildcard_match("abc*", "ABCdef"));
        assert!(wildcard_match("a?c", "abc"));
        assert!(!wildcard_match("a?c", "ac"));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("  123456789 ", "123456789"));
        assert!(id_whitelist_allows(&list(&["abc*"]), "abcdef"));
        assert!(id_whitelist_allows(
            &list(&["abc*"]),
            "abcdef@example.com:21116"
        ));
        assert!(id_whitelist_allows(
            &list(&["*"]),
            "123456789@example.com:21116"
        ));
        assert!(id_whitelist_allows(&list(&["12?45*"]), "123456789"));
        assert!(!id_whitelist_allows(&list(&["12?45*"]), "12456789"));
    }
}
