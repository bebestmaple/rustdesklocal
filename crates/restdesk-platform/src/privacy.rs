//! 隐私屏遮罩：在被控端全部显示器上覆盖“本机可见、抓屏不可见”的置顶黑色遮罩，
//! 并可选锁定被控端本机键鼠（参照 RustDesk 的抓屏排除 + 本地输入拦截思路）。
//!
//! 实现要点（Windows）：
//! - 每个显示器各创建一个遮罩窗口（多显示器完整遮蔽），扩展样式取
//!   `WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`；
//! - `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`（Windows 10 2004+）让遮罩窗口不出现在抓屏
//!   结果中；不支持时降级为放大镜（Magnification API）采集，并在放大镜过滤列表中排除遮罩窗口：
//!   主控端仍能看到并操作真实桌面，而被控端本地屏幕只看到黑色遮罩与提示文字；
//! - 可选本地输入锁定：安装低级键盘/鼠标钩子，吞掉本机输入，但放行带
//!   [`crate::windows::INJECT_EXTRA_INFO`] 标记的远程注入事件；本机按 `Ctrl+P` 可立即退出隐私屏；
//! - 遮罩窗口与钩子分别运行在独立线程并自建消息循环，关闭时通过 `PostMessage(WM_CLOSE)` /
//!   `PostThreadMessage(WM_QUIT)` 退出并 `join`。

use restdesk_protocol::PrivacyMode;

use crate::PlatformError;

/// 隐私屏遮罩窗口类名（放大镜采集按类名排除该窗口）。
#[cfg(windows)]
pub(crate) const PRIVACY_OVERLAY_CLASS: &str = "RestDeskPrivacyOverlay";
/// 隐私屏遮罩窗口标题（放大镜采集按类名与标题精确匹配）。
#[cfg(windows)]
pub(crate) const PRIVACY_OVERLAY_TITLE: &str = "RustDeskLocal 隐私屏";

/// 隐私屏启动选项。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrivacyOptions {
    /// 是否同时锁定被控端本机键盘鼠标（远程注入的输入不受影响；被控端可按 Ctrl+P 退出）
    pub lock_input: bool,
    /// 隐私屏实现方式（Auto 优先抓屏排除，不支持时降级 Magnifier）
    pub mode: PrivacyMode,
}

/// 隐私屏开启后的实际生效状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivacyReport {
    /// 遮罩是否实际生效
    pub enabled: bool,
    /// 本机键鼠是否实际已锁定
    pub input_locked: bool,
    /// 说明或失败原因
    pub message: String,
}

/// 隐私屏遮罩控制器（主控端可远程开启/关闭）。
pub trait PrivacyShield: Send {
    /// 开启或关闭遮罩（幂等，默认不锁定本地键鼠）。开启失败时返回错误说明（如系统版本不支持抓屏排除）。
    fn set_enabled(&mut self, enabled: bool) -> Result<(), PlatformError>;

    /// 当前遮罩是否处于开启状态（以最近一次成功操作为准；本机按 Ctrl+P 解锁后会变为 false）。
    fn is_enabled(&self) -> bool;

    /// 带选项开启/关闭隐私屏，返回实际生效状态。
    fn set_options(
        &mut self,
        enabled: bool,
        options: &PrivacyOptions,
    ) -> Result<PrivacyReport, PlatformError> {
        let _ = options;
        self.set_enabled(enabled)?;
        Ok(PrivacyReport {
            enabled: self.is_enabled(),
            input_locked: false,
            message: if enabled {
                "已开启隐私屏".to_string()
            } else {
                "隐私屏已关闭".to_string()
            },
        })
    }

    /// 当前本机键鼠是否处于锁定状态。
    fn input_locked(&self) -> bool {
        false
    }

    /// 开启前预判：按给定模式开启时是否需要切换为放大镜采集。
    ///
    /// 被控端在创建遮罩前调用，避免切到放大镜采集前有一帧把遮罩画面推给主控端。
    fn planned_magnifier_capture(&self, mode: PrivacyMode) -> bool {
        matches!(mode, PrivacyMode::Magnifier)
    }

    /// 当前生效的隐私屏是否依赖放大镜采集（抓屏排除不可用时的兼容降级）。
    fn uses_magnifier_capture(&self) -> bool {
        false
    }
}

/// 当前平台支持的隐私屏实现方式列表（用于界面展示）。
pub fn list_privacy_modes() -> Vec<PrivacyMode> {
    vec![
        PrivacyMode::Auto,
        PrivacyMode::ExcludeFromCapture,
        PrivacyMode::Magnifier,
        PrivacyMode::VirtualDisplay,
    ]
}

/// 创建当前平台的隐私屏遮罩控制器。
pub fn create_privacy_shield() -> Box<dyn PrivacyShield> {
    #[cfg(windows)]
    {
        Box::new(win::WindowsPrivacyShield::new())
    }
    #[cfg(not(windows))]
    {
        Box::new(UnsupportedPrivacyShield)
    }
}

