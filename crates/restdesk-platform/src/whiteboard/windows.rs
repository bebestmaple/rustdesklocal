//! Windows 白板覆盖层：透明、置顶、点击穿透、跳过任务栏的分层窗口。
//!
//! 窗口层实现参照 RustDesk `whiteboard/windows.rs`（透明置顶点击穿透覆盖虚拟桌面），
//! 绘制复用 `paint.rs` 中照搬的 RustDesk tiny-skia 逻辑，图像通过 `UpdateLayeredWindow` 提交。

use std::ffi::c_void;
use std::ptr;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use tiny_skia::Pixmap;
use windows_sys::Win32::Foundation::{HWND, POINT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassW, SW_SHOWNOACTIVATE, ShowWindow, TranslateMessage, ULW_ALPHA, UnregisterClassW,
    UpdateLayeredWindow, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::WhiteboardSink;
use super::paint::{WhiteboardEvent, WhiteboardPainter};

static KEY: &str = "connection";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 通过通道把白板事件转发给覆盖层窗口线程。
pub(super) struct ChannelSink {
    tx: Sender<WhiteboardEvent>,
}

impl WhiteboardSink for ChannelSink {
    fn update(&mut self, event: WhiteboardEvent) {
        let _ = self.tx.send(event);
    }
}

/// 启动覆盖层窗口线程并等待窗口创建完成。
pub(super) fn create_whiteboard_sink() -> Result<ChannelSink, crate::PlatformError> {
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel();
    thread::Builder::new()
        .name("restdesk-whiteboard-overlay".to_string())
        .spawn(move || {
            let result = run_overlay(rx, &ready_tx);
            if let Err(err) = result {
                log::error!("白板覆盖层线程退出: {err}");
            }
        })
        .map_err(|e| crate::PlatformError::Api(format!("启动白板覆盖层线程失败: {e}")))?;
    match ready_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => Ok(ChannelSink { tx }),
        Ok(Err(err)) => Err(crate::PlatformError::Api(err)),
        Err(err) => Err(crate::PlatformError::Api(format!(
            "等待白板覆盖层就绪失败: {err}"
        ))),
    }
}

