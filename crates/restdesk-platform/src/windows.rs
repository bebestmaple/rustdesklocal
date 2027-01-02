//! Windows 平台实现：
//! - 屏幕采集：GDI `BitBlt` 抓到 32 位 DIB 内存，再转换为 RGB24（支持多显示器按序号采集）
//! - 键鼠注入：`SendInput`（鼠标按虚拟桌面归一化、支持多显示器视口；键盘支持 Unicode 直传与修饰键同步）
//! - 剪贴板：`CF_UNICODETEXT` 文本、`CF_HDROP` 文件列表、`CF_DIB`/PNG 图片读写 + 变化检测
//! - DPI：`SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)`

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::io::Cursor;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::ptr;
use std::time::{Duration, Instant};

use restdesk_protocol::{DisplayInfo, InputEvent, KeyCode, KeyboardMode, MouseButton};
use windows_sys::Win32::Foundation::{
    CloseHandle, FALSE, GlobalFree, HANDLE, LPARAM, LUID, RECT, TRUE,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_BITFIELDS, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC,
    GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
    SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Shutdown::{
    EWX_FORCE, EWX_FORCEIFHUNG, EWX_REBOOT, ExitWindowsEx, LockWorkStation,
    SHTDN_REASON_MAJOR_APPLICATION,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, DESKTOP_WRITEOBJECTS,
    GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenProcessToken,
};

/// `MONITORINFO::dwFlags` 中的“主显示器”标志位。
const MONITORINFOF_PRIMARY: u32 = 1;
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    BlockInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC_EX,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW, SendInput,
};
use windows_sys::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowRect, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
    SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use image::{ImageFormat, RgbaImage};

use crate::PlatformError;
use crate::clipboard::ClipboardAccess;
use crate::input::InputSink;
use crate::keymap::{self, VirtualKey};
use crate::screen::{ScreenFrame, ScreenSource, bgra_to_rgb};

/// 剪贴板文本格式常量（`CF_UNICODETEXT`）。
const CF_UNICODETEXT: u32 = 13;
/// 剪贴板文件列表格式常量（`CF_HDROP`）。
const CF_HDROP: u32 = 15;
/// 剪贴板设备无关位图格式常量（`CF_DIB`）。
const CF_DIB: u32 = 8;

/// 远程注入事件的 `dwExtraInfo` 标记：隐私屏锁定本机键鼠时，
/// 低级钩子只放行带该标记的注入事件，从而“锁本地但不锁远端控制”。
pub const INJECT_EXTRA_INFO: usize = 0x5244_534B; // "RDSK"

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

// ============================== 输入桌面切换与系统动作 ==============================

/// 线程最近一次成功绑定的输入桌面句柄：切换时关闭旧句柄，避免句柄泄漏。
struct BoundDesktop(isize);

impl Drop for BoundDesktop {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                CloseDesktop(self.0 as _);
            }
        }
    }
}

thread_local! {
    static BOUND_DESKTOP: RefCell<Option<BoundDesktop>> = const { RefCell::new(None) };
}

/// 读取桌面对象名称（用于判断当前线程桌面是否就是输入桌面）。
fn desktop_name(desktop: HANDLE) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            buf.as_mut_ptr() as *mut c_void,
            (buf.len() * size_of::<u16>()) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

/// 当前线程所在桌面的名称（测试与桌面切换判断使用）。
pub fn current_thread_desktop_name() -> String {
    unsafe {
        let h = GetThreadDesktop(GetCurrentThreadId());
        if h.is_null() {
            return String::new();
        }
        desktop_name(h).unwrap_or_default()
    }
}

/// 把当前线程附着到系统当前的输入桌面。
///
/// 锁屏/登录界面/UAC 安全桌面下，输入桌面会切换到 `Winlogon`；以 SYSTEM 在活动控制台
/// 会话中运行时，采集线程和输入注入线程调用本函数即可跟随切换。普通权限进程调用失败时
/// 返回 `false`，调用方保持原桌面继续工作。
///
/// 返回值仅表示本次是否发生了桌面切换；无权限或桌面未变化均返回 `false`。
pub fn select_input_desktop() -> bool {
    unsafe {
        let input = OpenInputDesktop(
            0,
            0,
            DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | DESKTOP_SWITCHDESKTOP,
        );
        if input.is_null() {
            return false;
        }
        let current = GetThreadDesktop(GetCurrentThreadId());
        let same = match (desktop_name(current), desktop_name(input)) {
            (Some(a), Some(b)) => a == b,
            _ => false,
        };
        if same {
            CloseDesktop(input);
            return false;
        }
        if SetThreadDesktop(input) == 0 {
            CloseDesktop(input);
            return false;
        }
        // SetThreadDesktop 成功后由线程持有桌面对象；保存句柄并在下次切换时关闭旧句柄。
        BOUND_DESKTOP.with(|cell| {
            cell.borrow_mut().replace(BoundDesktop(input as isize));
        });
        log::debug!(
            "已切换输入桌面: {}",
            desktop_name(input).unwrap_or_default()
        );
        true
    }
}

