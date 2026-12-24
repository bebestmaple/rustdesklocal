//! 挑战响应鉴权：基于 HMAC-SHA256。
//!
//! 约定：`hmac_hex = HMAC-SHA256(key = 访问密码的 UTF-8 字节, message = nonce 十六进制字符串的 UTF-8 字节)`。
//! 被控端在握手阶段下发随机 nonce，主控端回传 HMAC 结果，
//! 这样口令本身不会在网络上明文出现，每次握手的响应也不同（防重放）。

use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// 挑战随机数字节数。
pub const NONCE_BYTES: usize = 16;

/// 生成指定字节数的随机十六进制字符串（小写）。
pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    to_hex(&buf)
}

/// 计算字符串 UTF-8 字节的 SHA-256 小写十六进制摘要（用于受信任设备令牌哈希）。
pub fn sha256_hex(text: &str) -> String {
    use sha2::Digest;
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    to_hex(&hasher.finalize())
}

/// 将字节编码为小写十六进制字符串。
pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// 将十六进制字符串解码为字节；非法字符或奇数长度返回 `None`。
pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_val(pair[0])?;
        let lo = hex_val(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// 计算挑战响应的 HMAC-SHA256（小写十六进制）。
pub fn compute_hmac_hex(password: &str, nonce_hex: &str) -> String {
    // HMAC 允许任意长度密钥，这里不会失败
    let mut mac = HmacSha256::new_from_slice(password.as_bytes()).expect("HMAC 密钥长度无限制");
    mac.update(nonce_hex.as_bytes());
    to_hex(&mac.finalize().into_bytes())
}

/// 常量时间比较两个字符串（避免按字节短路比较带来的时序泄露）。
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    let max_len = a.len().max(b.len());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..max_len {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= x ^ y;
    }
    diff == 0
}

/// 校验口令：根据口令与 nonce 重新计算 HMAC 并与客户端提交值做常量时间比较。
pub fn verify_hmac(password: &str, nonce_hex: &str, submitted_hex: &str) -> bool {
    let expected = compute_hmac_hex(password, nonce_hex);
    constant_time_eq(&expected, submitted_hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 十六进制编解码往返() {
        for len in [0usize, 1, 2, 15, 16, 32] {
            let hex = random_hex(len);
            assert_eq!(hex.len(), len * 2);
            let bytes = from_hex(&hex).unwrap();
            assert_eq!(bytes.len(), len);
            assert_eq!(to_hex(&bytes), hex);
        }
        assert_eq!(to_hex(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(from_hex("000FA5ff").unwrap(), vec![0x00, 0x0f, 0xa5, 0xff]);
    }

    #[test]
    fn 非法十六进制返回_none() {
        assert_eq!(from_hex("abc"), None); // 奇数长度
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex("0g"), None);
    }

    #[test]
    fn 随机数不重复() {
        let a = random_hex(NONCE_BYTES);
        let b = random_hex(NONCE_BYTES);
        assert_eq!(a.len(), NONCE_BYTES * 2);
        assert_ne!(a, b);
    }

    #[test]
    fn hmac_符合标准测试向量() {
        // RFC 4231 Test Case 2 的变体：key="Jefe", data="what do ya want for nothing?"
        let mac = compute_hmac_hex("Jefe", "what do ya want for nothing?");
        assert_eq!(
            mac,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn 口令与随机数都影响结果() {
        let h1 = compute_hmac_hex("123456", "aabb");
        let h2 = compute_hmac_hex("123457", "aabb");
        let h3 = compute_hmac_hex("123456", "aabc");
        assert_ne!(h1, h2);
        assert_ne!(h1, h3);
        assert_eq!(h1.len(), 64);
    }

    #[test]
    fn 校验逻辑正确() {
        let nonce = random_hex(NONCE_BYTES);
        let good = compute_hmac_hex("880012", &nonce);
        assert!(verify_hmac("880012", &nonce, &good));
        assert!(!verify_hmac("880013", &nonce, &good));
        assert!(!verify_hmac("880012", &random_hex(NONCE_BYTES), &good));
        assert!(!verify_hmac("880012", &nonce, ""));
        assert!(!verify_hmac("880012", &nonce, &format!("{good}00")));
    }

    #[test]
    fn 常量时间比较覆盖不同长度() {
        assert!(constant_time_eq("", ""));
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
        assert!(!constant_time_eq("", "a"));
    }
}
