//! 系统辅助函数：主机名、操作系统标识、DPI 感知初始化。

/// 返回本机主机名（用于界面展示与设备码派生）。
pub fn hostname() -> String {
    // Windows 下 COMPUTERNAME 总是存在；其他系统回退到 HOSTNAME
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return v;
            }
        }
    }
    "UnknownHost".to_string()
}

/// 当前操作系统标识（用于发现报文与日志）。
pub fn os_name() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    }
}

/// 被控端接收文件的默认保存目录（`<用户目录>/Downloads/RustDeskLocal`）。
///
/// 找不到用户目录时回退到系统临时目录下的 `RustDeskLocal`。
pub fn default_receive_dir() -> std::path::PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from));
    match home {
        Some(home) if !home.as_os_str().is_empty() => home.join("Downloads").join("RustDeskLocal"),
        _ => std::env::temp_dir().join("RustDeskLocal"),
    }
}

/// 主控端会话录制的默认保存目录（`<用户目录>/Videos/RustDeskLocal`）。
///
/// 找不到用户目录时回退到系统临时目录下的 `RustDeskLocal`。
pub fn default_recording_dir() -> std::path::PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(std::path::PathBuf::from));
    match home {
        Some(home) if !home.as_os_str().is_empty() => home.join("Videos").join("RustDeskLocal"),
        _ => std::env::temp_dir().join("RustDeskLocal"),
    }
}

/// 生成录制文件名使用的本地时间戳（`YYYYMMDDHHMMSSmmm`）。
///
/// Windows 使用系统本地时间（与用户桌面时间一致）；其他平台回退为 Unix 秒数。
#[cfg(windows)]
pub fn local_recording_timestamp() -> String {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;

    let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
    // SAFETY: GetLocalTime 只写入调用方提供的 SYSTEMTIME，不保留指针。
    unsafe { GetLocalTime(&mut st) };
    format!(
        "{:04}{:02}{:02}{:02}{:02}{:02}{:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

/// 生成录制文件名使用的本地时间戳（非 Windows 回退为 Unix 秒数）。
#[cfg(not(windows))]
pub fn local_recording_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{secs:010}")
}

/// 让当前线程附着到系统当前输入桌面（锁屏/登录/UAC 安全桌面）。
///
/// 非 Windows 平台返回 `false`；无权限或桌面未变化也返回 `false`。
pub fn select_input_desktop() -> bool {
    #[cfg(windows)]
    {
        crate::windows::select_input_desktop()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 锁定当前活动会话的工作站。
pub fn lock_workstation() -> Result<(), String> {
    #[cfg(windows)]
    {
        crate::windows::lock_workstation()
    }
    #[cfg(not(windows))]
    {
        Err("当前平台不支持锁定工作站".to_string())
    }
}

/// 阻止或恢复本机用户输入（参照 RustDesk `platform::block_input`，仅 Windows 支持）。
pub fn block_input(enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        crate::windows::block_input(enabled)
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Err("当前平台不支持阻止用户输入".to_string())
    }
}

/// 强制重启本机（需要管理员/SYSTEM 权限）。
pub fn restart_workstation() -> Result<(), String> {
    #[cfg(windows)]
    {
        crate::windows::restart_workstation()
    }
    #[cfg(not(windows))]
    {
        Err("当前平台不支持重启系统".to_string())
    }
}

/// 后台服务模式下的默认接收目录。
///
/// SYSTEM 账户的 `USERPROFILE` 指向系统配置目录，写到公共下载目录才能被交互用户看到。
pub fn service_receive_dir() -> std::path::PathBuf {
    let base = std::env::var_os("PUBLIC")
        .map(std::path::PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Users\Public"));
    base.join("Downloads").join("RustDeskLocal")
}

/// 后台服务模式下的默认录像目录。
///
/// 与 RustDesk 服务端录制一致，SYSTEM 账户下把录像写到安装数据目录
/// `ProgramData\RustDeskLocal\recording`，避免落到 SYSTEM 的私有用户目录。
pub fn service_recording_dir() -> std::path::PathBuf {
    let base = std::env::var_os("ProgramData")
        .map(std::path::PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| {
            let drive = std::env::var_os("SystemDrive")
                .map(std::path::PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::PathBuf::from(r"C:\"));
            drive.join("ProgramData")
        });
    base.join("RustDeskLocal").join("recording")
}

/// 让当前进程感知高 DPI（每个显示器独立缩放）。
///
/// 必须在创建任何窗口、获取屏幕尺寸之前调用。重复调用是安全的。
pub fn enable_dpi_awareness() {
    #[cfg(windows)]
    {
        crate::windows::enable_dpi_awareness();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 主机名非空且与平台一致() {
        let h = hostname();
        assert!(!h.is_empty());
        assert!(!h.contains('\n'));
        let os = os_name();
        assert!(["windows", "macos", "linux", "unknown"].contains(&os));
        if cfg!(windows) {
            assert_eq!(os, "windows");
        }
    }

    #[test]
    fn dpi_初始化可重复调用() {
        enable_dpi_awareness();
        enable_dpi_awareness();
    }

    #[test]
    fn 桌面与系统动作函数可安全调用() {
        // 普通进程下桌面未变化，返回 false；锁屏/重启不在单测里执行
        let _ = select_input_desktop();
        #[cfg(not(windows))]
        assert!(lock_workstation().is_err());
        assert!(service_receive_dir().is_absolute());
        assert_eq!(
            service_receive_dir().file_name().and_then(|s| s.to_str()),
            Some("RustDeskLocal")
        );
    }

    #[test]
    fn 默认接收目录以_rustdesklocal_结尾() {
        let dir = default_receive_dir();
        assert_eq!(
            dir.file_name().and_then(|s| s.to_str()),
            Some("RustDeskLocal")
        );
        assert!(dir.is_absolute(), "接收目录应为绝对路径: {dir:?}");
    }

    #[test]
    fn 服务模式录像目录位于_programdata_下() {
        let dir = service_recording_dir();
        if cfg!(windows) {
            assert!(dir.is_absolute(), "服务录像目录应为绝对路径: {dir:?}");
            assert_eq!(dir.file_name().and_then(|s| s.to_str()), Some("recording"));
            assert_eq!(
                dir.parent()
                    .and_then(|s| s.file_name())
                    .and_then(|s| s.to_str()),
                Some("RustDeskLocal")
            );
        }
    }

    #[test]
    fn 默认录制目录与本地时间戳格式正确() {
        let dir = default_recording_dir();
        assert_eq!(
            dir.file_name().and_then(|s| s.to_str()),
            Some("RustDeskLocal")
        );
        assert!(dir.is_absolute(), "录制目录应为绝对路径: {dir:?}");
        if cfg!(windows) {
            assert_eq!(
                dir.parent()
                    .and_then(|s| s.file_name())
                    .and_then(|s| s.to_str()),
                Some("Videos")
            );
            let stamp = local_recording_timestamp();
            assert_eq!(stamp.len(), 17, "时间戳应为 YYYYMMDDHHMMSSmmm: {stamp}");
            assert!(stamp.chars().all(|c| c.is_ascii_digit()));
        }
    }
}
