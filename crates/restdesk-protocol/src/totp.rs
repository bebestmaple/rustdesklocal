//! 双重认证（2FA）时间型一次性密码（TOTP，RFC 6238 / RFC 4226）。
//!
//! 被控端启用双重认证后，主控端除访问密码外还需提交 6 位动态验证码；
//! 密钥以 Base32 文本形式保存，兼容常见身份验证器应用。

use hmac::{Hmac, Mac};
use rand::RngCore;
use sha1::Sha1;

type HmacSha1 = Hmac<Sha1>;

/// TOTP 时间步长（秒）。
pub const TOTP_PERIOD_SECS: u64 = 30;

/// 验证码位数。
pub const TOTP_DIGITS: u32 = 6;

/// 密钥字节数（160 位，符合 RFC 4226 推荐值）。
pub const TOTP_SECRET_BYTES: usize = 20;

const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// 生成随机 Base32 密钥（无填充、大写）。
pub fn generate_secret() -> String {
    let mut buf = [0u8; TOTP_SECRET_BYTES];
    rand::thread_rng().fill_bytes(&mut buf);
    base32_encode(&buf)
}

/// Base32 编码（RFC 4648，无 `=` 填充）。
pub fn base32_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() * 8 + 4) / 5);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for &b in data {
        buffer = (buffer << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(BASE32_ALPHABET[((buffer >> bits) & 0x1f) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(BASE32_ALPHABET[((buffer << (5 - bits)) & 0x1f) as usize] as char);
    }
    out
}

/// Base32 解码：忽略大小写、空格、连字符与 `=` 填充；非法字符返回 `None`。
pub fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for ch in text.chars() {
        if ch == '=' || ch == ' ' || ch == '-' {
            continue;
        }
        let upper = ch.to_ascii_uppercase();
        let value = BASE32_ALPHABET.iter().position(|&c| c == upper as u8)? as u32;
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

/// 计算 HOTP 动态截断值（RFC 4226）。
pub fn hotp(secret: &[u8], counter: u64, digits: u32) -> String {
    let mut mac = HmacSha1::new_from_slice(secret).expect("HMAC 密钥长度无限制");
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[digest.len() - 1] & 0x0f) as usize;
    let binary = ((digest[offset] & 0x7f) as u32) << 24
        | (digest[offset + 1] as u32) << 16
        | (digest[offset + 2] as u32) << 8
        | digest[offset + 3] as u32;
    let modulo = 10u32.pow(digits);
    format!("{:0width$}", binary % modulo, width = digits as usize)
}

/// 根据 Unix 秒时间戳计算 TOTP 验证码；密钥非法返回 `None`。
pub fn totp_code(secret_base32: &str, unix_secs: u64) -> Option<String> {
    let key = base32_decode(secret_base32)?;
    if key.is_empty() {
        return None;
    }
    Some(hotp(&key, unix_secs / TOTP_PERIOD_SECS, TOTP_DIGITS))
}

/// 校验主控端提交的 TOTP 验证码（允许前后各 1 个时间步长偏差）。
pub fn verify_totp_code(secret_base32: &str, submitted: &str, unix_secs: u64) -> bool {
    let code: String = submitted
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if code.len() != TOTP_DIGITS as usize || !code.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    let Some(key) = base32_decode(secret_base32) else {
        return false;
    };
    if key.is_empty() {
        return false;
    }
    let counter = unix_secs / TOTP_PERIOD_SECS;
    for delta in [-1i64, 0, 1] {
        let Some(c) = counter.checked_add_signed(delta) else {
            continue;
        };
        let expected = hotp(&key, c, TOTP_DIGITS);
        if crate::auth::constant_time_eq(&expected, &code) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base32_编解码往返() {
        let raw = b"12345678901234567890";
        let encoded = base32_encode(raw);
        assert_eq!(encoded, "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(base32_decode(&encoded).unwrap(), raw);
        assert_eq!(base32_decode(&encoded.to_lowercase()).unwrap(), raw);
        assert!(base32_decode("invalid!").is_none());
    }

    #[test]
    fn totp_符合_rfc6238_标准向量() {
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        // RFC 6238 使用 8 位验证码，这里取后 6 位
        let full = totp_code(secret, 59).unwrap();
        assert_eq!(full, "287082");
        let key = base32_decode(secret).unwrap();
        assert_eq!(hotp(&key, 1, 8), "94287082");
    }

    #[test]
    fn 验证码校验允许时间漂移并拒绝错误值() {
        let secret = generate_secret();
        let now = 1_700_000_000u64;
        let code = totp_code(&secret, now).unwrap();
        assert_eq!(code.len(), 6);
        assert!(verify_totp_code(&secret, &code, now));
        assert!(verify_totp_code(&secret, &code, now + TOTP_PERIOD_SECS));
        assert!(!verify_totp_code(
            &secret,
            &code,
            now + TOTP_PERIOD_SECS * 2
        ));
        assert!(verify_totp_code(
            &secret,
            &code,
            now.saturating_sub(TOTP_PERIOD_SECS)
        ));
        assert!(!verify_totp_code(&secret, "000000", now));
        assert!(!verify_totp_code(&secret, "abc", now));
    }
}
