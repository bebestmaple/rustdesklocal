//! 传入会话期间移除桌面壁纸（参照 RustDesk 的 `allow-remove-wallpaper`）。
//!
//! RustDesk 在 Windows 上通过 `WallPaperRemover` 记录当前壁纸路径并将桌面壁纸清空为纯色，
//! 当最后一个远程桌面会话结束时恢复原壁纸（见 `src/platform/windows.rs`）。
//! 本模块使用相同的行为：优先调用 `SystemParametersInfoW(SPI_GETDESKWALLPAPER)` 读取当前壁纸，
//! 失败或无结果时回退读取当前用户注册表 `BackgroundHistoryPath0`；移除前保存路径，恢复时写回。

use crate::PlatformError;

#[cfg(windows)]
mod imp {
    use super::PlatformError;
    use std::sync::Mutex;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETDESKWALLPAPER, SPI_SETDESKWALLPAPER, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE,
        SystemParametersInfoW,
    };

    /// 当前已保存的原壁纸路径；`Some` 表示当前处于“已移除壁纸”状态。
    static SAVED_WALLPAPER: Mutex<Option<String>> = Mutex::new(None);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn current_wallpaper() -> Option<String> {
        let mut buf = [0u16; 520];
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETDESKWALLPAPER,
                buf.len() as u32,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                0,
            )
        };
        if ok == 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }

    /// 读取当前用户注册表中记录的最近壁纸路径（RustDesk 优先读该值）。
    fn registry_wallpaper() -> Option<String> {
        let subkey = wide(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Wallpapers");
        let value_name = wide("BackgroundHistoryPath0");
        let mut key: HKEY = std::ptr::null_mut();
        let rc =
            unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut key) };
        if rc != 0 {
            return None;
        }
        let mut data = vec![0u16; 520];
        let mut size = (data.len() * std::mem::size_of::<u16>()) as u32;
        let mut ty = 0u32;
        let rc = unsafe {
            RegQueryValueExW(
                key,
                value_name.as_ptr(),
                std::ptr::null(),
                &mut ty,
                data.as_mut_ptr() as *mut u8,
                &mut size,
            )
        };
        unsafe {
            RegCloseKey(key);
        }
        if rc != 0 {
            return None;
        }
        let count = (size as usize / std::mem::size_of::<u16>()).min(data.len());
        let end = data[..count].iter().position(|&c| c == 0).unwrap_or(count);
        Some(String::from_utf16_lossy(&data[..end]))
    }

    fn set_wallpaper(path: &str) -> Result<(), PlatformError> {
        let path = wide(path);
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_SETDESKWALLPAPER,
                0,
                path.as_ptr() as *mut core::ffi::c_void,
                SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
            )
        };
        if ok == 0 {
            return Err(PlatformError::Api(
                "SystemParametersInfoW(SPI_SETDESKWALLPAPER) 调用失败".into(),
            ));
        }
        Ok(())
    }

    pub fn support() -> bool {
        current_wallpaper().map(|p| !p.is_empty()).unwrap_or(false)
            || registry_wallpaper().is_some_and(|p| !p.is_empty())
    }

    pub fn remove() -> Result<(), PlatformError> {
        let mut saved = SAVED_WALLPAPER.lock().unwrap_or_else(|e| e.into_inner());
        // 多个接入会话共用同一份移除状态（参照 RustDesk 的 WALLPAPER_REMOVER 只创建一次）
        if saved.is_some() {
            return Ok(());
        }
        let current = current_wallpaper().filter(|p| !p.is_empty());
        let old_path = match current {
            Some(p) => p,
            None => registry_wallpaper()
                .filter(|p| !p.is_empty())
                .ok_or_else(|| PlatformError::Api("当前桌面已是纯色，无需移除壁纸".into()))?,
        };
        set_wallpaper("")?;
        *saved = Some(old_path);
        log::info!("传入会话已移除桌面壁纸");
        Ok(())
    }

    pub fn restore() {
        let old = SAVED_WALLPAPER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(path) = old {
            if let Err(e) = set_wallpaper(&path) {
                log::warn!("恢复桌面壁纸失败: {e}");
            } else {
                log::info!("传入会话结束，已恢复桌面壁纸");
            }
        }
    }

    pub fn is_removed() -> bool {
        SAVED_WALLPAPER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

#[cfg(not(windows))]
mod imp {
    use super::PlatformError;

    pub fn support() -> bool {
        false
    }

    pub fn remove() -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("移除桌面壁纸"))
    }

    pub fn restore() {}

    pub fn is_removed() -> bool {
        false
    }
}

/// 当前平台是否支持在传入会话期间移除桌面壁纸。
pub fn support_remove_wallpaper() -> bool {
    imp::support()
}

/// 移除当前桌面壁纸并保存原路径（重复调用安全；已处于移除状态时直接返回成功）。
pub fn remove_desktop_wallpaper() -> Result<(), PlatformError> {
    imp::remove()
}

/// 恢复被 [`remove_desktop_wallpaper`] 移除的桌面壁纸（未移除时无操作）。
pub fn restore_desktop_wallpaper() {
    imp::restore()
}

/// 当前是否处于已移除桌面壁纸状态。
pub fn is_desktop_wallpaper_removed() -> bool {
    imp::is_removed()
}
