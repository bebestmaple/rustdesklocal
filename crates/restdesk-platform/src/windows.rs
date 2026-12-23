//! Windows 平台实现：
//! - 屏幕采集：GDI `BitBlt` 抓到 32 位 DIB 内存，再转换为 RGB24
//! - 键鼠注入：`SendInput`（鼠标绝对坐标归一化到 0..=65535）
//! - 剪贴板：`CF_UNICODETEXT` 文本与 `CF_HDROP` 文件列表读写 + `GetClipboardSequenceNumber` 变化检测
//! - DPI：`SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`

use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;

use restdesk_protocol::{InputEvent, KeyCode, MouseButton};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
    MOUSEINPUT, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, SendInput,
};
use windows_sys::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::PlatformError;
use crate::clipboard::ClipboardAccess;
use crate::input::InputSink;
use crate::keymap::{self, VirtualKey};
use crate::screen::{ScreenFrame, ScreenSource, bgra_to_rgb};

/// 剪贴板文本格式常量（`CF_UNICODETEXT`）。
const CF_UNICODETEXT: u32 = 13;
/// 剪贴板文件列表格式常量（`CF_HDROP`）。
const CF_HDROP: u32 = 15;

// ============================== DPI 感知 ==============================

/// 启用每显示器 DPI 感知（V2），保证屏幕尺寸与坐标为物理像素。
pub fn enable_dpi_awareness() {
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // 可能已被系统或其它库设置过，失败无需处理
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

// ============================== 屏幕采集 ==============================

/// 基于 GDI 的屏幕采集源（采集主显示器画面）。
///
/// 内部长期持有一个内存 DC 与 32 位 DIB 位图：每帧只需一次 `BitBlt`，
/// 然后从 DIB 像素内存转换出 RGB24，避免每帧创建/销毁 GDI 对象。
pub struct GdiScreenSource {
    screen_dc: HDC,
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    /// DIB 像素首地址（BGRA，top-down）
    bits: *mut u8,
    width: u32,
    height: u32,
}

// 安全性：GDI 句柄由本结构独占持有，创建后会被移动到推流线程并只在该线程访问；
// 不在多个线程间同时使用。
unsafe impl Send for GdiScreenSource {}

impl GdiScreenSource {
    /// 创建采集源并绑定当前主显示器。
    pub fn new() -> Result<Self, PlatformError> {
        unsafe {
            let w = GetSystemMetrics(SM_CXSCREEN);
            let h = GetSystemMetrics(SM_CYSCREEN);
            if w <= 0 || h <= 0 {
                return Err(PlatformError::NoDisplay);
            }
            let screen_dc = GetDC(ptr::null_mut());
            if screen_dc.is_null() {
                return Err(PlatformError::Api("GetDC(NULL) 失败".into()));
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(ptr::null_mut(), screen_dc);
                return Err(PlatformError::Api("CreateCompatibleDC 失败".into()));
            }

            // 32 位 top-down DIB：像素排列为 B,G,R,A(未使用)
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut c_void = ptr::null_mut();
            let dib = CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
            if dib.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                ReleaseDC(ptr::null_mut(), screen_dc);
                return Err(PlatformError::Api("CreateDIBSection 失败".into()));
            }
            let old_obj = SelectObject(mem_dc, dib as HGDIOBJ);
            if old_obj.is_null() {
                DeleteObject(dib as HGDIOBJ);
                DeleteDC(mem_dc);
                ReleaseDC(ptr::null_mut(), screen_dc);
                return Err(PlatformError::Api("SelectObject 失败".into()));
            }
            Ok(Self {
                screen_dc,
                mem_dc,
                dib,
                old_obj,
                bits: bits as *mut u8,
                width: w as u32,
                height: h as u32,
            })
        }
    }

    }

impl ScreenSource for GdiScreenSource {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn capture(&mut self, out: &mut ScreenFrame) -> Result<(), PlatformError> {
        let ok = unsafe {
            BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                self.screen_dc,
                0,
                0,
                SRCCOPY,
            )
        };
        if ok == 0 {
            return Err(PlatformError::Api("BitBlt 抓屏失败".into()));
        }
        let len = (self.width as usize) * (self.height as usize) * 4;
        // 拷贝一份 DIB 内存再转换，避免转换期间画面继续刷新导致的读写竞态
        let src = unsafe { std::slice::from_raw_parts(self.bits, len) };
        bgra_to_rgb(src, self.width as usize, self.height as usize, &mut out.rgb)?;
        out.width = self.width;
        out.height = self.height;
        Ok(())
    }
}