/// 覆盖层窗口线程主循环。
fn run_overlay(
    rx: mpsc::Receiver<WhiteboardEvent>,
    ready_tx: &Sender<Result<(), String>>,
) -> Result<(), String> {
    let displays = match crate::list_displays() {
        Ok(displays) => displays,
        Err(e) => {
            let err = format!("枚举显示器失败，无法创建白板覆盖层: {e}");
            let _ = ready_tx.send(Err(err.clone()));
            return Err(err);
        }
    };
    if displays.is_empty() {
        let err = "没有可用显示器，无法创建白板覆盖层".to_string();
        let _ = ready_tx.send(Err(err.clone()));
        return Err(err);
    }
    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for display in &displays {
        let x = display.origin_x;
        let y = display.origin_y;
        let w = display.width as i32;
        let h = display.height as i32;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + w);
        max_y = max_y.max(y + h);
    }
    let width = (max_x - min_x).max(0) as u32;
    let height = (max_y - min_y).max(0) as u32;
    if width == 0 || height == 0 {
        let err = "虚拟桌面尺寸无效，无法创建白板覆盖层".to_string();
        let _ = ready_tx.send(Err(err.clone()));
        return Err(err);
    }

    let mut painter = WhiteboardPainter::new(min_x, min_y);
    let Some(mut pixmap) = Pixmap::new(width, height) else {
        let err = "创建白板画布失败".to_string();
        let _ = ready_tx.send(Err(err.clone()));
        return Err(err);
    };

    unsafe {
        let hinstance = GetModuleHandleW(ptr::null());
        let class_name = wide(&format!(
            "RestDeskWhiteboardOverlay{}",
            GetCurrentThreadId()
        ));
        let title = wide("RustDeskLocal whiteboard");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(DefWindowProcW),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);
        let ex_style =
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let hwnd = CreateWindowExW(
            ex_style,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            min_x,
            min_y,
            width as i32,
            height as i32,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        );
        if hwnd.is_null() {
            let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            UnregisterClassW(class_name.as_ptr(), hinstance);
            let err = format!("创建白板覆盖层窗口失败（错误码 {code}）");
            let _ = ready_tx.send(Err(err.clone()));
            return Err(err);
        }

        let screen_dc = GetDC(ptr::null_mut());
        let mem_dc = if screen_dc.is_null() {
            ptr::null_mut()
        } else {
            CreateCompatibleDC(screen_dc)
        };
        if screen_dc.is_null() || mem_dc.is_null() {
            if !mem_dc.is_null() {
                DeleteDC(mem_dc);
            }
            if !screen_dc.is_null() {
                ReleaseDC(ptr::null_mut(), screen_dc);
            }
            DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), hinstance);
            let err = "创建白板覆盖层绘图上下文失败".to_string();
            let _ = ready_tx.send(Err(err.clone()));
            return Err(err);
        }

        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = width as i32;
        bmi.bmiHeader.biHeight = -(height as i32);
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = ptr::null_mut();
        let dib = CreateDIBSection(
            screen_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            ptr::null_mut(),
            0,
        );
        if dib.is_null() || bits.is_null() {
            DeleteDC(mem_dc);
            ReleaseDC(ptr::null_mut(), screen_dc);
            DestroyWindow(hwnd);
            UnregisterClassW(class_name.as_ptr(), hinstance);
            let err = "创建白板覆盖层位图失败".to_string();
            let _ = ready_tx.send(Err(err.clone()));
            return Err(err);
        }
        let old_obj = SelectObject(mem_dc, dib as _);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = ready_tx.send(Ok(()));

        let result = overlay_loop(
            rx,
            hwnd,
            mem_dc,
            screen_dc,
            dib,
            old_obj,
            bits as *mut u8,
            &mut painter,
            &mut pixmap,
            min_x,
            min_y,
            width,
            height,
        );

        SelectObject(mem_dc, old_obj);
        DeleteObject(dib as _);
        DeleteDC(mem_dc);
        ReleaseDC(ptr::null_mut(), screen_dc);
        DestroyWindow(hwnd);
        UnregisterClassW(class_name.as_ptr(), hinstance);
        result
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn overlay_loop(
    rx: mpsc::Receiver<WhiteboardEvent>,
    hwnd: HWND,
    mem_dc: windows_sys::Win32::Graphics::Gdi::HDC,
    _screen_dc: windows_sys::Win32::Graphics::Gdi::HDC,
    _dib: windows_sys::Win32::Graphics::Gdi::HBITMAP,
    _old_obj: windows_sys::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut u8,
    painter: &mut WhiteboardPainter,
    pixmap: &mut Pixmap,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let mut dirty = false;
    let mut logged_update_error = false;
    let pt_dst = POINT {
        x: origin_x,
        y: origin_y,
    };
    let size = SIZE {
        cx: width as i32,
        cy: height as i32,
    };
    let pt_src = POINT { x: 0, y: 0 };
    unsafe {
        loop {
            match rx.recv_timeout(Duration::from_millis(16)) {
                Ok(WhiteboardEvent::Exit) => break,
                Ok(event) => {
                    painter.apply(KEY, &event);
                    dirty = true;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // 排空同一批到达的事件
            let mut exit = false;
            while let Ok(event) = rx.try_recv() {
                if matches!(event, WhiteboardEvent::Exit) {
                    exit = true;
                    break;
                }
                painter.apply(KEY, &event);
                dirty = true;
            }
            if exit {
                break;
            }

            // 处理窗口消息，保持窗口响应系统关闭/销毁通知
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            if dirty || painter.has_active_animations() {
                painter.paint(pixmap);
                let src = pixmap.data();
                let len = (width as usize)
                    .saturating_mul(height as usize)
                    .saturating_mul(4)
                    .min(src.len());
                if len > 0 {
                    let dst = std::slice::from_raw_parts_mut(bits, len);
                    // 照搬 RustDesk 的通道顺序约定：tiny-skia 缓冲按 B,G,R,A 字节序写入，
                    // 与 Win32 分层窗口 32 位预乘 DIB 的 BGRA 布局一致，无需再交换通道。
                    dst.copy_from_slice(&src[..len]);
                }
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let ok = UpdateLayeredWindow(
                    hwnd,
                    ptr::null_mut(),
                    &pt_dst,
                    &size,
                    mem_dc,
                    &pt_src,
                    0,
                    &blend,
                    ULW_ALPHA,
                );
                if ok == 0 && !logged_update_error {
                    logged_update_error = true;
                    log::warn!(
                        "白板覆盖层提交图像失败: {}",
                        std::io::Error::last_os_error()
                    );
                }
                dirty = false;
            }
        }
    }
    Ok(())
}
