//! 系统集成：开机自启（注册表 Run 项）、Windows 防火墙一键放行与系统托盘图标。
//!
//! 所有对外函数在非 Windows 平台给出安全降级（返回未启用或明确错误），
//! 方便在其它平台上继续编译与运行单元测试。

/// 托盘图标发来的用户操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    /// 显示主窗口
    Show,
    /// 退出程序
    Quit,
}

/// 生成 32×32 RGBA 应用图标（深蓝底 + 亮蓝环形 + 白色“R”形折线，纯代码绘制，不依赖资源文件）。
pub fn tray_icon_rgba() -> (Vec<u8>, u32, u32) {
    const N: usize = 32;
    let mut buf = vec![0u8; N * N * 4];
    let mut set = |x: usize, y: usize, c: [u8; 4]| {
        if x < N && y < N {
            let i = (y * N + x) * 4;
            buf[i..i + 4].copy_from_slice(&c);
        }
    };
    for y in 0..N {
        for x in 0..N {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let r = (dx * dx + dy * dy).sqrt();
            let bg = if r <= 14.0 {
                [37, 99, 235, 255]
            } else if r <= 15.5 {
                [15, 23, 42, 255]
            } else {
                [0, 0, 0, 0]
            };
            set(x, y, bg);
        }
    }
    // 白色“R”形：竖线 + 上半圆环 + 右下斜线
    let white = [255, 255, 255, 255];
    for y in 8..24 {
        for x in 10..12 {
            set(x, y, white);
        }
    }
    for y in 8..16 {
        for x in 10..21 {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 11.5;
            let d = (dx * dx + dy * dy).sqrt();
            if (4.5..6.2).contains(&d) && x >= 15 {
                set(x, y, white);
            }
        }
    }
    for i in 0..10 {
        set(14 + i, 15 + i, white);
        if 15 + i < N {
            set(15 + i, 15 + i, white);
        }
    }
    (buf, N as u32, N as u32)
}

// ============================== Windows 实现 ==============================