impl Drop for GdiScreenSource {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_null() {
                // 先把旧对象选回，位图才能被安全删除
                SelectObject(self.mem_dc, self.old_obj);
                DeleteDC(self.mem_dc);
            }
            if !self.dib.is_null() {
                DeleteObject(self.dib as HGDIOBJ);
            }
            if !self.screen_dc.is_null() {
                ReleaseDC(ptr::null_mut(), self.screen_dc);
            }
        }
    }
}

// ============================== 键鼠注入 ==============================

/// 将像素坐标归一化到 `SendInput` 绝对坐标（0..=65535）。
///
/// `size` 为目标屏幕的像素尺寸；坐标越界时会被夹紧。
pub fn normalize_abs(coord: i32, size: i32) -> i32 {
    if size <= 1 {
        return 0;
    }
    let max_index = (size - 1) as i64;
    let c = (coord as i64).clamp(0, max_index);
    // 四舍五入：(c * 65535 + max_index / 2) / max_index
    ((c * 65535 + max_index / 2) / max_index) as i32
}

/// 基于 `SendInput` 的键鼠输入执行器。
pub struct WindowsInputSink;

impl Default for WindowsInputSink {
    fn default() -> Self {
        Self
    }
}

impl WindowsInputSink {
    /// 创建输入执行器。
    pub fn new() -> Self {
        Self
    }

    /// 取主屏像素尺寸（至少为 1，避免除零）。
    fn screen_size() -> (i32, i32) {
        unsafe {
            let w = GetSystemMetrics(SM_CXSCREEN);
            let h = GetSystemMetrics(SM_CYSCREEN);
            (w.max(1), h.max(1))
        }
    }

    /// 发送一次 `INPUT` 数组。
    fn send(input: &INPUT) {
        unsafe {
            SendInput(1, input as *const INPUT, size_of::<INPUT>() as i32);
        }
    }

    /// 鼠标绝对移动（可附带额外标志，例如按键）。
    fn mouse_abs(x: i32, y: i32, data: u32, flags: u32) {
        let (w, h) = Self::screen_size();
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: normalize_abs(x, w),
                    dy: normalize_abs(y, h),
                    mouseData: data,
                    dwFlags: flags | MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send(&input);
    }

    /// 鼠标相对/非移动类事件（按键、滚轮）。
    fn mouse_raw(data: u32, flags: u32) {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send(&input);
    }

    /// 键盘按下/抬起。
    fn key(code: KeyCode, pressed: bool) {
        let vk: VirtualKey = keymap::vk_for(code);
        if vk == 0 {
            return;
        }
        let mut flags: u32 = 0;
        if keymap::is_extended_key(code) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        Self::send(&input);
    }
}