/// 启用当前进程令牌中的 `SeShutdownPrivilege`。
fn enable_shutdown_privilege() -> Result<(), String> {
    unsafe {
        let mut token: HANDLE = ptr::null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        ) == 0
        {
            return Err(format!(
                "打开进程令牌失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut luid = LUID {
            LowPart: 0,
            HighPart: 0,
        };
        if LookupPrivilegeValueW(ptr::null(), SE_SHUTDOWN_NAME, &mut luid) == 0 {
            CloseHandle(token);
            return Err(format!(
                "查询关机权限失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let ok = AdjustTokenPrivileges(token, 0, &privileges, 0, ptr::null_mut(), ptr::null_mut());
        let err = std::io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 || err.raw_os_error() != Some(0) {
            return Err(format!("启用关机权限失败: {err}"));
        }
        Ok(())
    }
}

/// 锁定当前活动会话的工作站（需要在交互会话中执行）。
pub fn lock_workstation() -> Result<(), String> {
    let ok = unsafe { LockWorkStation() };
    if ok == 0 {
        return Err(format!(
            "锁定工作站失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// 阻止或恢复被控端本机用户的键盘/鼠标输入（参照 RustDesk `platform::block_input`）。
///
/// 直接使用 Win32 `BlockInput`，调用线程需要足够的权限（服务/管理员进程可正常生效）；
/// 失败时返回系统错误，由会话层通过 `BackNotification` 回执给主控端。
pub fn block_input(enabled: bool) -> Result<(), String> {
    // SAFETY: BlockInput 仅接收布尔参数，无指针参数；成功后由同一进程调用 FALSE 恢复。
    let ok = unsafe { BlockInput(if enabled { TRUE } else { FALSE }) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// 强制重启本机（需要管理员/SYSTEM 权限，立即重启并忽略挂起询问）。
pub fn restart_workstation() -> Result<(), String> {
    enable_shutdown_privilege()?;
    let ok = unsafe {
        ExitWindowsEx(
            EWX_REBOOT | EWX_FORCE | EWX_FORCEIFHUNG,
            SHTDN_REASON_MAJOR_APPLICATION,
        )
    };
    if ok == 0 {
        return Err(format!(
            "重启系统调用失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

// ============================== 显示器枚举与屏幕采集 ==============================

/// 一个物理显示器的矩形区域与主屏标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MonitorRect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) primary: bool,
}

unsafe extern "system" fn monitor_enum_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> i32 {
    unsafe {
        let list = &mut *(lparam as *mut Vec<MonitorRect>);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) != 0 {
            let r = mi.rcMonitor;
            if r.right > r.left && r.bottom > r.top {
                list.push(MonitorRect {
                    left: r.left,
                    top: r.top,
                    width: (r.right - r.left) as u32,
                    height: (r.bottom - r.top) as u32,
                    primary: (mi.dwFlags & MONITORINFOF_PRIMARY) != 0,
                });
            }
        }
    }
    1
}

/// 枚举全部显示器并按虚拟桌面坐标排序（保证序号稳定）；无结果时回退到主屏尺寸。
pub(crate) fn enumerate_monitors() -> Vec<MonitorRect> {
    let mut list: Vec<MonitorRect> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            ptr::null_mut(),
            ptr::null(),
            Some(monitor_enum_proc),
            &mut list as *mut _ as LPARAM,
        );
    }
    list.sort_by_key(|m| (m.left, m.top));
    if list.is_empty() {
        let w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        if w > 0 && h > 0 {
            list.push(MonitorRect {
                left: 0,
                top: 0,
                width: w as u32,
                height: h as u32,
                primary: true,
            });
        }
    }
    list
}

/// 返回当前前台窗口矩形中心点（虚拟桌面坐标）；无前台窗口或 API 失败返回 `None`。
///
/// 参照 RustDesk `get_focused_display`：以窗口中心归属判断窗口所在显示器。
pub fn focused_window_center() -> Option<(i32, i32)> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(hwnd, &mut rect) == 0 {
            return None;
        }
        Some((
            rect.left + (rect.right - rect.left) / 2,
            rect.top + (rect.bottom - rect.top) / 2,
        ))
    }
}

/// 枚举显示器列表，供协议握手时下发给主控端做多显示器切换。
pub fn list_displays() -> Result<Vec<DisplayInfo>, PlatformError> {
    let monitors = enumerate_monitors();
    if monitors.is_empty() {
        return Err(PlatformError::NoDisplay);
    }
    Ok(monitors
        .iter()
        .enumerate()
        .map(|(i, m)| DisplayInfo {
            index: i as u32,
            name: format!("显示器 {}", i + 1),
            width: m.width,
            height: m.height,
            origin_x: m.left,
            origin_y: m.top,
            primary: m.primary,
        })
        .collect())
}

/// 基于 GDI 的屏幕采集源（默认采集主显示器，可按序号采集任意显示器）。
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
    /// 该显示器左上角在虚拟桌面中的坐标（BitBlt 源坐标）
    origin_x: i32,
    origin_y: i32,
    /// 创建 `screen_dc` 时线程所在的桌面名；切换输入桌面后需要重新获取屏幕 DC
    desktop_name: String,
}

// 安全性：GDI 句柄由本结构独占持有，创建后会被移动到推流线程并只在该线程访问；
// 不在多个线程间同时使用。
unsafe impl Send for GdiScreenSource {}

impl GdiScreenSource {
    /// 创建采集源并绑定当前主显示器。
    pub fn new() -> Result<Self, PlatformError> {
        let monitors = enumerate_monitors();
        let m = monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| monitors.first())
            .copied()
            .ok_or(PlatformError::NoDisplay)?;
        Self::new_with_rect(m)
    }

    /// 按显示器序号（来自 [`list_displays`]）创建采集源。
    pub fn new_for(index: u32) -> Result<Self, PlatformError> {
        let monitors = enumerate_monitors();
        let m = monitors
            .get(index as usize)
            .copied()
            .ok_or_else(|| PlatformError::Api(format!("显示器序号不存在: {index}")))?;
        Self::new_with_rect(m)
    }

    pub(crate) fn new_with_rect(m: MonitorRect) -> Result<Self, PlatformError> {
        // 采集源可能在后端服务模式下创建于非输入桌面，先跟随当前输入桌面
        select_input_desktop();
        let desktop_name = current_thread_desktop_name();
        unsafe {
            let w = m.width as i32;
            let h = m.height as i32;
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
                origin_x: m.left,
                origin_y: m.top,
                desktop_name,
            })
        }
    }

    /// 输入桌面切换后，在当前线程重新获取屏幕 DC（旧 DC 仍指向切换前的桌面）。
    fn rebind_desktop(&mut self, name: String) -> Result<(), PlatformError> {
        let new_dc = unsafe { GetDC(ptr::null_mut()) };
        if new_dc.is_null() {
            return Err(PlatformError::Api("GetDC(NULL) 失败".into()));
        }
        if !self.screen_dc.is_null() {
            unsafe {
                ReleaseDC(ptr::null_mut(), self.screen_dc);
            }
        }
        self.screen_dc = new_dc;
        self.desktop_name = name;
        Ok(())
    }
}

impl ScreenSource for GdiScreenSource {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn capture(&mut self, out: &mut ScreenFrame) -> Result<(), PlatformError> {
        // 锁屏/登录界面/UAC 安全桌面下跟随系统输入桌面，重新绑定屏幕 DC 再抓屏
        select_input_desktop();
        let name = current_thread_desktop_name();
        if name != self.desktop_name {
            self.rebind_desktop(name)?;
        }
        let ok = unsafe {
            BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                self.screen_dc,
                self.origin_x,
                self.origin_y,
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

/// 把“当前显示器视口内的像素坐标”换算为虚拟桌面坐标系下的 `SendInput` 绝对坐标。
///
/// - `coord`：视口内坐标（0..viewport_size）
/// - `viewport_origin` / `viewport_size`：当前控制显示器在虚拟桌面中的位置与大小
/// - `virtual_origin` / `virtual_size`：整个虚拟桌面的位置与大小（`SM_XVIRTUALSCREEN` 等）
pub fn normalize_virtual(
    coord: i32,
    viewport_origin: i32,
    viewport_size: u32,
    virtual_origin: i32,
    virtual_size: i32,
) -> i32 {
    let vp = (viewport_size.max(1) - 1) as i32;
    let c = coord.clamp(0, vp);
    let abs = viewport_origin.saturating_add(c) - virtual_origin;
    normalize_abs(abs, virtual_size)
}

/// 把文本按 UTF-16 码元展开（BMP 字符 1 个码元，表情等补充平面字符 2 个码元），
/// 供 `KEYEVENTF_UNICODE` 逐码元注入。
pub fn utf16_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// 基于 `SendInput` 的键鼠输入执行器。
pub struct WindowsInputSink {
    viewport_x: i32,
    viewport_y: i32,
    viewport_w: u32,
    viewport_h: u32,
    ctrl: bool,
    shift: bool,
    alt: bool,
    alt_right: bool,
    meta: bool,
    /// 当前仍按下的按键及按下时刻（参照 RustDesk `KEYS_DOWN`），用于权限收回、
    /// 超时释放和会话结束时补发抬起事件。
    pressed_keys: HashMap<KeyCode, (KeyboardMode, Instant)>,
    /// 当前仍按下的鼠标按键，权限收回或会话结束时补发抬起。
    pressed_buttons: HashSet<MouseButton>,
}

impl Default for WindowsInputSink {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsInputSink {
    /// 创建输入执行器，视口默认取主显示器。
    pub fn new() -> Self {
        let (vx, vy, vw, vh) = Self::virtual_screen();
        let (px, py, pw, ph) = match enumerate_monitors().into_iter().find(|m| m.primary) {
            Some(m) => (m.left, m.top, m.width, m.height),
            None => (vx, vy, vw.max(1) as u32, vh.max(1) as u32),
        };
        Self {
            viewport_x: px,
            viewport_y: py,
            viewport_w: pw.max(1),
            viewport_h: ph.max(1),
            ctrl: false,
            shift: false,
            alt: false,
            alt_right: false,
            meta: false,
            pressed_keys: HashMap::new(),
            pressed_buttons: HashSet::new(),
        }
    }

    /// 虚拟桌面（全部显示器并集）的位置与尺寸。
    fn virtual_screen() -> (i32, i32, i32, i32) {
        unsafe {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            (x, y, w, h)
        }
    }

    /// 取主屏像素尺寸（至少为 1，避免除零）。
    #[cfg(test)]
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
    fn mouse_abs(&self, x: i32, y: i32, data: u32, flags: u32) {
        let (vx, vy, vw, vh) = Self::virtual_screen();
        let nx = normalize_virtual(x, self.viewport_x, self.viewport_w, vx, vw);
        let ny = normalize_virtual(y, self.viewport_y, self.viewport_h, vy, vh);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: data,
                    dwFlags: flags
                        | MOUSEEVENTF_MOVE
                        | MOUSEEVENTF_ABSOLUTE
                        | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: INJECT_EXTRA_INFO,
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
                    dwExtraInfo: INJECT_EXTRA_INFO,
                },
            },
        };
        Self::send(&input);
    }

    /// 键盘按下/抬起（虚拟键码，传统模式与翻译模式特殊键使用）。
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
                    dwExtraInfo: INJECT_EXTRA_INFO,
                },
            },
        };
        Self::send(&input);
    }

    /// 键盘按下/抬起（扫描码注入，1:1 传输模式：由被控端键盘布局映射物理键位）。
    fn key_scancode(code: KeyCode, pressed: bool) {
        let vk: VirtualKey = keymap::vk_for(code);
        if vk == 0 {
            return;
        }
        // SAFETY: MapVirtualKeyW 为纯查询函数，vk 为合法虚拟键码。
        let mapped = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX) };
        let scan = (mapped & 0xff) as u16;
        if scan == 0 {
            Self::key(code, pressed);
            return;
        }
        let mut flags: u32 = KEYEVENTF_SCANCODE;
        let extended_scan = ((mapped >> 8) & 0xff) == 0xe0 || ((mapped >> 8) & 0xff) == 0xe1;
        if extended_scan || keymap::is_extended_key(code) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !pressed {
            flags |= KEYEVENTF_KEYUP;
        }
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECT_EXTRA_INFO,
                },
            },
        };
        Self::send(&input);
    }

    /// Unicode 码元注入（按下或抬起）。
    fn unicode_unit(unit: u16, pressed: bool) {
        let flags = KEYEVENTF_UNICODE | if pressed { 0 } else { KEYEVENTF_KEYUP };
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0,
                    wScan: unit,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: INJECT_EXTRA_INFO,
                },
            },
        };
        Self::send(&input);
    }

    /// 文本直传：普通字符按 UTF-16 码元用 `KEYEVENTF_UNICODE` 注入（绕过键盘布局与输入法），
    /// 换行与制表符转换为标准按键，保证密码框/多行编辑框行为正常。
    fn text(text: &str) {
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    Self::key(KeyCode::Enter, true);
                    Self::key(KeyCode::Enter, false);
                }
                '\n' => {
                    Self::key(KeyCode::Enter, true);
                    Self::key(KeyCode::Enter, false);
                }
                '\t' => {
                    Self::key(KeyCode::Tab, true);
                    Self::key(KeyCode::Tab, false);
                }
                other => {
                    for unit in utf16_units(&other.to_string()) {
                        Self::unicode_unit(unit, true);
                        Self::unicode_unit(unit, false);
                    }
                }
            }
        }
    }

    /// 记录按键按下/抬起状态，用于后续补发抬起（参照 RustDesk `record_pressed_key`）。
    fn note_key(&mut self, code: KeyCode, mode: KeyboardMode, pressed: bool) {
        if pressed {
            self.pressed_keys.insert(code, (mode, Instant::now()));
        } else {
            self.pressed_keys.remove(&code);
        }
    }

    /// 按原输入模式补发一次按键抬起。
    fn release_key_code(code: KeyCode, mode: KeyboardMode) {
        match mode {
            KeyboardMode::Map => Self::key_scancode(code, false),
            KeyboardMode::Translate | KeyboardMode::Legacy => Self::key(code, false),
        }
    }

    /// 释放仍按下的按键/鼠标按键；`max_age` 为 `Some` 时只释放超过该时长的按键。
    fn release_keys_and_buttons(&mut self, max_age: Option<Duration>) -> usize {
        select_input_desktop();
        let now = Instant::now();
        let to_release: Vec<(KeyCode, KeyboardMode)> = self
            .pressed_keys
            .iter()
            .filter(|(_, (_, at))| max_age.is_none_or(|age| now.duration_since(*at) >= age))
            .map(|(code, (mode, _))| (*code, *mode))
            .collect();
        let mut released = to_release.len();
        for (code, mode) in to_release {
            Self::release_key_code(code, mode);
            self.pressed_keys.remove(&code);
        }
        if max_age.is_none() {
            let buttons: Vec<MouseButton> = self.pressed_buttons.drain().collect();
            released += buttons.len();
            for button in buttons {
                let flag = match button {
                    MouseButton::Left => MOUSEEVENTF_LEFTUP,
                    MouseButton::Right => MOUSEEVENTF_RIGHTUP,
                    MouseButton::Middle => MOUSEEVENTF_MIDDLEUP,
                };
                Self::mouse_raw(0, flag);
            }
            // 同步修饰键状态可能残留未登记的按下标志，统一抬起并清零。
            for (code, active) in [
                (KeyCode::ControlLeft, self.ctrl),
                (KeyCode::ShiftLeft, self.shift),
                (KeyCode::AltLeft, self.alt && !self.alt_right),
                (KeyCode::AltRight, self.alt && self.alt_right),
                (KeyCode::MetaLeft, self.meta),
            ] {
                if active {
                    Self::key(code, false);
                }
            }
            self.ctrl = false;
            self.shift = false;
            self.alt = false;
            self.alt_right = false;
            self.meta = false;
        } else {
            // 仅超时释放：根据剩余按下按键重新计算修饰键缓存状态。
            let down = |code: KeyCode| self.pressed_keys.contains_key(&code);
            self.ctrl = down(KeyCode::ControlLeft) || down(KeyCode::ControlRight);
            self.shift = down(KeyCode::ShiftLeft) || down(KeyCode::ShiftRight);
            self.alt = down(KeyCode::AltLeft) || down(KeyCode::AltRight);
            self.alt_right = down(KeyCode::AltRight);
            self.meta = down(KeyCode::MetaLeft) || down(KeyCode::MetaRight);
        }
        released
    }

    /// 同步修饰键状态：只对发生变化的修饰键发送按下/抬起。
    fn sync_modifiers(&mut self, ctrl: bool, shift: bool, alt: bool, alt_right: bool, meta: bool) {
        if ctrl != self.ctrl {
            Self::key(KeyCode::ControlLeft, ctrl);
            self.ctrl = ctrl;
            self.note_key(KeyCode::ControlLeft, KeyboardMode::Translate, ctrl);
        }
        if shift != self.shift {
            Self::key(KeyCode::ShiftLeft, shift);
            self.shift = shift;
            self.note_key(KeyCode::ShiftLeft, KeyboardMode::Translate, shift);
        }
        let alt_key = if alt_right {
            KeyCode::AltRight
        } else {
            KeyCode::AltLeft
        };
        if alt != self.alt {
            Self::key(alt_key, alt);
            self.alt = alt;
            self.alt_right = alt && alt_right;
            self.note_key(alt_key, KeyboardMode::Translate, alt);
            if !alt {
                self.pressed_keys.remove(&if alt_right {
                    KeyCode::AltLeft
                } else {
                    KeyCode::AltRight
                });
            }
        } else if alt && alt_right != self.alt_right {
            // 左右 Alt 切换（例如按下/松开 AltGr）时先释放旧键再按新键
            let old_key = if self.alt_right {
                KeyCode::AltRight
            } else {
                KeyCode::AltLeft
            };
            Self::key(old_key, false);
            Self::key(alt_key, true);
            self.alt_right = alt_right;
            self.note_key(old_key, KeyboardMode::Translate, false);
            self.note_key(alt_key, KeyboardMode::Translate, true);
        }
        if meta != self.meta {
            Self::key(KeyCode::MetaLeft, meta);
            self.meta = meta;
            self.note_key(KeyCode::MetaLeft, KeyboardMode::Translate, meta);
        }
    }
}

