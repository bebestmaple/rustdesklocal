//! 本机敏感配置保护：使用纯 Rust ChaCha20-Poly1305 加密永久密码、TOTP 密钥与受信任设备令牌，
//! 不依赖任何平台加密 API，可在 Windows / Linux / macOS 使用同一套落盘格式。
//!
//! 密钥保存在与配置文件同目录、同名的 `.key` 文件中（例如 `config.json` 对应
//! `config.key`），密文格式为 `aeadv1:<nonce_hex>:<ciphertext_hex>`。

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::RngCore;
use restdesk_protocol::auth::{from_hex, to_hex};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PREFIX_AEAD: &str = "aeadv1:";
const AEAD_AAD: &[u8] = b"restdesk-local-secret-v1";
const KEY_LEN: usize = 32;
const NONCE_LEN: usize = 12;

/// 敏感配置作用域：当前用户或本机（后台服务与桌面端共享配置使用本机作用域）。
///
/// 该枚举用于区分配置来源与共享范围；加密实现本身不依赖平台作用域。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretScope {
    /// 普通模式的用户配置。
    User,
    /// 后台服务与交互用户共享的配置。
    Machine,
}

/// 由配置文件路径推导同名密钥文件路径（如 `config.json` -> `config.key`）。
pub fn secret_key_path(config_path: &Path) -> PathBuf {
    config_path.with_extension("key")
}

/// 使用指定密钥文件加密敏感字符串；返回可写入 JSON 的 `aeadv1:` 文本。
pub fn protect_secret(plain: &str, key_path: &Path) -> io::Result<String> {
    if plain.is_empty() {
        return Ok(String::new());
    }
    let key = load_or_create_key(key_path)?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plain.as_bytes(),
                aad: AEAD_AAD,
            },
        )
        .map_err(|_| io::Error::other("敏感配置加密失败"))?;
    Ok(format!(
        "{PREFIX_AEAD}{}:{}",
        to_hex(&nonce_bytes),
        to_hex(&ciphertext)
    ))
}

/// 解密 [`protect_secret`] 的输出；非 `aeadv1:` 格式一律返回 `None`。
pub fn unprotect_secret(stored: &str, key_path: &Path) -> Option<String> {
    let stored = stored.trim();
    if stored.is_empty() {
        return Some(String::new());
    }
    let body = stored.strip_prefix(PREFIX_AEAD)?;
    let (nonce_hex, cipher_hex) = body.split_once(':')?;
    let nonce_bytes = from_hex(nonce_hex)?;
    if nonce_bytes.len() != NONCE_LEN {
        return None;
    }
    let ciphertext = from_hex(cipher_hex)?;
    let key = load_key(key_path).ok()?;
    let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &ciphertext,
                aad: AEAD_AAD,
            },
        )
        .ok()?;
    String::from_utf8(plaintext).ok()
}

/// 判断一段存储文本是否为受保护的 `aeadv1:` 密文。
pub fn is_protected(stored: &str) -> bool {
    stored.trim().starts_with(PREFIX_AEAD)
}

fn load_key(key_path: &Path) -> io::Result<[u8; KEY_LEN]> {
    let text = fs::read_to_string(key_path)?;
    parse_key(&text)
}