impl InputSink for WindowsInputSink {
    fn dispatch(&mut self, event: &InputEvent) {
        match event {
            InputEvent::MouseMove { x, y } => {
                Self::mouse_abs(*x, *y, 0, 0);
            }
            InputEvent::MouseButton {
                button,
                pressed,
                x,
                y,
            } => {
                let flag = match (button, pressed) {
                    (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
                    (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
                    (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
                    (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
                    (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
                };
                // 先移到目标点，再按下/抬起，避免误点到上一次位置
                Self::mouse_abs(*x, *y, 0, 0);
                Self::mouse_raw(0, flag);
            }
            InputEvent::MouseWheel { delta, x, y } => {
                Self::mouse_abs(*x, *y, 0, 0);
                Self::mouse_raw(*delta as u32, MOUSEEVENTF_WHEEL);
            }
            InputEvent::Key { code, pressed } => {
                Self::key(*code, *pressed);
            }
        }
    }
}

// ============================== 剪贴板 ==============================

/// 基于 Win32 剪贴板的访问器。
pub struct WindowsClipboard;

impl Default for WindowsClipboard {
    fn default() -> Self {
        Self
    }
}

impl WindowsClipboard {
    /// 创建剪贴板访问器。
    pub fn new() -> Self {
        Self
    }
}

/// 打开剪贴板（可能被其他进程短暂占用，重试几次）。
fn open_clipboard_with_retry() -> bool {
    for _ in 0..8 {
        if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(8));
    }
    false
}

impl ClipboardAccess for WindowsClipboard {
    fn get_text(&mut self) -> Option<String> {
        unsafe {
            if !open_clipboard_with_retry() {
                return None;
            }
            let result = (|| {
                if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
                    return None;
                }
                let handle = GetClipboardData(CF_UNICODETEXT);
                if handle.is_null() {
                    return None;
                }
                let p = GlobalLock(handle) as *const u16;
                if p.is_null() {
                    return None;
                }
                // UTF-16 以 0 结尾；限制上限防止异常数据导致越界扫描
                let mut len = 0usize;
                const MAX_CHARS: usize = 4 * 1024 * 1024;
                while len < MAX_CHARS && *p.add(len) != 0 {
                    len += 1;
                }
                let text = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
                GlobalUnlock(handle);
                Some(text)
            })();
            CloseClipboard();
            result
        }
    }

    fn set_text(&mut self, text: &str) -> bool {
        unsafe {
            if !open_clipboard_with_retry() {
                return false;
            }
            let ok = (|| {
                if EmptyClipboard() == 0 {
                    return false;
                }
                let mut wide: Vec<u16> = text.encode_utf16().collect();
                wide.push(0);
                let bytes = wide.len() * 2;
                let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
                if hmem.is_null() {
                    return false;
                }
                let dst = GlobalLock(hmem) as *mut u8;
                if dst.is_null() {
                    GlobalFree(hmem);
                    return false;
                }
                ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, dst, bytes);
                GlobalUnlock(hmem);
                // 成功后内存归系统所有，不能再释放
                let r = SetClipboardData(CF_UNICODETEXT, hmem);
                if r.is_null() {
                    GlobalFree(hmem);
                    return false;
                }
                true
            })();
            CloseClipboard();
            ok
        }
    }

    fn get_files(&mut self) -> Vec<PathBuf> {
        unsafe {
            if !open_clipboard_with_retry() {
                return Vec::new();
            }
            let result = (|| {
                if IsClipboardFormatAvailable(CF_HDROP) == 0 {
                    return Vec::new();
                }
                let handle = GetClipboardData(CF_HDROP);
                if handle.is_null() {
                    return Vec::new();
                }
                let hdrop = handle as HDROP;
                // 0xFFFFFFFF 表示查询文件数量
                let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, ptr::null_mut(), 0);
                let mut out = Vec::new();
                for i in 0..count {
                    let len = DragQueryFileW(hdrop, i, ptr::null_mut(), 0) as usize;
                    if len == 0 {
                        continue;
                    }
                    let mut buf = vec![0u16; len + 1];
                    let n = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32) as usize;
                    if n > 0 {
                        buf.truncate(n);
                        out.push(PathBuf::from(String::from_utf16_lossy(&buf)));
                    }
                }
                out
            })();
            CloseClipboard();
            result
        }
    }