impl InputSink for WindowsInputSink {
    fn dispatch(&mut self, event: &InputEvent) {
        // 注入目标为调用线程桌面：锁屏/登录/UAC 时附着到当前输入桌面
        select_input_desktop();
        match event {
            InputEvent::MouseMove { x, y } => {
                self.mouse_abs(*x, *y, 0, 0);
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
                self.mouse_abs(*x, *y, 0, 0);
                Self::mouse_raw(0, flag);
                if *pressed {
                    self.pressed_buttons.insert(*button);
                } else {
                    self.pressed_buttons.remove(button);
                }
            }
            InputEvent::MouseWheel { delta, x, y } => {
                self.mouse_abs(*x, *y, 0, 0);
                Self::mouse_raw(*delta as u32, MOUSEEVENTF_WHEEL);
            }
            InputEvent::Key {
                code,
                pressed,
                mode,
            } => {
                match mode {
                    KeyboardMode::Map => Self::key_scancode(*code, *pressed),
                    KeyboardMode::Translate | KeyboardMode::Legacy => Self::key(*code, *pressed),
                }
                self.note_key(*code, *mode, *pressed);
            }
            InputEvent::Text { text } => {
                Self::text(text);
            }
            InputEvent::Modifiers {
                ctrl,
                shift,
                alt,
                meta,
                alt_right,
            } => {
                self.sync_modifiers(*ctrl, *shift, *alt, *alt_right, *meta);
            }
        }
    }

