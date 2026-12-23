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
}