#[cfg(windows)]
mod imp {
    use super::TrayCommand;
    use std::process::Command;

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_VALUE: &str = "RustDeskLocal";
    /// 旧版应用名对应的自启项，升级后由 set_autostart 清理，避免残留过期启动路径。
    const LEGACY_RUN_VALUE: &str = "RestDesk";
    /// 主窗口标题（与 main.rs 中 ViewportBuilder::with_title 保持一致，用于托盘直接唤醒窗口）
    const MAIN_WINDOW_TITLE: &str = "RustDeskLocal · 局域网远程桌面";
    /// 托盘菜单点击“退出”时置位：即使隐藏窗口未触发重绘，也能通过 WM_CLOSE 让主线程优雅退出
    static TRAY_QUIT_REQUESTED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    /// 是否由托盘菜单发起了“退出 RustDeskLocal”。
    pub fn tray_quit_requested() -> bool {
        TRAY_QUIT_REQUESTED.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 按窗口标题查找主窗口句柄（找不到返回 null）。
    fn find_main_window() -> windows_sys::Win32::Foundation::HWND {
        use windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW;
        let title: Vec<u16> = MAIN_WINDOW_TITLE
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: title 是有效的以 0 结尾的 UTF-16 字符串，FindWindowW 不保留指针。
        unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) }
    }

    /// 从托盘线程直接恢复并前置主窗口（不依赖隐藏窗口是否还能收到重绘事件）。
    fn restore_main_window() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
        };
        let hwnd = find_main_window();
        if !hwnd.is_null() {
            // SAFETY: hwnd 由 FindWindowW 返回，调用前已判空。
            unsafe {
                ShowWindow(hwnd, SW_SHOW);
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
        }
    }

    /// 从托盘线程请求退出：置位标记并向主窗口发送 WM_CLOSE，让主线程走正常关闭流程。
    fn request_quit_from_tray() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        TRAY_QUIT_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
        let hwnd = find_main_window();
        if !hwnd.is_null() {
            // SAFETY: hwnd 已判空，PostMessageW 只投递窗口消息。
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        } else {
            // 极端情况下找不到窗口（例如窗口尚未创建），直接结束进程保证用户能退出
            std::process::exit(0);
        }
    }
    /// CREATE_NO_WINDOW：执行 netsh 时不弹出黑色控制台窗口
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// 当前可执行文件的命令行（带引号，支持路径含空格）。
    fn exe_command_line() -> Result<String, String> {
        let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
        Ok(format!("\"{}\"", exe.display()))
    }

    /// 删除 Run 项中的指定值；值不存在视为成功。
    fn delete_run_value(key: &winreg::RegKey, name: &str) -> Result<(), String> {
        match key.delete_value(name) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(2) => {
                Ok(())
            }
            Err(e) => Err(format!("删除开机自启注册表失败: {e}")),
        }
    }

    /// 是否已设置开机自启（读取 HKCU Run 项；同时识别旧版 RestDesk 值以便平滑升级）。
    pub fn autostart_enabled() -> bool {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        match hkcu.open_subkey(RUN_KEY) {
            Ok(key) => {
                key.get_value::<String, _>(RUN_VALUE).is_ok()
                    || key.get_value::<String, _>(LEGACY_RUN_VALUE).is_ok()
            }
            Err(_) => false,
        }
    }

    /// 写入或删除 HKCU Run 项来实现开机自启。
    pub fn set_autostart(enabled: bool) -> Result<(), String> {
        use winreg::RegKey;
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (key, _) = hkcu
            .create_subkey(RUN_KEY)
            .map_err(|e| format!("打开注册表 Run 项失败: {e}"))?;
        if enabled {
            let cmd = exe_command_line()?;
            key.set_value(RUN_VALUE, &cmd)
                .map_err(|e| format!("写入开机自启注册表失败: {e}"))?;
            delete_run_value(&key, LEGACY_RUN_VALUE)
        } else {
            delete_run_value(&key, RUN_VALUE)?;
            delete_run_value(&key, LEGACY_RUN_VALUE)
        }
    }

    /// 设置当前线程是否保持系统与屏幕常亮（`ES_CONTINUOUS|ES_SYSTEM_REQUIRED|ES_DISPLAY_REQUIRED`）。
    ///
    /// 参照 RustDesk 的会话期间保持屏幕常亮；必须在长期存活的线程（主界面线程）调用。
    pub fn set_keep_awake(enabled: bool) {
        use windows_sys::Win32::System::Power::{
            ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
        };
        let flags = if enabled {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        // SAFETY: SetThreadExecutionState 仅影响调用线程的执行状态，无指针参数。
        unsafe {
            SetThreadExecutionState(flags);
        }
    }

    /// 以隐藏方式执行一条命令，返回 stderr 文本（失败时）。
    fn run_hidden(cmd: &str, args: &[&str]) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        let out = Command::new(cmd)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("执行 {cmd} 失败: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(if msg.is_empty() {
                format!("{cmd} 退出码 {:?}（可能需要管理员权限）", out.status.code())
            } else {
                msg
            })
        }
    }

    /// 一键添加 Windows 防火墙入站放行规则（UDP 发现端口 + TCP 控制端口）。
    pub fn apply_firewall_rules(discovery_port: u16, control_port: u16) -> Result<(), String> {
        let udp_name = format!("RustDeskLocal UDP {discovery_port}");
        let tcp_name = format!("RustDeskLocal TCP {control_port}");
        let udp_name_arg = format!("name={udp_name}");
        let tcp_name_arg = format!("name={tcp_name}");
        let udp_port_arg = format!("localport={discovery_port}");
        let tcp_port_arg = format!("localport={control_port}");
        run_hidden(
            "netsh",
            &[
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &udp_name_arg,
                "dir=in",
                "action=allow",
                "protocol=UDP",
                &udp_port_arg,
            ],
        )?;
        run_hidden(
            "netsh",
            &[
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &tcp_name_arg,
                "dir=in",
                "action=allow",
                "protocol=TCP",
                &tcp_port_arg,
            ],
        )?;
        Ok(())
    }

    /// 以管理员身份重新启动当前程序（UAC 提权，参照 RustDesk 的 Elevate）。
    ///
    /// 成功后调用方应退出当前进程；用户取消 UAC 时返回错误说明。
    pub fn restart_elevated() -> Result<(), String> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
        let exe_wide: Vec<u16> = exe
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let verb: Vec<u16> = "runas\0".encode_utf16().collect();
        // SAFETY: 字符串均以 0 结尾且在调用期间有效；ShellExecuteW 不保留指针。
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                exe_wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // ShellExecuteW 返回值大于 32 表示成功
        if result as isize > 32 {
            Ok(())
        } else {
            Err(format!(
                "请求管理员权限失败（返回码 {}），可能取消了 UAC 确认",
                result as isize
            ))
        }
    }

    /// 在系统文件管理器中打开指定目录（用于设置页点击录像目录路径）。
    pub fn open_folder(path: &std::path::Path) -> Result<(), String> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        if path.as_os_str().is_empty() || !path.is_dir() {
            return Err(format!("目录不存在: {}", path.display()));
        }
        let folder_wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        // SAFETY: 路径与动词均以 0 结尾且在调用期间有效；ShellExecuteW 不保留指针。
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                folder_wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if result as isize > 32 {
            Ok(())
        } else {
            Err(format!("打开目录失败（返回码 {}）", result as isize))
        }
    }

    /// 系统托盘句柄（保持存活期间托盘图标显示）。
    pub struct Tray {
        _icon: tray_icon::TrayIcon,
        rx: std::sync::mpsc::Receiver<TrayCommand>,
    }

    impl Tray {
        /// 创建托盘图标与菜单（显示主界面 / 退出 RustDeskLocal）。
        ///
        /// 通过事件回调把托盘操作写入通道并调用 `egui_ctx.request_repaint()`，
        /// 这样窗口隐藏到托盘时也能被点击菜单唤醒。
        pub fn new(egui_ctx: eframe::egui::Context) -> Result<Self, String> {
            use tray_icon::menu::{Menu, MenuEvent, MenuItem};
            use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};
            let show = MenuItem::new("显示主界面", true, None);
            let quit = MenuItem::new("退出 RustDeskLocal", true, None);
            let menu =
                Menu::with_items(&[&show, &quit]).map_err(|e| format!("创建托盘菜单失败: {e}"))?;
            let (rgba, w, h) = super::tray_icon_rgba();
            let icon = Icon::from_rgba(rgba, w, h).map_err(|e| format!("创建托盘图标失败: {e}"))?;
            let tray = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip("RustDeskLocal · 局域网远程桌面")
                .with_icon(icon)
                .build()
                .map_err(|e| format!("创建托盘图标失败: {e}"))?;

            let (tx, rx) = std::sync::mpsc::channel::<TrayCommand>();
            let show_id = show.id().clone();
            let quit_id = quit.id().clone();
            let menu_tx = tx.clone();
            let menu_ctx = egui_ctx.clone();
            MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
                if ev.id == show_id {
                    restore_main_window();
                    let _ = menu_tx.send(TrayCommand::Show);
                    menu_ctx.request_repaint();
                } else if ev.id == quit_id {
                    request_quit_from_tray();
                    let _ = menu_tx.send(TrayCommand::Quit);
                    menu_ctx.request_repaint();
                }
            }));
            let icon_tx = tx.clone();
            let icon_ctx = egui_ctx;
            TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
                // 双击托盘图标恢复主窗口
                if matches!(ev, TrayIconEvent::DoubleClick { .. }) {
                    restore_main_window();
                    let _ = icon_tx.send(TrayCommand::Show);
                    icon_ctx.request_repaint();
                }
            }));
            Ok(Self { _icon: tray, rx })
        }

        /// 取走所有已产生的托盘命令（非阻塞）。
        pub fn poll(&self) -> Vec<TrayCommand> {
            let mut out = Vec::new();
            while let Ok(cmd) = self.rx.try_recv() {
                out.push(cmd);
            }
            out
        }
    }
}