    fn set_viewport(&mut self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        self.viewport_x = origin_x;
        self.viewport_y = origin_y;
        self.viewport_w = width.max(1);
        self.viewport_h = height.max(1);
    }

    fn release_all(&mut self) -> usize {
        self.release_keys_and_buttons(None)
    }

    fn release_stale(&mut self, max_age: Duration) -> usize {
        self.release_keys_and_buttons(Some(max_age))
    }
}

impl Drop for WindowsInputSink {
    fn drop(&mut self) {
        // 参照 RustDesk：会话结束或退出时必须抬起仍按下的键，避免远端粘键。
        let _ = self.release_keys_and_buttons(None);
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

/// 打开剪贴板（可能被其他进程或剪贴板管理器短暂占用，重试；最多等待约 500ms）。
fn open_clipboard_with_retry() -> bool {
    for _ in 0..50 {
        if unsafe { OpenClipboard(ptr::null_mut()) } != 0 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

/// 以 0 结尾的 UTF-16 字符串。
fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 注册的剪贴板 "PNG" 格式号（惰性获取）。
fn png_format() -> u32 {
    unsafe { RegisterClipboardFormatW(wide_null("PNG").as_ptr()) }
}

/// 注册的剪贴板 `HTML Format`（CF_HTML）格式号。
fn cf_html_format() -> u32 {
    unsafe { RegisterClipboardFormatW(wide_null("HTML Format").as_ptr()) }
}

/// 注册的剪贴板 `Rich Text Format`（RTF）格式号。
fn rtf_format() -> u32 {
    unsafe { RegisterClipboardFormatW(wide_null("Rich Text Format").as_ptr()) }
}

/// 注册的剪贴板 SVG 格式号（浏览器/Office 常用的 `image/svg+xml` 与兼容名 `SVG Image`）。
fn svg_formats() -> [u32; 2] {
    unsafe {
        [
            RegisterClipboardFormatW(wide_null("image/svg+xml").as_ptr()),
            RegisterClipboardFormatW(wide_null("SVG Image").as_ptr()),
        ]
    }
}

/// 注册的剪贴板 Excel `XML Spreadsheet` 格式号（参照 RustDesk 的 Excel 专用格式）。
fn excel_xml_format() -> u32 {
    unsafe { RegisterClipboardFormatW(wide_null("XML Spreadsheet").as_ptr()) }
}

/// 将剪贴板原始字节解码为文本：兼容 UTF-16LE BOM 与 UTF-8，并去掉末尾 NUL。
pub(crate) fn decode_clipboard_text(bytes: &[u8]) -> String {
    let raw = bytes;
    if raw.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = raw[2..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units)
            .trim_end_matches('\0')
            .to_string();
    }
    String::from_utf8_lossy(raw)
        .trim_end_matches('\0')
        .to_string()
}

/// 用 HTML 片段构造 Windows `CF_HTML` 负载（含 10 位偏移量的文本头与片段标记）。
///
/// 偏移量按 UTF-8 字节计算；头部的数字宽度固定为 10，因此先以 0 占位计算长度即可得到稳定偏移。
pub(crate) fn build_cf_html(fragment: &str) -> Vec<u8> {
    let prefix = "<html><body>\r\n<!--StartFragment-->";
    let suffix = "<!--EndFragment-->\r\n</body></html>";
    let header = |start_html: usize,
                  end_html: usize,
                  start_fragment: usize,
                  end_fragment: usize|
     -> String {
        format!(
            "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n"
        )
    };
    let header_len = header(0, 0, 0, 0).len();
    let start_fragment = header_len + prefix.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + suffix.len();
    let mut out = Vec::with_capacity(end_html);
    out.extend_from_slice(header(header_len, end_html, start_fragment, end_fragment).as_bytes());
    out.extend_from_slice(prefix.as_bytes());
    out.extend_from_slice(fragment.as_bytes());
    out.extend_from_slice(suffix.as_bytes());
    out
}

/// 从 Windows `CF_HTML` 负载中提取 HTML 片段；找不到标记时按 UTF-8 文本原样返回。
pub(crate) fn extract_cf_html(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let text = text.trim_end_matches('\0');
    if let Some(start) = text.find("<!--StartFragment-->") {
        let body_start = start + "<!--StartFragment-->".len();
        if let Some(rel_end) = text[body_start..].find("<!--EndFragment-->") {
            return text[body_start..body_start + rel_end].to_string();
        }
    }
    text.to_string()
}

/// 读取已注册的剪贴板格式；Windows 11 在 CloseClipboard 后可能异步提交自定义格式，
/// 刚写入后立即读取会短暂拿到空句柄，因此仅在“格式存在但数据暂不可读”时短暂重开重试。
fn read_available_clipboard_format(format: u32) -> Option<Vec<u8>> {
    if format == 0 {
        return None;
    }
    for attempt in 0..5 {
        let available;
        let bytes = unsafe {
            if open_clipboard_with_retry() {
                available = IsClipboardFormatAvailable(format) != 0;
                let bytes = if available {
                    read_clipboard_bytes(format)
                } else {
                    None
                };
                CloseClipboard();
                bytes
            } else {
                available = true;
                None
            }
        };
        if bytes.is_some() {
            return bytes;
        }
        if !available {
            return None;
        }
        if attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    None
}

/// 在已打开剪贴板的前提下，读取指定格式的全部字节（调用方负责释放锁）。
unsafe fn read_clipboard_bytes(format: u32) -> Option<Vec<u8>> {
    unsafe {
        let handle = GetClipboardData(format);
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        if size == 0 {
            return None;
        }
        let p = GlobalLock(handle) as *const u8;
        if p.is_null() {
            return None;
        }
        let data = std::slice::from_raw_parts(p, size).to_vec();
        GlobalUnlock(handle);
        Some(data)
    }
}

/// 在已打开且已 `EmptyClipboard` 的剪贴板中放入一块内存数据（成功后内存归系统所有）。
unsafe fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> bool {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len().max(1));
        if hmem.is_null() {
            return false;
        }
        let dst = GlobalLock(hmem) as *mut u8;
        if dst.is_null() {
            GlobalFree(hmem);
            return false;
        }
        if !bytes.is_empty() {
            ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        }
        GlobalUnlock(hmem);
        let r = SetClipboardData(format, hmem);
        if r.is_null() {
            GlobalFree(hmem);
            return false;
        }
        true
    }
}

/// 把剪贴板 `CF_DIB`（无 14 字节文件头）包装为完整 BMP 文件字节，便于用 image 解码。
fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes(dib[0..4].try_into().ok()?) as usize;
    if header_size < 40 || header_size > dib.len() {
        return None;
    }
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes(dib[16..20].try_into().ok()?);
    let mut extra = 0usize;
    if header_size == 40 {
        // BITMAPINFOHEADER 的调色板/位域掩码紧随其后
        if compression == BI_BITFIELDS {
            extra += 12;
        }
        if bit_count <= 8 {
            extra += (1usize << bit_count) * 4;
        }
    }
    let offset = 14 + header_size + extra;
    if offset > 14 + dib.len() {
        return None;
    }
    let mut out = Vec::with_capacity(14 + dib.len());
    let file_size = (14 + dib.len()) as u32;
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(offset as u32).to_le_bytes());
    out.extend_from_slice(dib);
    Some(out)
}

