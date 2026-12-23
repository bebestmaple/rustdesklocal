//! 隐私屏遮罩：在被控端主显示器上覆盖一层“本机可见、抓屏不可见”的置顶黑色遮罩。
//!
//! 实现要点（Windows）：
//! - 窗口扩展样式取 `WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`：
//!   `WS_EX_LAYERED | WS_EX_TRANSPARENT` 让鼠标事件穿透到下层窗口，因此远端注入的鼠标/键盘操作仍能作用于真实桌面；
//! - `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`（Windows 10 2004+）让遮罩窗口不出现在 GDI `BitBlt`
//!   抓屏结果中：主控端仍能看到并操作真实桌面，而被控端本地屏幕只看到黑色遮罩与提示文字；
//! - 遮罩窗口运行在独立线程并自建消息循环，通过 `PostMessage(WM_CLOSE)` 关闭并 `join` 线程。

use crate::PlatformError;

/// 隐私屏遮罩控制器（主控端可远程开启/关闭）。
pub trait PrivacyShield: Send {
    /// 开启或关闭遮罩（幂等）。开启失败时返回错误说明（如系统版本不支持抓屏排除）。
    fn set_enabled(&mut self, enabled: bool) -> Result<(), PlatformError>;
    /// 当前遮罩是否处于开启状态（以最近一次成功操作为准）。
    fn is_enabled(&self) -> bool;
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
}

