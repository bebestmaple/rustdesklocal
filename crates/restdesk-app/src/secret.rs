//! 本机敏感配置保护：Windows 下使用 DPAPI（当前用户作用域）加密永久密码等敏感字段。
//!
//! 说明：这不是 RustDesk 的现有实现（RustDesk 的历史实现曾被 CVE 指出可逆存储/弱哈希问题），
//! 这里作为本项目的安全改进，避免配置文件里出现明文密码；非 Windows 目标仅做可逆编码占位，
//! 项目实际仅支持 Windows。

use restdesk_protocol::auth::{from_hex, to_hex};

const PREFIX_DPAPI: &str = "dpapi:";
const PREFIX_PLAIN: &str = "plain:";

/// 加密敏感字符串，返回可写入 JSON 的文本。
pub fn protect_secret(plain: &str) -> String {
    if plain.is_empty() {
        return String::new();
    }
    #[cfg(windows)]
    {
        if let Some(blob) = dpapi_protect(plain.as_bytes()) {
            return format!("{PREFIX_DPAPI}{}", to_hex(&blob));
        }
        log::warn!("DPAPI 加密失败，退回本机混淆存储（不推荐）");
    }
    format!("{PREFIX_PLAIN}{}", to_hex(plain.as_bytes()))
}

/// 解密 [`protect_secret`] 的输出；无法解密（例如配置被拷贝到其他 Windows 账户）时返回 `None`。
pub fn unprotect_secret(stored: &str) -> Option<String> {
    let stored = stored.trim();
    if stored.is_empty() {
        return Some(String::new());
    }
    if let Some(hex) = stored.strip_prefix(PREFIX_DPAPI) {
        let blob = from_hex(hex)?;
        #[cfg(windows)]
        {
            return dpapi_unprotect(&blob).and_then(|bytes| String::from_utf8(bytes).ok());
        }
        #[cfg(not(windows))]
        {
            let _ = blob;
            return None;
        }
    }
    if let Some(hex) = stored.strip_prefix(PREFIX_PLAIN) {
        return from_hex(hex).and_then(|b| String::from_utf8(b).ok());
    }
    None
}

/// 判断一段存储文本是否为受保护格式（用于兼容旧版明文配置迁移）。
pub fn is_protected(stored: &str) -> bool {
    let s = stored.trim();
    s.starts_with(PREFIX_DPAPI) || s.starts_with(PREFIX_PLAIN)
}

#[cfg(windows)]
fn dpapi_protect(data: &[u8]) -> Option<Vec<u8>> {
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData,
    };

    let mut input = data.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: input.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    // SAFETY: 输入/输出 blob 均指向本函数内有效内存；成功后由 LocalFree 释放系统分配的缓冲区。
    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            ptr::null(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 || out_blob.pbData.is_null() {
        return None;
    }
    // SAFETY: out_blob 由 DPAPI 分配，长度由 cbData 给出。
    let out = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) }
        .to_vec();
    unsafe {
        LocalFree(out_blob.pbData as *mut core::ffi::c_void);
    }
    Some(out)
}

#[cfg(windows)]
fn dpapi_unprotect(blob: &[u8]) -> Option<Vec<u8>> {
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptUnprotectData,
    };

    let mut input = blob.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: input.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let mut descr = ptr::null_mut();
    // SAFETY: 输入/输出 blob 均指向本函数内有效内存；descr 由系统分配并需要 LocalFree。
    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            &mut descr,
            ptr::null(),
            ptr::null(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if !descr.is_null() {
        unsafe {
            LocalFree(descr as *mut core::ffi::c_void);
        }
    }
    if ok == 0 || out_blob.pbData.is_null() {
        return None;
    }
    // SAFETY: out_blob 由 DPAPI 分配，长度由 cbData 给出。
    let out = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) }
        .to_vec();
    unsafe {
        LocalFree(out_blob.pbData as *mut core::ffi::c_void);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 空串与受保护格式判断() {
        assert_eq!(protect_secret(""), "");
        assert_eq!(unprotect_secret(""), Some(String::new()));
        assert!(is_protected("dpapi:00"));
        assert!(is_protected("plain:00"));
        assert!(!is_protected("abcd1234"));
        assert!(unprotect_secret("abcd1234").is_none());
        assert!(unprotect_secret("dpapi:zz").is_none());
    }

    #[test]
    fn 敏感字符串加密后不含明文且可还原() {
        let secret = "MyPermanentPassword-123";
        let stored = protect_secret(secret);
        assert_ne!(stored, secret);
        assert!(!stored.contains(secret));
        assert!(is_protected(&stored));
        assert_eq!(unprotect_secret(&stored).as_deref(), Some(secret));
    }

    #[test]
    fn 相同明文每次加密结果不同且均可还原() {
        #[cfg(windows)]
        {
            let a = protect_secret("same-secret");
            let b = protect_secret("same-secret");
            assert_ne!(a, b, "DPAPI 每次应使用不同随机盐");
            assert_eq!(unprotect_secret(&a).as_deref(), Some("same-secret"));
            assert_eq!(unprotect_secret(&b).as_deref(), Some("same-secret"));
        }
    }

    #[test]
    fn 损坏密文无法还原() {
        assert!(unprotect_secret("dpapi:00112233").is_none());
    }
}