/// 把 PNG 转为 32 位 BI_RGB、自底向上的 `CF_DIB` 数据。
fn png_to_dib(png: &[u8]) -> Option<Vec<u8>> {
    let img: RgbaImage = image::load_from_memory_with_format(png, ImageFormat::Png)
        .ok()?
        .to_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 || w > 32767 || h > 32767 {
        return None;
    }
    let mut out = Vec::with_capacity(40 + (w as usize) * (h as usize) * 4);
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes()); // 正数表示自底向上
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&((w as u32) * (h as u32) * 4).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]); // 分辨率与调色板字段
    for y in (0..h).rev() {
        for x in 0..w {
            let p = img.get_pixel(x, y);
            out.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
    }
    Some(out)
}

/// 把任意受支持格式的图片字节（BMP）转为 PNG。
fn bmp_to_png(bmp: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory_with_format(bmp, ImageFormat::Bmp).ok()?;
    let mut cursor = Cursor::new(Vec::new());
    img.write_to(&mut cursor, ImageFormat::Png).ok()?;
    Some(cursor.into_inner())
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
                ptr::copy_nonoverlapping(
                    wide.as_ptr() as *const u8,
                    dst.add(header_len),
                    wide.len() * 2,
                );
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

    fn get_image_png(&mut self) -> Option<Vec<u8>> {
        let png_fmt = png_format();
        // 在剪贴板锁内只做数据拷贝，解码放到锁外
        let raw = if let Some(bytes) = read_available_clipboard_format(png_fmt) {
            Some(RawClipboardImage::Png(bytes))
        } else {
            read_available_clipboard_format(CF_DIB).map(RawClipboardImage::Dib)
        }?;
        match raw {
            RawClipboardImage::Png(bytes) => {
                // 确认确实是合法 PNG，避免把损坏数据同步到对端
                image::load_from_memory_with_format(&bytes, ImageFormat::Png).ok()?;
                Some(bytes)
            }
            RawClipboardImage::Dib(dib) => {
                let bmp = dib_to_bmp(&dib)?;
                bmp_to_png(&bmp)
            }
        }
    }

    fn set_image_png(&mut self, png: &[u8]) -> bool {
        self.set_multi(None, None, None, None, None, Some(png))
    }

    fn get_html(&mut self) -> Option<String> {
        let fmt = cf_html_format();
        let bytes = read_available_clipboard_format(fmt)?;
        let html = extract_cf_html(&bytes);
        if html.is_empty() { None } else { Some(html) }
    }

    fn get_rtf(&mut self) -> Option<String> {
        let fmt = rtf_format();
        let bytes = read_available_clipboard_format(fmt)?;
        let rtf = String::from_utf8_lossy(&bytes)
            .trim_end_matches('\0')
            .to_string();
        if rtf.is_empty() { None } else { Some(rtf) }
    }

    fn set_rich(&mut self, html: Option<&str>, rtf: Option<&str>, text: Option<&str>) -> bool {
        self.set_rich_ext(html, rtf, text, None, None)
    }

    fn set_rich_ext(
        &mut self,
        html: Option<&str>,
        rtf: Option<&str>,
        text: Option<&str>,
        svg: Option<&str>,
        excel_xml: Option<&str>,
    ) -> bool {
        self.set_multi(text, html, rtf, svg, excel_xml, None)
    }

    fn set_multi(
        &mut self,
        text: Option<&str>,
        html: Option<&str>,
        rtf: Option<&str>,
        svg: Option<&str>,
        excel_xml: Option<&str>,
        image_png: Option<&[u8]>,
    ) -> bool {
        let html = html.filter(|s| !s.is_empty());
        let rtf = rtf.filter(|s| !s.is_empty());
        let text = text.filter(|s| !s.is_empty());
        let svg = svg.filter(|s| !s.is_empty());
        let excel_xml = excel_xml.filter(|s| !s.is_empty());
        let image_png = image_png.filter(|p| !p.is_empty());
        if html.is_none()
            && rtf.is_none()
            && text.is_none()
            && svg.is_none()
            && excel_xml.is_none()
            && image_png.is_none()
        {
            return false;
        }
        // 图片先完成解码，避免打开剪贴板后再失败导致清空现有内容
        let dib = match image_png {
            Some(png) => match png_to_dib(png) {
                Some(dib) => Some(dib),
                None => return false,
            },
            None => None,
        };
        unsafe {
            if !open_clipboard_with_retry() {
                return false;
            }
            let ok = (|| {
                if EmptyClipboard() == 0 {
                    return false;
                }
                if let Some(html) = html {
                    let fmt = cf_html_format();
                    if fmt == 0 {
                        return false;
                    }
                    let mut bytes = build_cf_html(html);
                    // 末尾补 0 兼容按 C 字符串读取的旧应用
                    bytes.push(0);
                    if !set_clipboard_bytes(fmt, &bytes) {
                        return false;
                    }
                }
                if let Some(rtf) = rtf {
                    let fmt = rtf_format();
                    if fmt == 0 || !set_clipboard_bytes(fmt, rtf.as_bytes()) {
                        return false;
                    }
                }
                if let Some(svg) = svg {
                    let fmts = svg_formats();
                    if fmts.iter().any(|f| *f == 0) {
                        return false;
                    }
                    let mut bytes = svg.as_bytes().to_vec();
                    bytes.push(0);
                    if fmts.iter().any(|f| !set_clipboard_bytes(*f, &bytes)) {
                        return false;
                    }
                }
                if let Some(xml) = excel_xml {
                    let fmt = excel_xml_format();
                    if fmt == 0 {
                        return false;
                    }
                    let mut bytes = xml.as_bytes().to_vec();
                    bytes.push(0);
                    if !set_clipboard_bytes(fmt, &bytes) {
                        return false;
                    }
                }
                if let Some(text) = text {
                    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
                    let bytes: Vec<u8> = wide.iter().flat_map(|u| u.to_le_bytes()).collect();
                    if !set_clipboard_bytes(CF_UNICODETEXT, &bytes) {
                        return false;
                    }
                }
                if let (Some(png), Some(dib)) = (image_png, dib.as_deref()) {
                    // 主格式用 CF_DIB，保证资源管理器/画图/Office 可直接粘贴
                    if !set_clipboard_bytes(CF_DIB, dib) {
                        return false;
                    }
                    // 同时写入 PNG 格式，供浏览器等优先读取无损图片
                    let png_fmt = png_format();
                    if png_fmt != 0 {
                        let _ = set_clipboard_bytes(png_fmt, png);
                    }
                }
                true
            })();
            CloseClipboard();
            ok
        }
    }

    fn get_svg(&mut self) -> Option<String> {
        let fmts = svg_formats();
        // 个别剪贴板管理器会延迟渲染第一种格式，读取失败时继续尝试兼容格式
        let bytes = fmts
            .iter()
            .filter(|f| **f != 0)
            .find_map(|f| read_available_clipboard_format(*f))?;
        let svg = decode_clipboard_text(&bytes);
        if svg.is_empty() { None } else { Some(svg) }
    }

    fn set_image_svg(&mut self, svg: &str) -> bool {
        if svg.is_empty() {
            return false;
        }
        self.set_rich_ext(None, None, None, Some(svg), None)
    }

    fn get_excel_xml(&mut self) -> Option<String> {
        let fmt = excel_xml_format();
        let bytes = read_available_clipboard_format(fmt)?;
        let xml = decode_clipboard_text(&bytes);
        if xml.is_empty() { None } else { Some(xml) }
    }

    fn sequence_number(&self) -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }
}