// ============================== 非 Windows 降级 ==============================

#[cfg(not(windows))]
mod imp {
    use super::TrayCommand;

    pub fn autostart_enabled() -> bool {
        false
    }

    pub fn set_autostart(_enabled: bool) -> Result<(), String> {
        Err("开机自启仅支持 Windows".to_string())
    }

    pub fn apply_firewall_rules(_discovery_port: u16, _control_port: u16) -> Result<(), String> {
        Err("防火墙放行仅支持 Windows".to_string())
    }

    pub fn restart_elevated() -> Result<(), String> {
        Err("管理员提权仅支持 Windows".to_string())
    }

    pub fn open_folder(_path: &std::path::Path) -> Result<(), String> {
        Err("打开目录仅支持 Windows".to_string())
    }

    pub fn set_keep_awake(_enabled: bool) {}

    pub fn tray_quit_requested() -> bool {
        false
    }

    pub struct Tray;

    impl Tray {
        pub fn new(_egui_ctx: eframe::egui::Context) -> Result<Self, String> {
            Err("系统托盘仅支持 Windows".to_string())
        }

        pub fn poll(&self) -> Vec<TrayCommand> {
            Vec::new()
        }
    }
}

pub use imp::{
    Tray, apply_firewall_rules, autostart_enabled, open_folder, restart_elevated, set_autostart,
    set_keep_awake, tray_quit_requested,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 托盘图标像素数据尺寸与透明度合法() {
        let (rgba, w, h) = tray_icon_rgba();
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), (w * h * 4) as usize);
        // 中心像素不透明，四角透明
        let center = ((16 * w + 16) * 4) as usize;
        assert!(rgba[center + 3] > 0);
        assert_eq!(rgba[3], 0);
    }

    #[test]
    fn 非_windows_平台函数安全降级() {
        #[cfg(not(windows))]
        {
            assert!(!autostart_enabled());
            assert!(set_autostart(true).is_err());
            assert!(apply_firewall_rules(21117, 21118).is_err());
            assert!(Tray::new(eframe::egui::Context::default()).is_err());
        }
    }
}
