//! 设备码的生成、规范化与校验。
//!
//! 设备码为 9 位十进制数字（形如 `123456789`），与 RustDesk 的 ID 展示形式类似，
//! 便于局域网内口头或屏幕共享时人工核对。

use sha2::{Digest, Sha256};

use crate::frame::ProtocolError;

/// 设备码位数。
pub const DEVICE_ID_LEN: usize = 9;

/// 由种子（例如主机名 + 机器标识）稳定派生 9 位设备码。
///
/// 同一台机器在配置丢失时仍可得到相同设备码；不同机器得到相同值仍有 1/9 亿级碰撞概率。
pub fn generate_device_id(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut n: u64 = 0;
    for b in &digest[..8] {
        n = (n << 8) | u64::from(*b);
    }
    let value = 100_000_000u64 + (n % 900_000_000u64);
    format!("{value:09}")
}

/// 随机生成一个 9 位设备码。
pub fn random_device_id() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let value: u32 = rng.gen_range(100_000_000..=999_999_999);
    value.to_string()
}

/// 规范化并校验用户输入或配置中的设备码。
///
/// 允许输入中包含空格和连字符（例如 `123-456-789`），去除后必须恰好是 9 位数字。
pub fn normalize_device_id(input: &str) -> Result<String, ProtocolError> {
    let cleaned: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let valid = cleaned.len() == DEVICE_ID_LEN && cleaned.bytes().all(|b| b.is_ascii_digit());
    if valid {
        Ok(cleaned)
    } else {
        Err(ProtocolError::InvalidDeviceId(input.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 派生设备码稳定且为九位数字() {
        let a = generate_device_id("DESKTOP-ABC|a1b2c3d4");
        let b = generate_device_id("DESKTOP-ABC|a1b2c3d4");
        let c = generate_device_id("DESKTOP-XYZ|a1b2c3d4");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), DEVICE_ID_LEN);
        assert!(a.bytes().all(|b| b.is_ascii_digit()));
        assert!(normalize_device_id(&a).is_ok());
    }

    #[test]
    fn 随机设备码满足格式() {
        for _ in 0..100 {
            let id = random_device_id();
            assert!(normalize_device_id(&id).is_ok(), "非法设备码: {id}");
            assert!(id.as_bytes()[0] != b'0');
        }
    }

    #[test]
    fn 规范化允许空格与连字符() {
        assert_eq!(normalize_device_id("123456789").unwrap(), "123456789");
        assert_eq!(normalize_device_id(" 123-456-789 ").unwrap(), "123456789");
        assert_eq!(normalize_device_id("12 34 56 789").unwrap(), "123456789");
    }

    #[test]
    fn 非法设备码被拒绝() {
        for bad in [
            "",
            "12345678",
            "1234567890",
            "12345678a",
            "12345-6789x",
            "abcdefghi",
        ] {
            assert!(normalize_device_id(bad).is_err(), "应被拒绝: {bad}");
        }
    }
}