fn parse_key(text: &str) -> io::Result<[u8; KEY_LEN]> {
    let bytes = from_hex(text.trim())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "密钥文件格式非法"))?;
    if bytes.len() != KEY_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "密钥文件长度非法",
        ));
    }
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// 读取已有密钥文件；不存在时随机生成并原子创建，避免多个进程相互覆盖。
fn load_or_create_key(key_path: &Path) -> io::Result<[u8; KEY_LEN]> {
    if key_path.exists() {
        return load_key_with_retry(key_path);
    }
    if let Some(parent) = key_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut key = [0u8; KEY_LEN];
    rand::thread_rng().fill_bytes(&mut key);
    let hex = to_hex(&key);
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(key_path)
    {
        Ok(mut file) => {
            file.write_all(hex.as_bytes())?;
            file.sync_all()?;
            set_private_permissions(key_path);
            Ok(key)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => load_key_with_retry(key_path),
        Err(e) => Err(e),
    }
}

/// 另一个进程可能刚创建密钥文件但尚未写完，短暂重试读取。
fn load_key_with_retry(key_path: &Path) -> io::Result<[u8; KEY_LEN]> {
    let mut last_err = None;
    for _ in 0..10 {
        match load_key(key_path) {
            Ok(key) => return Ok(key),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("无法读取密钥文件")))
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_key_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!(
                "restdesk-secret-{tag}-{}-{nanos}",
                std::process::id()
            ))
            .with_extension("key")
    }

    #[test]
    fn 空串与受保护格式判断() {
        let key = temp_key_path("empty");
        assert_eq!(protect_secret("", &key).unwrap(), "");
        assert_eq!(unprotect_secret("", &key), Some(String::new()));
        assert!(is_protected("aeadv1:00:00"));
        assert!(!is_protected("dpapi:00"));
        assert!(!is_protected("plain:00"));
        assert!(!is_protected("abcd1234"));
        assert!(unprotect_secret("abcd1234", &key).is_none());
        assert!(unprotect_secret("dpapi:00112233", &key).is_none());
        assert!(unprotect_secret("plain:536563726574", &key).is_none());
        assert!(unprotect_secret("aeadv1:zz:00", &key).is_none());
        assert!(!key.exists(), "空串加密不应创建密钥文件");
    }

    #[test]
    fn 敏感字符串加密后不含明文且可还原() {
        let key_path = temp_key_path("roundtrip");
        let secret = "MyPermanentPassword-123";
        let stored = protect_secret(secret, &key_path).unwrap();
        assert_ne!(stored, secret);
        assert!(!stored.contains(secret));
        assert!(stored.starts_with("aeadv1:"));
        assert!(is_protected(&stored));
        assert!(key_path.exists());
        assert_eq!(
            unprotect_secret(&stored, &key_path).as_deref(),
            Some(secret)
        );
        let _ = fs::remove_file(&key_path);
    }

    #[test]
    fn 相同明文每次加密结果不同且均可还原() {
        let key_path = temp_key_path("nonce");
        let a = protect_secret("same-secret", &key_path).unwrap();
        let b = protect_secret("same-secret", &key_path).unwrap();
        assert_ne!(a, b, "每次加密应使用不同随机 nonce");
        assert_eq!(
            unprotect_secret(&a, &key_path).as_deref(),
            Some("same-secret")
        );
        assert_eq!(
            unprotect_secret(&b, &key_path).as_deref(),
            Some("same-secret")
        );
        let _ = fs::remove_file(&key_path);
    }

    #[test]
    fn 不同密钥文件无法互相解密() {
        let key_a = temp_key_path("key-a");
        let key_b = temp_key_path("key-b");
        let stored = protect_secret("cross-key-secret", &key_a).unwrap();
        protect_secret("warm-up", &key_b).unwrap();
        assert!(unprotect_secret(&stored, &key_b).is_none());
        assert_eq!(
            unprotect_secret(&stored, &key_a).as_deref(),
            Some("cross-key-secret")
        );
        let _ = fs::remove_file(&key_a);
        let _ = fs::remove_file(&key_b);
    }

    #[test]
    fn 密钥文件缺失或损坏无法解密() {
        let key_path = temp_key_path("missing");
        let stored = protect_secret("lost-key", &key_path).unwrap();
        fs::remove_file(&key_path).unwrap();
        assert!(unprotect_secret(&stored, &key_path).is_none());

        fs::write(&key_path, "not-a-key").unwrap();
        assert!(unprotect_secret(&stored, &key_path).is_none());
        let _ = fs::remove_file(&key_path);
    }

    #[test]
    fn 密文格式损坏无法还原() {
        let key_path = temp_key_path("corrupt");
        let stored = protect_secret("secret", &key_path).unwrap();
        assert!(unprotect_secret("aeadv1:00112233", &key_path).is_none());
        assert!(
            unprotect_secret(&format!("{stored}ff"), &key_path).is_none(),
            "密文被篡改时认证应失败"
        );
        let _ = fs::remove_file(&key_path);
    }
}