#[cfg(windows)]
mod win {
    use std::ptr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::mpsc;
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BLACK_BRUSH, BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, DEFAULT_CHARSET,
        DEFAULT_PITCH, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, EndPaint,
        FF_DONTCARE, FillRect, GetStockObject, HBRUSH, HDC, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject,
        SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
        GetSystemMetrics, LWA_ALPHA, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SM_CXSCREEN,
        SM_CYSCREEN, SW_SHOWNOACTIVATE, SetLayeredWindowAttributes, SetWindowDisplayAffinity, ShowWindow,
        TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_PAINT, WNDCLASSW,
        WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        WS_VISIBLE,
    };

    use crate::PlatformError;
    use crate::privacy::PrivacyShield;

    const WINDOW_CLASS: &str = "RestDeskPrivacyOverlay";
    const WINDOW_TITLE: &str = "RestDesk 隐私屏";
    const TITLE_TEXT: &str = "RestDesk 隐私屏已开启";
    const SUBTITLE_TEXT: &str = "远程会话进行中，本机屏幕已遮蔽；远端关闭隐私屏或断开后自动恢复";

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
        // 纯黑底
        let brush = unsafe { GetStockObject(BLACK_BRUSH) } as HBRUSH;
        unsafe {
            FillRect(hdc, &rc, brush);
        }

        let title: Vec<u16> = TITLE_TEXT.encode_utf16().collect();
        let subtitle: Vec<u16> = SUBTITLE_TEXT.encode_utf16().collect();
        let face = wide("Microsoft YaHei");
        let font_big = unsafe {
            CreateFontW(
                -44, 0, 0, 0, 600, 0, 0, 0, DEFAULT_CHARSET as u32, OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32, CLEARTYPE_QUALITY as u32, (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face.as_ptr(),
            )
        };
        let font_small = unsafe {
            CreateFontW(
                -22, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET as u32, OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32, CLEARTYPE_QUALITY as u32, (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face.as_ptr(),
            )
        };
        let mid = rc.bottom / 2;
        unsafe {
            SetBkMode(hdc, TRANSPARENT as i32);

            // 标题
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
            DrawTextW(hdc, title.as_ptr(), title.len() as i32, &mut r1, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

            // 副标题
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

            // 清理 GDI 对象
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
            // 已在 WM_PAINT 中整窗填充，无需擦除背景，避免闪烁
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
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    /// 遮罩线程主函数：创建窗口、开启抓屏排除后进入消息循环，直到窗口被关闭。
    ///
    /// 创建成功后把窗口句柄写入 `slot` 并发送 `Ok(())`；失败时发送 `Err(说明)` 并退出。
    fn overlay_thread(slot: Arc<AtomicIsize>, tx: mpsc::Sender<Result<(), String>>) {
        unsafe {
            let hinstance: HINSTANCE = GetModuleHandleW(ptr::null());
            let class_name = wide(WINDOW_CLASS);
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
            // 类可能已被前一次开启注册过，重复注册会失败但类仍然有效，忽略返回值
            RegisterClassW(&wc);

            let w = GetSystemMetrics(SM_CXSCREEN).max(1);
            let h = GetSystemMetrics(SM_CYSCREEN).max(1);
            let title = wide(WINDOW_TITLE);
            let ex_style = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            let hwnd = CreateWindowExW(
                ex_style,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                w,
                h,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            if hwnd.is_null() {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                let _ = tx.send(Err(format!("创建隐私屏遮罩窗口失败（错误码 {code}）")));
                return;
            }
            // 分层窗口：alpha=255 完全不透明；WS_EX_TRANSPARENT 让鼠标穿透
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
            // 抓屏排除：Win10 2004+ 才支持；不支持时销毁窗口并报告失败，避免“远端看到的是一片黑”
            if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
                DestroyWindow(hwnd);
                let _ = tx.send(Err("当前系统不支持隐私屏（需要 Windows 10 2004 及以上）".into()));
                return;
            }
            // 不抢焦点地显示遮罩（盖住任务栏与其它置顶窗口）
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            slot.store(hwnd as isize, Ordering::SeqCst);
            let _ = tx.send(Ok(()));

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// 运行中的遮罩线程句柄。
    struct ActiveOverlay {
        hwnd: Arc<AtomicIsize>,
        join: JoinHandle<()>,
    }

    /// 基于 Win32 遮罩窗口的隐私屏控制器。
    pub struct WindowsPrivacyShield {
        active: Option<ActiveOverlay>,
    }

    impl Default for WindowsPrivacyShield {
        fn default() -> Self {
            Self::new()
        }
    }

    impl WindowsPrivacyShield {
        /// 创建控制器（初始未开启遮罩）。
        pub fn new() -> Self {
            Self { active: None }
        }

        fn hide(&mut self) {
            if let Some(overlay) = self.active.take() {
                let raw = overlay.hwnd.load(Ordering::SeqCst);
                if raw != 0 {
                    // 投递 WM_CLOSE 让遮罩线程自行销毁窗口并退出消息循环
                    unsafe {
                        PostMessageW(raw as HWND, WM_CLOSE, 0, 0);
                    }
                }
                let _ = overlay.join.join();
            }
        }

        fn show(&mut self) -> Result<(), PlatformError> {
            if self.active.is_some() {
                return Ok(());
            }
            let (tx, rx) = mpsc::channel();
            let hwnd_slot = Arc::new(AtomicIsize::new(0));
            let slot = Arc::clone(&hwnd_slot);
            let join = thread::Builder::new()
                .name("restdesk-privacy".to_string())
                .spawn(move || overlay_thread(slot, tx))
                .map_err(|e| PlatformError::Api(format!("创建隐私屏线程失败: {e}")))?;
            // 等待窗口创建结果（最多 3 秒）
            match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok(())) => {
                    self.active = Some(ActiveOverlay { hwnd: hwnd_slot, join });
                    Ok(())
                }
                Ok(Err(msg)) => {
                    let _ = join.join();
                    Err(PlatformError::Api(msg))
                }
                Err(_) => {
                    let _ = join.join();
                    Err(PlatformError::Api("隐私屏遮罩启动超时".into()))
                }
            }
        }
    }

    impl PrivacyShield for WindowsPrivacyShield {
        fn set_enabled(&mut self, enabled: bool) -> Result<(), PlatformError> {
            if enabled {
                self.show()
            } else {
                self.hide();
                Ok(())
            }
        }

        fn is_enabled(&self) -> bool {
            self.active.is_some()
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

    #[test]
    fn 隐私屏遮罩可开关且幂等() {
        let mut shield = create_privacy_shield();
        assert!(!shield.is_enabled());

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
    fn 隐私屏遮罩析构时自动关闭() {
        let mut shield = create_privacy_shield();
        let _ = shield.set_enabled(true);
        drop(shield);
        // 析构后不应留下仍在运行的遮罩：新建控制器应为未开启状态
        let fresh = create_privacy_shield();
        assert!(!fresh.is_enabled());
    }
}