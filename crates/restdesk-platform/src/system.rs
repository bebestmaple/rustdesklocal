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
    fn 默认接收目录以_rustdesklocal_结尾() {
        let dir = default_receive_dir();
        assert_eq!(
            dir.file_name().and_then(|s| s.to_str()),
            Some("RustDeskLocal")
        );
        assert!(dir.is_absolute(), "接收目录应为绝对路径: {dir:?}");
    }
}