/// 不支持的平台占位实现。
#[cfg(not(windows))]
struct UnsupportedPrivacyShield;

#[cfg(not(windows))]
impl PrivacyShield for UnsupportedPrivacyShield {
    fn set_enabled(&mut self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported("隐私屏"))
    }

    fn is_enabled(&self) -> bool {
        false
    }

    fn set_options(
        &mut self,
        _enabled: bool,
        _options: &PrivacyOptions,
    ) -> Result<PrivacyReport, PlatformError> {
        Err(PlatformError::Unsupported("隐私屏"))
    }
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use restdesk_protocol::PrivacyMode;
    use windows_sys::Win32::Foundation::{
        COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        BLACK_BRUSH, BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW,
        DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject,
        DrawTextW, EndPaint, EnumDisplayMonitors, FF_DONTCARE, FillRect, GetMonitorInfoW,
        GetStockObject, HBRUSH, HDC, HMONITOR, MONITORINFO, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
        SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetClientRect, GetMessageW, GetSystemMetrics, HHOOK, KBDLLHOOKSTRUCT, LWA_ALPHA, MSG,
        MSLLHOOKSTRUCT, PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassW,
        SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNOACTIVATE, SetLayeredWindowAttributes,
        SetWindowDisplayAffinity, SetWindowsHookExW, ShowWindow, TranslateMessage,
        UnhookWindowsHookEx, WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_CLOSE,
        WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_KEYUP, WM_PAINT, WM_QUIT, WM_SYSKEYDOWN,
        WM_SYSKEYUP, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
    };

    use crate::PlatformError;
    use crate::privacy::{
        PRIVACY_OVERLAY_CLASS, PRIVACY_OVERLAY_TITLE, PrivacyOptions, PrivacyReport, PrivacyShield,
    };
    use crate::virtual_display::{VirtualDisplayPrivacySession, virtual_display_privacy_supported};
    use crate::windows::INJECT_EXTRA_INFO;

    const TITLE_TEXT: &str = "RustDeskLocal 隐私屏已开启";
    const SUBTITLE_TEXT: &str = "远程会话进行中，本机屏幕已遮蔽；远端关闭隐私屏或断开后自动恢复";
    const LOCK_SUBTITLE_TEXT: &str = "本机键鼠已锁定，按 Ctrl+P 可退出隐私屏；远端控制不受影响";

    /// 隐私屏实际采用的实现路线。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum PrivacyRoute {
        Exclude,
        Magnifier,
        Virtual,
    }

    /// 按能力开关选择自动路线：抓屏排除 -> 放大镜 -> 虚拟显示。
    pub(super) fn choose_auto_route(
        exclude_supported: bool,
        magnifier_supported: bool,
        virtual_display_supported: bool,
    ) -> Option<PrivacyRoute> {
        if exclude_supported {
            Some(PrivacyRoute::Exclude)
        } else if magnifier_supported {
            Some(PrivacyRoute::Magnifier)
        } else if virtual_display_supported {
            Some(PrivacyRoute::Virtual)
        } else {
            None
        }
    }

    /// 自动模式下的首选路线。
    fn auto_route() -> Option<PrivacyRoute> {
        choose_auto_route(
            exclude_from_capture_supported(),
            magnifier_supported(),
            virtual_display_privacy_supported(),
        )
    }

    /// 当前遮罩是否提示“键鼠已锁定”。
    static HINT_LOCK_INPUT: AtomicBool = AtomicBool::new(false);
    /// 尚未销毁的遮罩窗口数量（全部销毁后退出消息循环）。
    static REMAINING_OVERLAYS: AtomicUsize = AtomicUsize::new(0);

    fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
        (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
    }

    /// 把 Rust 字符串转为以 0 结尾的 UTF-16 缓冲区。
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 在遮罩窗口上绘制黑底与提示文字。
    unsafe fn paint(hwnd: HWND, hdc: HDC) {
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetClientRect(hwnd, &mut rc);
        }
        let brush = unsafe { GetStockObject(BLACK_BRUSH) } as HBRUSH;
        unsafe {
            FillRect(hdc, &rc, brush);
        }

        let title: Vec<u16> = TITLE_TEXT.encode_utf16().collect();
        let subtitle_text = if HINT_LOCK_INPUT.load(Ordering::Relaxed) {
            LOCK_SUBTITLE_TEXT
        } else {
            SUBTITLE_TEXT
        };
        let subtitle: Vec<u16> = subtitle_text.encode_utf16().collect();
        let face = wide("Microsoft YaHei");
        let font_big = unsafe {
            CreateFontW(
                -44,
                0,
                0,
                0,
                600,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face.as_ptr(),
            )
        };
        let font_small = unsafe {
            CreateFontW(
                -22,
                0,
                0,
                0,
                400,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face.as_ptr(),
            )
        };
        let mid = rc.bottom / 2;
        unsafe {
            SetBkMode(hdc, TRANSPARENT as i32);

            SetTextColor(hdc, rgb(232, 236, 244));
            let old = if !font_big.is_null() {
                SelectObject(hdc, font_big)
            } else {
                ptr::null_mut()
            };
            let mut r1 = RECT {
                left: 0,
                top: (mid - 90).max(0),
                right: rc.right,
                bottom: (mid - 20).max(0),
            };
            DrawTextW(
                hdc,
                title.as_ptr(),
                title.len() as i32,
                &mut r1,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            SetTextColor(hdc, rgb(140, 148, 165));
            if !font_small.is_null() {
                SelectObject(hdc, font_small);
            }
            let mut r2 = RECT {
                left: 0,
                top: mid + 10,
                right: rc.right,
                bottom: mid + 60,
            };
            DrawTextW(
                hdc,
                subtitle.as_ptr(),
                subtitle.len() as i32,
                &mut r2,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            if !old.is_null() {
                SelectObject(hdc, old);
            }
            if !font_big.is_null() {
                DeleteObject(font_big);
            }
            if !font_small.is_null() {
                DeleteObject(font_small);
            }
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_ERASEBKGND => 1,
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                if !hdc.is_null() {
                    unsafe { paint(hwnd, hdc) };
                    unsafe { EndPaint(hwnd, &ps) };
                }
                0
            }
            WM_CLOSE => {
                unsafe { DestroyWindow(hwnd) };
                0
            }
            WM_DESTROY => {
                if REMAINING_OVERLAYS.fetch_sub(1, Ordering::SeqCst) <= 1 {
                    unsafe { PostQuitMessage(0) };
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    unsafe extern "system" fn monitor_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> i32 {
        unsafe {
            let list = &mut *(lparam as *mut Vec<(i32, i32, i32, i32)>);
            let mut mi: MONITORINFO = std::mem::zeroed();
            mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                let r = mi.rcMonitor;
                if r.right > r.left && r.bottom > r.top {
                    list.push((r.left, r.top, r.right - r.left, r.bottom - r.top));
                }
            }
        }
        1
    }

    fn overlay_rects() -> Vec<(i32, i32, i32, i32)> {
        let mut list: Vec<(i32, i32, i32, i32)> = Vec::new();
        unsafe {
            EnumDisplayMonitors(
                ptr::null_mut(),
                ptr::null(),
                Some(monitor_proc),
                &mut list as *mut _ as LPARAM,
            );
        }
        if list.is_empty() {
            let w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1);
            let h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1);
            list.push((0, 0, w, h));
        }
        list
    }

    /// 当前系统是否支持 `WDA_EXCLUDEFROMCAPTURE`（Windows 10 2004 / build 19041 及以上）。
    ///
    /// 与 RustDesk 一致按系统版本预判，避免先创建遮罩再失败回退时出现抓屏泄漏窗口。
    fn exclude_from_capture_supported() -> bool {
        #[repr(C)]
        struct OsVersionInfoW {
            size: u32,
            major: u32,
            minor: u32,
            build: u32,
            platform_id: u32,
            csd_version: [u16; 128],
        }
        unsafe {
            let ntdll = GetModuleHandleW(wide("ntdll.dll").as_ptr());
            if ntdll.is_null() {
                return false;
            }
            let proc = GetProcAddress(ntdll, c"RtlGetVersion".as_ptr() as *const u8);
            let Some(proc) = proc else {
                return false;
            };
            let rtl_get_version: unsafe extern "system" fn(*mut OsVersionInfoW) -> i32 =
                std::mem::transmute(proc);
            let mut info = OsVersionInfoW {
                size: std::mem::size_of::<OsVersionInfoW>() as u32,
                major: 0,
                minor: 0,
                build: 0,
                platform_id: 0,
                csd_version: [0; 128],
            };
            if rtl_get_version(&mut info) != 0 {
                return false;
            }
            info.major > 10 || (info.major == 10 && info.build >= 19041)
        }
    }

    /// 当前系统是否支持放大镜采集（Magnification API）。
    fn magnifier_supported() -> bool {
        crate::windows_mag::is_magnifier_supported()
    }

    /// 遮罩线程主函数：为每个显示器创建遮罩窗口并进入消息循环，直到全部窗口被关闭。
    fn overlay_thread(
        hwnds: Arc<Mutex<Vec<isize>>>,
        tx: mpsc::Sender<Result<(), String>>,
        viewport: Vec<(i32, i32, i32, i32)>,
        exclude_capture: bool,
    ) {
        unsafe {
            let hinstance: HINSTANCE = GetModuleHandleW(ptr::null());
            let class_name = wide(PRIVACY_OVERLAY_CLASS);
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: ptr::null_mut(),
                hCursor: ptr::null_mut(),
                hbrBackground: GetStockObject(BLACK_BRUSH) as HBRUSH,
                lpszMenuName: ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            // 类可能已被前一次开启注册过，重复注册会失败但类仍然有效
            RegisterClassW(&wc);

            let title = wide(PRIVACY_OVERLAY_TITLE);
            let ex_style = WS_EX_TOPMOST
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;
            let mut created: Vec<isize> = Vec::new();
            REMAINING_OVERLAYS.store(0, Ordering::SeqCst);
            for (x, y, w, h) in &viewport {
                let hwnd = CreateWindowExW(
                    ex_style,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP | WS_VISIBLE,
                    *x,
                    *y,
                    (*w).max(1),
                    (*h).max(1),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    for old in &created {
                        DestroyWindow(*old as HWND);
                    }
                    let _ = tx.send(Err(format!("创建隐私屏遮罩窗口失败（错误码 {code}）")));
                    return;
                }
                // 分层窗口：alpha=255 完全不透明；WS_EX_TRANSPARENT 让鼠标穿透
                SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                // 抓屏排除：Win10 2004+ 才支持；放大镜兼容模式跳过此步，改由采集端排除遮罩窗口
                if exclude_capture && SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
                    DestroyWindow(hwnd);
                    for old in &created {
                        DestroyWindow(*old as HWND);
                    }
                    let _ = tx.send(Err(
                        "当前系统不支持抓屏排除（需要 Windows 10 2004 及以上）".into()
                    ));
                    return;
                }
                created.push(hwnd as isize);
                REMAINING_OVERLAYS.fetch_add(1, Ordering::SeqCst);
            }
            ShowWindow(
                created.first().copied().unwrap_or(0) as HWND,
                SW_SHOWNOACTIVATE,
            );
            for hwnd in created.iter().skip(1) {
                ShowWindow(*hwnd as HWND, SW_SHOWNOACTIVATE);
            }
            if let Ok(mut slot) = hwnds.lock() {
                *slot = created;
            }
            let _ = tx.send(Ok(()));

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    // ============================== 本地输入锁定钩子 ==============================

    struct HookCtx {
        active: Arc<AtomicBool>,
        lock_active: Arc<AtomicBool>,
        hwnds: Arc<Mutex<Vec<isize>>>,
        ctrl_down: bool,
    }

    thread_local! {
        static HOOK_CTX: RefCell<Option<HookCtx>> = const { RefCell::new(None) };
    }

    /// 低级键盘钩子：吞掉本机键盘事件；放行带远程注入标记的事件；本机 Ctrl+P 触发退出隐私屏。
    unsafe extern "system" fn keyboard_hook_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code < 0 {
            return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
        }
        let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        if kb.dwExtraInfo == INJECT_EXTRA_INFO {
            return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
        }
        let is_down = matches!(wparam as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
        let is_up = matches!(wparam as u32, WM_KEYUP | WM_SYSKEYUP);
        let vk = kb.vkCode;
        let triggered = HOOK_CTX.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let Some(ctx) = borrow.as_mut() else {
                return false;
            };
            // 跟踪本机 Ctrl 状态（VK_CONTROL / VK_LCONTROL / VK_RCONTROL）
            if matches!(vk, 0x11 | 0xA2 | 0xA3) {
                if is_down {
                    ctx.ctrl_down = true;
                } else if is_up {
                    ctx.ctrl_down = false;
                }
            }
            if vk == 0x50 && is_down && ctx.ctrl_down {
                // Ctrl+P：立即解除锁定并关闭全部遮罩
                ctx.active.store(false, Ordering::SeqCst);
                ctx.lock_active.store(false, Ordering::SeqCst);
                if let Ok(list) = ctx.hwnds.lock() {
                    for hwnd in list.iter() {
                        if *hwnd != 0 {
                            unsafe { PostMessageW(*hwnd as HWND, WM_CLOSE, 0, 0) };
                        }
                    }
                }
                true
            } else {
                false
            }
        });
        if triggered {
            // 让本线程的消息循环尽快退出并卸载钩子
            unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_QUIT, 0, 0) };
        }
        // 所有本机键盘事件（含 Ctrl+P）一律吞掉
        1
    }

    /// 低级鼠标钩子：吞掉本机鼠标事件；放行带远程注入标记的事件。
    unsafe extern "system" fn mouse_hook_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if code < 0 {
            return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
        }
        let ms = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
        if ms.dwExtraInfo == INJECT_EXTRA_INFO {
            return unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) };
        }
        1
    }

    /// 钩子线程：安装低级键鼠钩子并运行消息循环；返回线程 ID 供关闭时投递 WM_QUIT。
    fn hook_thread(
        active: Arc<AtomicBool>,
        lock_active: Arc<AtomicBool>,
        hwnds: Arc<Mutex<Vec<isize>>>,
        tx: mpsc::Sender<Result<u32, String>>,
    ) {
        unsafe {
            let hinstance: HINSTANCE = GetModuleHandleW(ptr::null());
            let kb_hook: HHOOK =
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook_proc), hinstance, 0);
            if kb_hook.is_null() {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                let _ = tx.send(Err(format!("安装键盘钩子失败（错误码 {code}）")));
                return;
            }
            let ms_hook: HHOOK =
                SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook_proc), hinstance, 0);
            if ms_hook.is_null() {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                UnhookWindowsHookEx(kb_hook);
                let _ = tx.send(Err(format!("安装鼠标钩子失败（错误码 {code}）")));
                return;
            }
            HOOK_CTX.with(|cell| {
                *cell.borrow_mut() = Some(HookCtx {
                    active,
                    lock_active,
                    hwnds,
                    ctrl_down: false,
                });
            });
            let tid = GetCurrentThreadId();
            let _ = tx.send(Ok(tid));
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            HOOK_CTX.with(|cell| {
                cell.borrow_mut().take();
            });
            UnhookWindowsHookEx(ms_hook);
            UnhookWindowsHookEx(kb_hook);
        }
    }

    /// 运行中的遮罩线程句柄。
    struct ActiveOverlay {
        hwnds: Arc<Mutex<Vec<isize>>>,
        join: JoinHandle<()>,
    }

    /// 运行中的输入锁定钩子线程。
    struct ActiveHook {
        tid: u32,
        join: JoinHandle<()>,
    }

    /// 基于 Win32 遮罩窗口的隐私屏控制器（支持多显示器与本地键鼠锁定）。
    pub struct WindowsPrivacyShield {
        active: Arc<AtomicBool>,
        lock_active: Arc<AtomicBool>,
        overlay: Option<ActiveOverlay>,
        hook: Option<ActiveHook>,
        last_lock_input: bool,
        last_hwnds: Arc<Mutex<Vec<isize>>>,
        /// 当前遮罩是否依赖放大镜采集（未使用抓屏排除）
        magnifier: bool,
        /// 虚拟显示隐私屏会话（非空表示当前处于虚拟显示隐私屏模式）
        virtual_session: Option<VirtualDisplayPrivacySession>,
        /// 当前开启的是否为虚拟显示隐私屏
        virtual_display_mode: bool,
    }

    impl Default for WindowsPrivacyShield {
        fn default() -> Self {
            Self::new()
        }
    }

    impl WindowsPrivacyShield {
        /// 创建控制器（初始未开启遮罩）。
        pub fn new() -> Self {
            Self {
                active: Arc::new(AtomicBool::new(false)),
                lock_active: Arc::new(AtomicBool::new(false)),
                overlay: None,
                hook: None,
                last_lock_input: false,
                last_hwnds: Arc::new(Mutex::new(Vec::new())),
                magnifier: false,
                virtual_session: None,
                virtual_display_mode: false,
            }
        }

        fn hide(&mut self) {
            self.active.store(false, Ordering::SeqCst);
            self.lock_active.store(false, Ordering::SeqCst);
            if let Some(hook) = self.hook.take() {
                unsafe {
                    PostThreadMessageW(hook.tid, WM_QUIT, 0, 0);
                }
                let _ = hook.join.join();
            }
            if let Some(overlay) = self.overlay.take() {
                if let Ok(list) = overlay.hwnds.lock() {
                    for hwnd in list.iter() {
                        if *hwnd != 0 {
                            unsafe { PostMessageW(*hwnd as HWND, WM_CLOSE, 0, 0) };
                        }
                    }
                }
                let _ = overlay.join.join();
                if let Ok(mut list) = overlay.hwnds.lock() {
                    list.clear();
                }
            }
            if let Some(mut session) = self.virtual_session.take() {
                session.restore();
            }
            self.last_lock_input = false;
            self.magnifier = false;
            self.virtual_display_mode = false;
        }

        /// 启动本机键鼠锁定钩子；失败时调用方负责回滚。
        fn start_input_hook(&mut self, hwnds: Arc<Mutex<Vec<isize>>>) -> Result<(), PlatformError> {
            let (htx, hrx) = mpsc::channel();
            let active = Arc::clone(&self.active);
            let lock_active = Arc::clone(&self.lock_active);
            let hjoin = match thread::Builder::new()
                .name("restdesk-privacy-input".to_string())
                .spawn(move || hook_thread(active, lock_active, hwnds, htx))
            {
                Ok(j) => j,
                Err(e) => return Err(PlatformError::Api(format!("创建输入锁定线程失败: {e}"))),
            };
            match hrx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok(tid)) => {
                    self.lock_active.store(true, Ordering::SeqCst);
                    self.hook = Some(ActiveHook { tid, join: hjoin });
                    Ok(())
                }
                Ok(Err(msg)) => {
                    let _ = hjoin.join();
                    Err(PlatformError::Api(format!("锁定本机键鼠失败：{msg}")))
                }
                Err(_) => Err(PlatformError::Api("锁定本机键鼠超时".into())),
            }
        }

        /// 虚拟显示隐私屏：切到虚拟显示器并停用物理显示器，不创建遮罩窗口。
        fn show_virtual(&mut self, lock_input: bool) -> Result<(), PlatformError> {
            let session = VirtualDisplayPrivacySession::activate()?;
            self.active.store(true, Ordering::SeqCst);
            self.virtual_session = Some(session);
            self.virtual_display_mode = true;
            self.magnifier = false;
            let hwnds: Arc<Mutex<Vec<isize>>> = Arc::new(Mutex::new(Vec::new()));
            self.last_hwnds = Arc::clone(&hwnds);
            if lock_input {
                if let Err(e) = self.start_input_hook(hwnds) {
                    self.hide();
                    return Err(e);
                }
            }
            self.last_lock_input = lock_input;
            Ok(())
        }

        fn show(&mut self, lock_input: bool, exclude_capture: bool) -> Result<(), PlatformError> {
            if self.overlay.is_some() {
                return Ok(());
            }
            HINT_LOCK_INPUT.store(lock_input, Ordering::SeqCst);
            let hwnds: Arc<Mutex<Vec<isize>>> = Arc::new(Mutex::new(Vec::new()));
            let thread_hwnds = Arc::clone(&hwnds);
            let (tx, rx) = mpsc::channel();
            let viewport = overlay_rects();
            let join = thread::Builder::new()
                .name("restdesk-privacy".to_string())
                .spawn(move || overlay_thread(thread_hwnds, tx, viewport, exclude_capture))
                .map_err(|e| PlatformError::Api(format!("创建隐私屏线程失败: {e}")))?;
            match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok(())) => {
                    self.overlay = Some(ActiveOverlay {
                        hwnds: Arc::clone(&hwnds),
                        join,
                    });
                    self.last_hwnds = Arc::clone(&hwnds);
                }
                Ok(Err(msg)) => {
                    let _ = join.join();
                    return Err(PlatformError::Api(msg));
                }
                Err(_) => {
                    let _ = join.join();
                    return Err(PlatformError::Api("隐私屏遮罩启动超时".into()));
                }
            }
            self.active.store(true, Ordering::SeqCst);
            self.magnifier = !exclude_capture;
            self.virtual_display_mode = false;
            if lock_input {
                // 安装键鼠钩子；失败则整体回滚，避免“显示已锁定但实际未锁定”
                if let Err(e) = self.start_input_hook(Arc::clone(&hwnds)) {
                    self.hide();
                    return Err(e);
                }
            }
            self.last_lock_input = lock_input;
            Ok(())
        }

        fn report(&self, message: impl Into<String>) -> PrivacyReport {
            PrivacyReport {
                enabled: self.is_enabled(),
                input_locked: self.input_locked(),
                message: message.into(),
            }
        }
    }

    impl PrivacyShield for WindowsPrivacyShield {
        fn set_enabled(&mut self, enabled: bool) -> Result<(), PlatformError> {
            let report = self.set_options(
                enabled,
                &PrivacyOptions {
                    lock_input: false,
                    mode: PrivacyMode::Auto,
                },
            )?;
            if report.enabled == enabled {
                Ok(())
            } else {
                Err(PlatformError::Api(report.message))
            }
        }

        fn is_enabled(&self) -> bool {
            self.active.load(Ordering::SeqCst)
        }

        fn set_options(
            &mut self,
            enabled: bool,
            options: &PrivacyOptions,
        ) -> Result<PrivacyReport, PlatformError> {
            if !enabled {
                self.hide();
                return Ok(PrivacyReport {
                    enabled: false,
                    input_locked: false,
                    message: "隐私屏已关闭".to_string(),
                });
            }
            // 参照 RustDesk 的实现优先级：
            // - ExcludeFromCapture：强制抓屏排除；
            // - Magnifier：强制放大镜采集并排除遮罩窗口；
            // - VirtualDisplay：强制切到虚拟显示器并停用物理显示器；
            // - Auto：Win10 2004+ 优先抓屏排除，不支持时降级放大镜，再不可用时降级虚拟显示。
            let want_lock = options.lock_input;
            let requested_route = match options.mode {
                PrivacyMode::ExcludeFromCapture => PrivacyRoute::Exclude,
                PrivacyMode::Magnifier => {
                    if !magnifier_supported() {
                        return Ok(PrivacyReport {
                            enabled: false,
                            input_locked: false,
                            message: "当前系统不支持放大镜隐私屏".to_string(),
                        });
                    }
                    PrivacyRoute::Magnifier
                }
                PrivacyMode::VirtualDisplay => {
                    if !virtual_display_privacy_supported() {
                        return Ok(PrivacyReport {
                            enabled: false,
                            input_locked: false,
                            message: "当前系统不支持虚拟显示隐私屏（需要 Windows 10 2004 及以上，且已安装或提供虚拟显示驱动）".to_string(),
                        });
                    }
                    PrivacyRoute::Virtual
                }
                PrivacyMode::Auto => match auto_route() {
                    Some(route) => route,
                    None => {
                        return Ok(PrivacyReport {
                            enabled: false,
                            input_locked: false,
                            message: "当前系统不支持隐私屏（抓屏排除、放大镜与虚拟显示均不可用）"
                                .to_string(),
                        });
                    }
                },
            };
            let success_message = |lock: bool, route: PrivacyRoute| -> &'static str {
                match (lock, route) {
                    (true, PrivacyRoute::Virtual) => {
                        "已开启隐私屏（虚拟显示模式）并锁定本机键鼠（按 Ctrl+P 可退出）"
                    }
                    (false, PrivacyRoute::Virtual) => "已开启隐私屏（虚拟显示模式）",
                    (true, PrivacyRoute::Magnifier) => {
                        "已开启隐私屏（放大镜兼容模式）并锁定本机键鼠（按 Ctrl+P 可退出）"
                    }
                    (true, PrivacyRoute::Exclude) => {
                        "已开启隐私屏并锁定本机键鼠（按 Ctrl+P 可退出）"
                    }
                    (false, PrivacyRoute::Magnifier) => "已开启隐私屏（放大镜兼容模式）",
                    (false, PrivacyRoute::Exclude) => "已开启隐私屏",
                }
            };
            let current_route = if !self.is_enabled() {
                None
            } else if self.virtual_display_mode {
                Some(PrivacyRoute::Virtual)
            } else if self.magnifier {
                Some(PrivacyRoute::Magnifier)
            } else {
                Some(PrivacyRoute::Exclude)
            };
            if self.is_enabled() {
                let cur_lock = self.hook.is_some() && self.lock_active.load(Ordering::SeqCst);
                if cur_lock == want_lock && current_route == Some(requested_route) {
                    let msg = success_message(want_lock, requested_route);
                    return Ok(self.report(msg));
                }
                self.hide();
            }
            let mut final_route = requested_route;
            let mut result = match requested_route {
                PrivacyRoute::Virtual => self.show_virtual(want_lock),
                PrivacyRoute::Exclude => self.show(want_lock, true),
                PrivacyRoute::Magnifier => self.show(want_lock, false),
            };
            if result.is_err() && options.mode == PrivacyMode::Auto {
                let mut last_error = result
                    .as_ref()
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default();
                if requested_route == PrivacyRoute::Exclude && magnifier_supported() {
                    // 版本满足但实际设置抓屏排除失败：自动降级为放大镜采集
                    final_route = PrivacyRoute::Magnifier;
                    match self.show(want_lock, false) {
                        Ok(()) => result = Ok(()),
                        Err(e) => {
                            last_error = format!("抓屏排除失败且放大镜降级失败：{e}");
                            result = Err(PlatformError::Api(last_error.clone()));
                        }
                    }
                }
                if result.is_err()
                    && final_route != PrivacyRoute::Virtual
                    && virtual_display_privacy_supported()
                {
                    // 抓屏排除与放大镜均不可用时降级为虚拟显示隐私屏
                    final_route = PrivacyRoute::Virtual;
                    match self.show_virtual(want_lock) {
                        Ok(()) => result = Ok(()),
                        Err(e) => {
                            last_error = format!("{last_error}；虚拟显示降级也失败：{e}");
                            result = Err(PlatformError::Api(last_error));
                        }
                    }
                }
            }
            match result {
                Ok(()) => {
                    let msg = success_message(want_lock, final_route);
                    Ok(self.report(msg))
                }
                Err(e) => Ok(PrivacyReport {
                    enabled: false,
                    input_locked: false,
                    message: e.to_string(),
                }),
            }
        }

        fn input_locked(&self) -> bool {
            self.is_enabled() && self.hook.is_some() && self.lock_active.load(Ordering::SeqCst)
        }

        fn planned_magnifier_capture(&self, mode: PrivacyMode) -> bool {
            match mode {
                PrivacyMode::ExcludeFromCapture | PrivacyMode::VirtualDisplay => false,
                PrivacyMode::Magnifier => true,
                PrivacyMode::Auto => !exclude_from_capture_supported() && magnifier_supported(),
            }
        }

        fn uses_magnifier_capture(&self) -> bool {
            self.is_enabled() && self.magnifier
        }
    }

    impl Drop for WindowsPrivacyShield {
        fn drop(&mut self) {
            self.hide();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    /// 遮罩窗口计数是进程级静态量，多个测试并行会互相影响，因此统一串行执行。
    static OVERLAY_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_overlay_tests() -> MutexGuard<'static, ()> {
        OVERLAY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn 隐私屏遮罩可开关且幂等() {
        let _guard = lock_overlay_tests();
        let mut shield = create_privacy_shield();
        assert!(!shield.is_enabled());
        assert!(!shield.input_locked());

        match shield.set_enabled(true) {
            Ok(()) => {
                assert!(shield.is_enabled());
                // 重复开启幂等
                assert!(shield.set_enabled(true).is_ok());
                assert!(shield.is_enabled());
                assert!(shield.set_enabled(false).is_ok());
                assert!(!shield.is_enabled());
                // 重复关闭幂等
                assert!(shield.set_enabled(false).is_ok());
                // 再次开启（验证类重复注册、窗口可重建）
                assert!(shield.set_enabled(true).is_ok());
                assert!(shield.is_enabled());
                assert!(shield.set_enabled(false).is_ok());
                assert!(!shield.is_enabled());
            }
            Err(PlatformError::Unsupported(_)) | Err(PlatformError::Api(_)) => {
                // 老版本 Windows 可能不支持抓屏排除，保持未开启状态即可
                assert!(!shield.is_enabled());
            }
            Err(other) => panic!("开启隐私屏出现意外错误: {other}"),
        }
    }

    #[test]
    fn 隐私屏带选项开启但不锁定输入时报告状态() {
        let _guard = lock_overlay_tests();
        let mut shield = create_privacy_shield();
        let opts = PrivacyOptions {
            lock_input: false,
            mode: PrivacyMode::ExcludeFromCapture,
        };
        let report = match shield.set_options(true, &opts) {
            Ok(r) => r,
            Err(PlatformError::Unsupported(_)) => return,
            Err(e) => panic!("开启隐私屏失败: {e}"),
        };
        if report.enabled {
            assert!(!report.input_locked);
            assert!(!shield.input_locked());
            assert!(shield.is_enabled());
            // 重复设置同一选项幂等
            let again = shield.set_options(true, &opts).unwrap();
            assert!(again.enabled);
            let off = shield.set_options(false, &opts).unwrap();
            assert!(!off.enabled && !off.input_locked);
            assert!(!shield.is_enabled());
        } else {
            // 系统不支持抓屏排除（win10 2004 以下）时返回可读原因
            assert!(!report.message.is_empty());
        }
    }

    #[test]
    fn 隐私屏模式列表与平台无关() {
        let modes = list_privacy_modes();
        assert!(modes.contains(&PrivacyMode::Auto));
        assert!(modes.contains(&PrivacyMode::ExcludeFromCapture));
        assert!(modes.contains(&PrivacyMode::Magnifier));
        assert!(modes.contains(&PrivacyMode::VirtualDisplay));
    }

    #[cfg(windows)]
    #[test]
    fn 自动隐私屏路线按抓屏排除放大镜虚拟显示顺序降级() {
        use super::win::{PrivacyRoute, choose_auto_route};
        assert_eq!(
            choose_auto_route(true, true, true),
            Some(PrivacyRoute::Exclude)
        );
        assert_eq!(
            choose_auto_route(false, true, true),
            Some(PrivacyRoute::Magnifier)
        );
        assert_eq!(
            choose_auto_route(false, false, true),
            Some(PrivacyRoute::Virtual)
        );
        assert_eq!(choose_auto_route(false, false, false), None);
    }

    #[test]
    fn 隐私屏放大镜模式可开关并标记放大镜采集() {
        let _guard = lock_overlay_tests();
        if !cfg!(windows) {
            return;
        }
        let mut shield = create_privacy_shield();
        let opts = PrivacyOptions {
            lock_input: false,
            mode: PrivacyMode::Magnifier,
        };
        let report = match shield.set_options(true, &opts) {
            Ok(r) => r,
            Err(PlatformError::Unsupported(_)) => return,
            Err(e) => panic!("开启放大镜隐私屏失败: {e}"),
        };
        if report.enabled {
            assert!(shield.uses_magnifier_capture());
            assert!(report.message.contains("放大镜"));
            let off = shield.set_options(false, &opts).unwrap();
            assert!(!off.enabled);
            assert!(!shield.uses_magnifier_capture());
        } else {
            // 系统不支持放大镜 API 时返回可读原因
            assert!(!report.message.is_empty());
        }
    }

    #[test]
    fn 隐私屏遮罩析构时自动关闭() {
        let _guard = lock_overlay_tests();
        let mut shield = create_privacy_shield();
        let _ = shield.set_enabled(true);
        drop(shield);
        let fresh = create_privacy_shield();
        assert!(!fresh.is_enabled());
    }
}
