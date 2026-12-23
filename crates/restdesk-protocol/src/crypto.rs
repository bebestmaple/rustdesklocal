//! 传输加密协商与密钥派生。
//!
//! 设计目标：在挑战响应认证通过后，双方用“访问密码 + 双方随机数”派生两条独立的
//! ChaCha20-Poly1305 会话密钥（主控端→被控端、被控端→主控端各一条），之后所有
//! 非握手帧均加密并认证帧类型，防止局域网内窃听与篡改。

use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// 单条会话密钥长度（32 字节，ChaCha20-Poly1305）。
pub const SESSION_KEY_LEN: usize = 32;
/// 一次派生产出的密钥总长度：两条方向密钥。
pub const SESSION_KEYS_LEN: usize = SESSION_KEY_LEN * 2;
/// 密钥派生用途标识。
const HKDF_INFO: &[u8] = b"restdesk-e2e-v1";

/// 传输加密设置（主控端与被控端各自配置，握手时协商）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncryptionMode {
    /// 关闭传输加密（明文传输，仅建议在完全可信的隔离网络使用）
    Off,
    /// 优先加密：对端支持则加密，对端关闭则退回明文
    #[default]
    Preferred,
    /// 强制加密：对端关闭时直接拒绝连接
    Required,
}

impl EncryptionMode {
    /// 是否要求必须加密。
    pub fn is_required(self) -> bool {
        matches!(self, Self::Required)
    }

    /// 是否允许明文（关闭或优先）。
    pub fn allows_plaintext(self) -> bool {
        !self.is_required()
    }

    /// 面向用户的中文名称。
    pub fn zh_name(self) -> &'static str {
        match self {
            Self::Off => "关闭（明文）",
            Self::Preferred => "优先加密",
            Self::Required => "强制加密",
        }
    }
}

/// 协商错误：双方的加密要求冲突。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncryptionMismatch;

/// 协商最终是否启用加密。
///
/// 规则：
/// - 任意一方为 `Required`，另一方为 `Off` → 冲突；
/// - 双方都不为 `Off`（均为 `Preferred`/`Required`）→ 启用；
/// - 其余情况（任一方为 `Off` 且没人强制）→ 退回明文。
pub fn negotiate_encryption(
    host: EncryptionMode,
    client: EncryptionMode,
) -> Result<bool, EncryptionMismatch> {
    if (host.is_required() && client == EncryptionMode::Off)
        || (client.is_required() && host == EncryptionMode::Off)
    {
        return Err(EncryptionMismatch);
    }
    Ok(host != EncryptionMode::Off && client != EncryptionMode::Off)
}

/// 由访问密码与双方随机数派生两条方向密钥。
///
/// 返回 `(主控端→被控端密钥, 被控端→主控端密钥)`。
pub fn derive_session_keys(
    password: &str,
    host_nonce: &str,
    client_nonce: &str,
) -> ([u8; SESSION_KEY_LEN], [u8; SESSION_KEY_LEN]) {
    // salt 混入双方随机数与方向隔离标签，防止跨会话重放
    let salt = format!("{host_nonce}:{client_nonce}");
    let hk = Hkdf::<Sha256>::new(Some(salt.as_bytes()), password.as_bytes());
    let mut okm = [0u8; SESSION_KEYS_LEN];
    hk.expand(HKDF_INFO, &mut okm)
        .expect("32/64 字节在 HKDF-SHA256 输出上限内");
    let mut c2h = [0u8; SESSION_KEY_LEN];
    let mut h2c = [0u8; SESSION_KEY_LEN];
    c2h.copy_from_slice(&okm[..SESSION_KEY_LEN]);
    h2c.copy_from_slice(&okm[SESSION_KEY_LEN..]);
    (c2h, h2c)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 加密模式中文名与属性() {
        assert_eq!(EncryptionMode::default(), EncryptionMode::Preferred);
        assert!(EncryptionMode::Required.is_required());
        assert!(!EncryptionMode::Required.allows_plaintext());
        assert!(EncryptionMode::Off.allows_plaintext());
        assert!(EncryptionMode::Preferred.allows_plaintext());
        for m in [
            EncryptionMode::Off,
            EncryptionMode::Preferred,
            EncryptionMode::Required,
        ] {
            assert!(!m.zh_name().is_empty());
            let back: EncryptionMode =
                serde_json::from_slice(&serde_json::to_vec(&m).unwrap()).unwrap();
            assert_eq!(back, m);
        }
    }

    #[test]
    fn 加密协商矩阵() {
        use EncryptionMode::*;
        // 双方都不为 Off：启用加密
        assert_eq!(negotiate_encryption(Preferred, Preferred), Ok(true));
        assert_eq!(negotiate_encryption(Preferred, Required), Ok(true));
        assert_eq!(negotiate_encryption(Required, Preferred), Ok(true));
        assert_eq!(negotiate_encryption(Required, Required), Ok(true));
        // 一方 Off、没有强制要求：明文
        assert_eq!(negotiate_encryption(Off, Off), Ok(false));
        assert_eq!(negotiate_encryption(Off, Preferred), Ok(false));
        assert_eq!(negotiate_encryption(Preferred, Off), Ok(false));
        // 强制要求 vs 关闭：冲突
        assert_eq!(negotiate_encryption(Required, Off), Err(EncryptionMismatch));
        assert_eq!(negotiate_encryption(Off, Required), Err(EncryptionMismatch));
    }

    #[test]
    fn 密钥派生确定且方向隔离() {
        let (a1, b1) = derive_session_keys("secret", "h1", "c1");
        let (a2, b2) = derive_session_keys("secret", "h1", "c1");
        assert_eq!(a1, a2);
        assert_eq!(b1, b2);
        assert_ne!(a1, b1, "两条方向密钥必须不同");
        // 任一输入变化都会改变密钥
        let (a3, _) = derive_session_keys("secret2", "h1", "c1");
        let (a4, _) = derive_session_keys("secret", "h2", "c1");
        let (a5, _) = derive_session_keys("secret", "h1", "c2");
        for k in [a3, a4, a5] {
            assert_ne!(k, a1);
        }
    }
}