    fn set_files(&mut self, paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        unsafe {
            if !open_clipboard_with_retry() {
                return false;
            }
            let ok = (|| {
                if EmptyClipboard() == 0 {
                    return false;
                }
                // DROPFILES 头 + 每个路径（UTF-16、以 0 结尾）+ 额外一个 0 结尾
                let mut wide: Vec<u16> = Vec::new();
                for p in paths {
                    wide.extend(p.as_os_str().encode_wide());
                    wide.push(0);
                }
                wide.push(0);
                let header = DROPFILES {
                    pFiles: size_of::<DROPFILES>() as u32,
                    pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
                    fNC: 0,
                    fWide: 1,
                };
                let header_len = size_of::<DROPFILES>();
                let total = header_len + wide.len() * 2;
                let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total);
                if hmem.is_null() {
                    return false;
                }
                let dst = GlobalLock(hmem) as *mut u8;
                if dst.is_null() {
                    GlobalFree(hmem);
                    return false;
                }
                ptr::write(dst as *mut DROPFILES, header);
                ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, dst.add(header_len), wide.len() * 2);
                GlobalUnlock(hmem);
                // 成功后内存归系统所有，不能再释放
                let r = SetClipboardData(CF_HDROP, hmem);
                if r.is_null() {
                    GlobalFree(hmem);
                    return false;
                }
                true
            })();
            CloseClipboard();
            ok
        }
    }

    fn sequence_number(&self) -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::create_clipboard;
    use crate::system::enable_dpi_awareness;

    /// 系统剪贴板是全局共享资源，多个测试并行读写会互相破坏剪贴板内容甚至导致崩溃，
    /// 因此所有触碰真实剪贴板的测试都用同一把锁串行执行。
    static CLIPBOARD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn 绝对坐标归一化正确() {
        assert_eq!(normalize_abs(0, 1920), 0);
        assert_eq!(normalize_abs(1919, 1920), 65535);
        assert_eq!(normalize_abs(1920, 1920), 65535); // 越界夹紧
        assert_eq!(normalize_abs(-5, 1920), 0);
        assert_eq!(normalize_abs(100, 1), 0);
        assert_eq!(normalize_abs(100, 0), 0);
        // 中点附近约为一半
        let mid = normalize_abs(960, 1921);
        assert!((mid - 32767).abs() <= 1, "mid={mid}");
        // 四舍五入边界
        assert_eq!(normalize_abs(1, 2), 65535);
        assert_eq!(normalize_abs(0, 2), 0);
    }

    #[test]
    fn gdi_真实采集一帧() {
        enable_dpi_awareness();
        let src = match GdiScreenSource::new() {
            Ok(s) => s,
            Err(PlatformError::NoDisplay) => return, // 无显示环境跳过
            Err(e) => panic!("创建 GDI 采集源失败: {e}"),
        };
        let (w, h) = src.dimensions();
        assert!(w > 0 && h > 0);
        let mut src = src;
        let mut frame = ScreenFrame::default();
        src.capture(&mut frame).unwrap();
        assert_eq!(frame.width, w);
        assert_eq!(frame.height, h);
        assert_eq!(frame.rgb.len(), (w * h * 3) as usize);
        // 连续两帧都应成功（验证缓冲复用）
        src.capture(&mut frame).unwrap();
        assert_eq!(frame.rgb.len(), (w * h * 3) as usize);
        assert_eq!(src.dimensions(), (w, h));
    }

    #[test]
    fn windows_剪贴板写入读回() {
        let _guard = CLIPBOARD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cb = create_clipboard();
        let old = cb.get_text();
        let marker = format!("RestDesk 剪贴板自测 {}", std::process::id());
        assert!(cb.set_text(&marker), "写入剪贴板失败");
        assert_eq!(cb.get_text().as_deref(), Some(marker.as_str()));
        let seq1 = cb.sequence_number();
        assert!(cb.set_text("restdesk-second"));
        assert_eq!(cb.get_text().as_deref(), Some("restdesk-second"));
        // 序列号在内容变化后应发生变化（正常情况下递增）
        assert_ne!(seq1, cb.sequence_number());
        // 恢复原剪贴板内容
        if let Some(old) = old {
            cb.set_text(&old);
        }
    }

    #[test]
    fn windows_输入执行器构造与空事件安全() {
        let mut sink = WindowsInputSink::new();
        let _ = WindowsInputSink::default();
        // 不发送真实输入事件（避免影响用户桌面），仅验证构造与屏幕尺寸获取安全
        let (w, h) = WindowsInputSink::screen_size();
        assert!(w >= 1 && h >= 1);
        let _ = &mut sink;
    }

    #[test]
    fn windows_剪贴板默认构造可用() {
        let _guard = CLIPBOARD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = WindowsClipboard::default();
        let mut cb = WindowsClipboard::new();
        // 读取当前剪贴板不应崩溃
        let _ = cb.get_text();
        let _ = cb.get_files();
        let _ = cb.sequence_number();
    }

    #[test]
    fn windows_剪贴板文件列表写入读回() {
        let _guard = CLIPBOARD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut cb = create_clipboard();
        // 保存原来的剪贴板（文本或文件列表二选一），测试结束后恢复
        let old_files = cb.get_files();
        let old_text = if old_files.is_empty() { cb.get_text() } else { None };

        let dir = std::env::temp_dir();
        let f1 = dir.join(format!("restdesk-clip-{}-一.txt", std::process::id()));
        let f2 = dir.join(format!("restdesk-clip-{}-二.txt", std::process::id()));
        let _ = std::fs::write(&f1, "a");
        let _ = std::fs::write(&f2, "b");

        let paths = vec![f1.clone(), f2.clone()];
        assert!(cb.set_files(&paths), "写入文件剪贴板失败");
        let back = cb.get_files();
        assert_eq!(back.len(), 2, "读回文件数量不符: {back:?}");
        // 盘符大小写可能被系统规范化，统一按忽略大小写比较
        assert!(back[0].to_string_lossy().eq_ignore_ascii_case(&f1.to_string_lossy()), "back={back:?}");
        assert!(back[1].to_string_lossy().eq_ignore_ascii_case(&f2.to_string_lossy()), "back={back:?}");
        assert_eq!(cb.get_text(), None, "文件列表存在时不应读到文本");

        // 空列表应被拒绝
        assert!(!cb.set_files(&[]));

        // 写回文本后文件列表消失
        assert!(cb.set_text("restdesk-text"));
        assert!(cb.get_files().is_empty());
        assert_eq!(cb.get_text().as_deref(), Some("restdesk-text"));

        // 恢复原剪贴板
        if !old_files.is_empty() {
            let _ = cb.set_files(&old_files);
        } else if let Some(old_text) = old_text {
            let _ = cb.set_text(&old_text);
        }
        let _ = std::fs::remove_file(&f1);
        let _ = std::fs::remove_file(&f2);
    }
}