/// 剪贴板中读到的原始图片数据形态。
enum RawClipboardImage {
    Png(Vec<u8>),
    Dib(Vec<u8>),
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
        let mut src = match GdiScreenSource::new() {
            Ok(s) => s,
            Err(PlatformError::NoDisplay) => return, // 无显示环境跳过
            Err(e) => panic!("创建 GDI 采集源失败: {e}"),
        };
        let (w, h) = src.dimensions();
        assert!(w > 0 && h > 0);
        let mut frame = ScreenFrame::default();
        if let Err(e) = src.capture(&mut frame) {
            // 锁屏/无交互桌面环境下 BitBlt 会失败，此时跳过真实抓屏断言
            if e.to_string().contains("BitBlt") {
                return;
            }
            panic!("抓屏失败: {e}");
        }
        assert_eq!(frame.width, w);
        assert_eq!(frame.height, h);
        assert_eq!(frame.rgb.len(), (w * h * 3) as usize);
        // 连续两帧都应成功（验证缓冲复用）
        if src.capture(&mut frame).is_ok() {
            assert_eq!(frame.rgb.len(), (w * h * 3) as usize);
        }
        assert_eq!(src.dimensions(), (w, h));
    }

    #[test]
    fn windows_剪贴板写入读回() {
        let _guard = CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cb = create_clipboard();
        let old = cb.get_text();
        let marker = format!("RustDeskLocal 剪贴板自测 {}", std::process::id());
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
        let _guard = CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ = WindowsClipboard::default();
        let mut cb = WindowsClipboard::new();
        // 读取当前剪贴板不应崩溃
        let _ = cb.get_text();
        let _ = cb.get_files();
        let _ = cb.sequence_number();
    }

    #[test]
    fn windows_剪贴板文件列表写入读回() {
        let _guard = CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cb = create_clipboard();
        // 保存原来的剪贴板（文本或文件列表二选一），测试结束后恢复
        let old_files = cb.get_files();
        let old_text = if old_files.is_empty() {
            cb.get_text()
        } else {
            None
        };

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
        assert!(
            back[0]
                .to_string_lossy()
                .eq_ignore_ascii_case(&f1.to_string_lossy()),
            "back={back:?}"
        );
        assert!(
            back[1]
                .to_string_lossy()
                .eq_ignore_ascii_case(&f2.to_string_lossy()),
            "back={back:?}"
        );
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

    #[test]
    fn 显示器枚举至少包含主屏且序号连续() {
        enable_dpi_awareness();
        let displays = list_displays().expect("应能枚举显示器");
        assert!(!displays.is_empty());
        assert_eq!(displays.iter().filter(|d| d.primary).count(), 1);
        for (i, d) in displays.iter().enumerate() {
            assert_eq!(d.index, i as u32);
            assert!(d.width > 0 && d.height > 0);
            assert!(!d.name.is_empty());
        }
        // 按序号创建采集源并抓到与显示器信息一致的尺寸
        let mut src = GdiScreenSource::new_for(0).unwrap();
        assert_eq!(src.dimensions(), (displays[0].width, displays[0].height));
        let mut frame = ScreenFrame::default();
        if src.capture(&mut frame).is_ok() {
            assert_eq!(
                (frame.width, frame.height),
                (displays[0].width, displays[0].height)
            );
        }
        assert!(GdiScreenSource::new_for(displays.len() as u32).is_err());
    }

    #[test]
    fn 虚拟桌面坐标归一化与_unicode_码元() {
        // 第二显示器位于主屏右侧：origin=1920，宽 2560，虚拟桌面总宽 4480
        let left = normalize_virtual(0, 1920, 2560, 0, 4480);
        let right = normalize_virtual(2559, 1920, 2560, 0, 4480);
        assert!(left > normalize_abs(1920, 4480) - 2);
        assert_eq!(right, 65535);
        // 负坐标显示器（左侧扩展屏）
        let neg0 = normalize_virtual(0, -1920, 1920, -1920, 3840);
        let negend = normalize_virtual(1919, -1920, 1920, -1920, 3840);
        assert_eq!(neg0, 0);
        assert!(negend > 32000 && negend < 33500, "negend={negend}");
        // 越界坐标夹紧
        assert_eq!(normalize_virtual(-50, 1920, 2560, 0, 4480), left);
        assert_eq!(normalize_virtual(99999, 1920, 2560, 0, 4480), right);

        // 中文 1 个码元，表情 2 个码元（代理对），总计 3
        let units = utf16_units("中😀");
        assert_eq!(units.len(), 3);
        assert_eq!(units[0], 0x4E2D);
        assert!(units[1] >= 0xD800 && units[1] <= 0xDBFF);
        assert!(units[2] >= 0xDC00 && units[2] <= 0xDFFF);
        // DIB 包装为 BMP 文件头（32 位 BI_RGB DIB）
        let mut dib = vec![0u8; 40];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        let bmp = dib_to_bmp(&dib).unwrap();
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!(bmp.len(), 54);
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 54);
        assert!(dib_to_bmp(&[0u8; 10]).is_none());
    }

    #[test]
    fn windows_剪贴板图片写入读回() {
        let _guard = CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cb = create_clipboard();
        let old_files = cb.get_files();
        let old_text = if old_files.is_empty() {
            cb.get_text()
        } else {
            None
        };

        // 生成一张带明显颜色差异的 12x8 不透明 PNG
        let mut img = RgbaImage::new(12, 8);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = image::Rgba([(x * 20) as u8, (y * 30) as u8, 180, 255]);
        }
        let mut cursor = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img.clone())
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        let png = cursor.into_inner();

        assert!(cb.set_image_png(&png), "写入图片剪贴板失败");
        let back = cb.get_image_png().expect("应能读回图片");
        let decoded = image::load_from_memory_with_format(&back, ImageFormat::Png)
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (12, 8));
        for (x, y, p) in img.enumerate_pixels() {
            let q = decoded.get_pixel(x, y);
            assert_eq!(
                (p[0], p[1], p[2]),
                (q[0], q[1], q[2]),
                "像素({x},{y})不一致"
            );
        }
        // 非法 PNG 不应破坏剪贴板
        assert!(!cb.set_image_png(b"not a png"));
        assert!(cb.get_image_png().is_some());
        // 写入文本会清空图片
        assert!(cb.set_text("text-after-image"));
        assert!(cb.get_image_png().is_none());

        if !old_files.is_empty() {
            let _ = cb.set_files(&old_files);
        } else if let Some(old_text) = old_text {
            let _ = cb.set_text(&old_text);
        }
    }

    #[test]
    fn cf_html头偏移正确且可提取片段() {
        let fragment = "<p>你好 <b>world</b></p>";
        let bytes = build_cf_html(fragment);
        let text = String::from_utf8(bytes.clone()).unwrap();
        // 头部固定 10 位偏移量，StartHTML 指向 "<html>"
        let start_html: usize = text
            .lines()
            .find_map(|l| l.strip_prefix("StartHTML:"))
            .unwrap()
            .parse()
            .unwrap();
        let start_fragment: usize = text
            .lines()
            .find_map(|l| l.strip_prefix("StartFragment:"))
            .unwrap()
            .parse()
            .unwrap();
        let end_fragment: usize = text
            .lines()
            .find_map(|l| l.strip_prefix("EndFragment:"))
            .unwrap()
            .parse()
            .unwrap();
        let end_html: usize = text
            .lines()
            .find_map(|l| l.strip_prefix("EndHTML:"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(&bytes[start_html..start_html + 6], b"<html>");
        assert_eq!(&bytes[start_fragment..end_fragment], fragment.as_bytes());
        assert_eq!(end_html, bytes.len());
        assert_eq!(extract_cf_html(&bytes), fragment);
        // 带尾随 0 也能正确提取
        let mut nul_terminated = bytes.clone();
        nul_terminated.push(0);
        assert_eq!(extract_cf_html(&nul_terminated), fragment);
        // 无标记时原样返回并去掉尾随 0
        assert_eq!(extract_cf_html(b"plain html\0"), "plain html");
    }

    #[test]
    fn windows_剪贴板富文本写入读回() {
        let _guard = CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cb = create_clipboard();
        let html = "<p><b>粗体</b> &amp; 中文</p>";
        let rtf = r"{\rtf1\ansi\b \u31895?\u20307? plain}";
        assert!(
            cb.set_rich(Some(html), Some(rtf), Some("粗体 plain")),
            "写入富文本剪贴板失败"
        );
        assert_eq!(cb.get_html().as_deref(), Some(html));
        assert_eq!(cb.get_rtf().as_deref(), Some(rtf));
        assert_eq!(cb.get_text().as_deref(), Some("粗体 plain"));
        // 仅写 RTF 时 HTML 应为空
        assert!(cb.set_rich(None, Some(rtf), None));
        assert!(cb.get_html().is_none());
        assert_eq!(cb.get_rtf().as_deref(), Some(rtf));
        // 普通文本会清空富文本格式
        assert!(cb.set_text("clean"));
        assert!(cb.get_html().is_none());
        assert!(cb.get_rtf().is_none());
    }

    #[test]
    fn windows_剪贴板svg与excel_xml写入读回() {
        let _guard = CLIPBOARD_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut cb = create_clipboard();
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><circle cx="2" cy="2" r="2"/></svg>"#;
        let xml = r#"<?xml version="1.0"?><Workbook xmlns="urn:schemas-microsoft-com:office:spreadsheet"><Worksheet/></Workbook>"#;
        assert!(
            cb.set_rich_ext(
                Some("<p>表格</p>"),
                None,
                Some("1\t2"),
                Some(svg),
                Some(xml)
            ),
            "写入 SVG/Excel 扩展富文本剪贴板失败"
        );
        assert_eq!(cb.get_svg().as_deref(), Some(svg));
        assert_eq!(cb.get_excel_xml().as_deref(), Some(xml));
        assert_eq!(cb.get_html().as_deref(), Some("<p>表格</p>"));
        assert_eq!(cb.get_text().as_deref(), Some("1\t2"));

        // 单独写入 SVG 图片
        assert!(cb.set_image_svg("<svg/>"));
        assert_eq!(cb.get_svg().as_deref(), Some("<svg/>"));
        assert!(cb.get_html().is_none());
        assert!(cb.get_excel_xml().is_none());

        // 普通文本清空扩展格式
        assert!(cb.set_text("clean"));
        assert!(cb.get_svg().is_none());
        assert!(cb.get_excel_xml().is_none());
    }
}
