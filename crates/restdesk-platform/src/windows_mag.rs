//! Windows 放大镜（Magnification API）屏幕采集：隐私屏兼容降级路径。
//!
//! 行为对照 RustDesk 的 Magnifier 隐私屏实现：
//! - Windows 10 2004 及以上优先使用 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`；
//! - 不支持抓屏排除时，通过放大镜 API 截取屏幕，并用 `MagSetWindowFilterList`
//!   将隐私屏遮罩窗口排除在采集结果之外；
//! - 放大镜窗口、宿主窗口在独立工作线程中创建和销毁，保证窗口线程亲和性，
//!   采集请求按顺序同步处理，避免跨线程操作 HWND。

use std::cell::RefCell;
use std::ptr;
use std::sync::{Mutex, OnceLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::HRGN;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Magnification::{
    MAGIMAGEHEADER, MW_FILTERMODE_EXCLUDE, MagInitialize, MagSetImageScalingCallback,
    MagSetWindowFilterList, MagSetWindowSource, MagUninitialize,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowExW, GetSystemMetrics, HWND_TOP,
    IDC_ARROW, LoadCursorW, RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SetWindowPos, ShowWindow, WNDCLASSW, WS_CHILD,
    WS_EX_LAYERED, WS_POPUP, WS_VISIBLE,
};

use crate::PlatformError;
use crate::privacy::{PRIVACY_OVERLAY_CLASS, PRIVACY_OVERLAY_TITLE};
use crate::screen::{ScreenFrame, ScreenSource};
use crate::windows::{MonitorRect, enable_dpi_awareness, enumerate_monitors};

/// 放大镜宿主窗口类名（参照 RustDesk / WebRTC 的窗口命名）。
const HOST_CLASS: &str = "RestDeskMagnifierHost";
/// 放大镜宿主窗口标题。
const HOST_TITLE: &str = "RestDeskMagnifierHost";
/// 放大镜控件窗口标题。
const MAGNIFIER_TITLE: &str = "RestDeskMagnifier";
/// WIC 32 位 RGBA 像素格式 GUID。
const WIC_PIXEL_FORMAT_32BPP_RGBA: (u32, u16, u16, [u8; 8]) = (
    0xf5c7_ad2d,
    0x6a8d,
    0x43dd,
    [0xa7, 0xa8, 0xa2, 0x99, 0x35, 0x26, 0x1a, 0xe9],
);
/// 首次采集等待回调的超时时间。
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);
/// 放大镜初始化超时时间。
const INIT_TIMEOUT: Duration = Duration::from_secs(3);

/// 进程内 `MagInitialize` 引用计数：多个显示器采集源共享一次初始化。
static MAG_INIT_COUNT: Mutex<usize> = Mutex::new(0);
/// 当前系统是否支持放大镜 API（只探测一次）。
static MAG_SUPPORTED: OnceLock<bool> = OnceLock::new();

thread_local! {
    /// 最近一次放大镜缩放回调填充的像素缓冲（回调与读取在同一工作线程同步完成）。
    static MAG_BUFFER: RefCell<MagBuffer> = RefCell::new(MagBuffer::default());
}

#[derive(Default)]
struct MagBuffer {
    ok: bool,
    data: Vec<u8>,
    width: usize,
    height: usize,
    stride: usize,
}

/// 放大镜 API 初始化守卫（引用计数，最后一个采集源销毁时反初始化）。
struct MagInitGuard;

impl MagInitGuard {
    fn acquire() -> Result<Self, String> {
        let mut count = MAG_INIT_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        if *count == 0 {
            let ok = unsafe { MagInitialize() };
            if ok == 0 {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                return Err(format!("初始化放大镜 API 失败（错误码 {code}）"));
            }
        }
        *count += 1;
        Ok(Self)
    }
}

impl Drop for MagInitGuard {
    fn drop(&mut self) {
        let mut count = MAG_INIT_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        if *count > 0 {
            *count -= 1;
            if *count == 0 {
                unsafe {
                    MagUninitialize();
                }
            }
        }
    }
}

/// 当前系统是否支持放大镜采集（用于隐私屏兼容降级判断）。
pub(crate) fn is_magnifier_supported() -> bool {
    *MAG_SUPPORTED.get_or_init(|| {
        let count = MAG_INIT_COUNT.lock().unwrap_or_else(|e| e.into_inner());
        if *count > 0 {
            return true;
        }
        let ok = unsafe { MagInitialize() };
        if ok == 0 {
            return false;
        }
        unsafe {
            MagUninitialize();
        }
        true
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 查找全部隐私屏遮罩窗口（按窗口类与标题匹配）。
fn find_privacy_windows() -> Vec<HWND> {
    let class = wide(PRIVACY_OVERLAY_CLASS);
    let title = wide(PRIVACY_OVERLAY_TITLE);
    let mut list = Vec::new();
    unsafe {
        let mut after: HWND = ptr::null_mut();
        loop {
            let hwnd = FindWindowExW(ptr::null_mut(), after, class.as_ptr(), title.as_ptr());
            if hwnd.is_null() {
                break;
            }
            list.push(hwnd);
            after = hwnd;
        }
    }
    list.sort_unstable_by_key(|h| *h as usize);
    list
}

/// 放大镜图像缩放回调：把 RGBA 像素拷贝到当前线程缓冲。
unsafe extern "system" fn mag_image_scaling_callback(
    _hwnd: HWND,
    srcdata: *mut core::ffi::c_void,
    srcheader: MAGIMAGEHEADER,
    _destdata: *mut core::ffi::c_void,
    _destheader: MAGIMAGEHEADER,
    _unclipped: RECT,
    _clipped: RECT,
    _dirty: HRGN,
) -> windows_sys::core::BOOL {
    let fmt = srcheader.format;
    if fmt.data1 != WIC_PIXEL_FORMAT_32BPP_RGBA.0
        || fmt.data2 != WIC_PIXEL_FORMAT_32BPP_RGBA.1
        || fmt.data3 != WIC_PIXEL_FORMAT_32BPP_RGBA.2
        || fmt.data4 != WIC_PIXEL_FORMAT_32BPP_RGBA.3
    {
        return 0;
    }
    if srcdata.is_null() || srcheader.cbSize == 0 {
        return 0;
    }
    let slice = unsafe { std::slice::from_raw_parts(srcdata as *const u8, srcheader.cbSize) };
    MAG_BUFFER.with(|cell| {
        let mut buffer = cell.borrow_mut();
        buffer.data.clear();
        buffer.data.extend_from_slice(slice);
        buffer.width = srcheader.width as usize;
        buffer.height = srcheader.height as usize;
        buffer.stride = srcheader.stride as usize;
        buffer.ok = true;
    });
    1
}

/// 工作线程内持有的放大镜窗口与过滤列表状态。
struct MagInner {
    _init: MagInitGuard,
    host: HWND,
    magnifier: HWND,
    rect: RECT,
    excluded: Vec<HWND>,
}

impl MagInner {
    fn create(rect: RECT) -> Result<Self, String> {
        let init = MagInitGuard::acquire()?;
        unsafe {
            let hinstance: HINSTANCE = GetModuleHandleW(ptr::null());
            let class = wide(HOST_CLASS);
            let title = wide(HOST_TITLE);
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(DefWindowProcW),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: ptr::null_mut(),
                hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: class.as_ptr(),
            };
            // 类可能已被前一个采集源注册过，重复注册失败可忽略
            RegisterClassW(&wc);

            let host = CreateWindowExW(
                WS_EX_LAYERED,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            if host.is_null() {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                return Err(format!("创建放大镜宿主窗口失败（错误码 {code}）"));
            }

            let mag_class = windows_sys::Win32::UI::Magnification::WC_MAGNIFIER;
            let mag_title = wide(MAGNIFIER_TITLE);
            let magnifier = CreateWindowExW(
                0,
                mag_class,
                mag_title.as_ptr(),
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                0,
                0,
                host,
                ptr::null_mut(),
                hinstance,
                ptr::null(),
            );
            if magnifier.is_null() {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                DestroyWindow(host);
                return Err(format!("创建放大镜控件窗口失败（错误码 {code}）"));
            }
            ShowWindow(host, SW_HIDE);

            if MagSetImageScalingCallback(magnifier, Some(mag_image_scaling_callback)) == 0 {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                DestroyWindow(magnifier);
                DestroyWindow(host);
                return Err(format!("设置放大镜缩放回调失败（错误码 {code}）"));
            }

            let mut inner = Self {
                _init: init,
                host,
                magnifier,
                rect,
                excluded: Vec::new(),
            };
            let hwnds = find_privacy_windows();
            if !hwnds.is_empty() {
                inner.apply_exclusions(hwnds)?;
            }
            Ok(inner)
        }
    }

    /// 更新放大镜窗口的窗口过滤列表（排除隐私屏遮罩）。
    fn apply_exclusions(&mut self, mut hwnds: Vec<HWND>) -> Result<(), String> {
        let count = hwnds.len() as i32;
        let ok = unsafe {
            MagSetWindowFilterList(
                self.magnifier,
                MW_FILTERMODE_EXCLUDE,
                count,
                hwnds.as_mut_ptr(),
            )
        };
        if ok == 0 {
            let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            return Err(format!("设置放大镜窗口过滤列表失败（错误码 {code}）"));
        }
        self.excluded = hwnds;
        Ok(())
    }

    /// 刷新隐私屏遮罩窗口列表（遮罩重建后 HWND 会变化）。
    fn refresh_exclusions(&mut self) -> Result<(), String> {
        let hwnds = find_privacy_windows();
        if hwnds.is_empty() || hwnds == self.excluded {
            return Ok(());
        }
        self.apply_exclusions(hwnds)
    }

    /// 截取一帧并转换为紧凑 RGB24。
    fn capture_frame(&mut self) -> Result<ScreenFrame, String> {
        self.refresh_exclusions()?;
        MAG_BUFFER.with(|cell| {
            let mut buffer = cell.borrow_mut();
            buffer.ok = false;
            buffer.data.clear();
        });

        // 目标显示器必须位于虚拟桌面范围内（与 RustDesk 放大镜采集检查一致）
        unsafe {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if self.rect.left < x
                || self.rect.top < y
                || self.rect.right > x + w
                || self.rect.bottom > y + h
            {
                return Err("放大镜采集区域超出虚拟桌面范围".to_string());
            }

            if SetWindowPos(
                self.magnifier,
                HWND_TOP,
                self.rect.left,
                self.rect.top,
                self.rect.right - self.rect.left,
                self.rect.bottom - self.rect.top,
                0,
            ) == 0
            {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                return Err(format!("调整放大镜窗口失败（错误码 {code}）"));
            }

            if MagSetWindowSource(self.magnifier, self.rect) == 0 {
                let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                return Err(format!("设置放大镜采集源失败（错误码 {code}）"));
            }
        }

        MAG_BUFFER.with(|cell| {
            let buffer = cell.borrow();
            if !buffer.ok {
                return Err("放大镜采集未返回画面".to_string());
            }
            let width = buffer.width;
            let height = buffer.height;
            let stride = buffer.stride;
            if width == 0 || height == 0 || stride < width * 4 {
                return Err(format!(
                    "放大镜返回的画面尺寸无效: {width}x{height} stride={stride}"
                ));
            }
            let need = stride
                .checked_mul(height)
                .ok_or_else(|| "放大镜画面尺寸溢出".to_string())?;
            if buffer.data.len() < need {
                return Err(format!(
                    "放大镜像素缓冲不足: 需要 {need}，实际 {}",
                    buffer.data.len()
                ));
            }
            let mut rgb = Vec::with_capacity(width * height * 3);
            for row in 0..height {
                let start = row * stride;
                let row_data = &buffer.data[start..start + width * 4];
                for px in row_data.chunks_exact(4) {
                    // 回调格式为 32bpp RGBA
                    rgb.push(px[0]);
                    rgb.push(px[1]);
                    rgb.push(px[2]);
                }
            }
            Ok(ScreenFrame {
                width: width as u32,
                height: height as u32,
                rgb,
            })
        })
    }
}

impl Drop for MagInner {
    fn drop(&mut self) {
        unsafe {
            if !self.magnifier.is_null() {
                DestroyWindow(self.magnifier);
            }
            if !self.host.is_null() {
                DestroyWindow(self.host);
            }
        }
    }
}

enum MagRequest {
    Capture {
        reply: mpsc::SyncSender<Result<ScreenFrame, String>>,
    },
}

fn mag_worker(
    rect: RECT,
    init_tx: mpsc::SyncSender<Result<(), String>>,
    rx: mpsc::Receiver<MagRequest>,
) {
    let mut inner = match MagInner::create(rect) {
        Ok(inner) => {
            let _ = init_tx.send(Ok(()));
            inner
        }
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    while let Ok(request) = rx.recv() {
        match request {
            MagRequest::Capture { reply } => {
                let _ = reply.send(inner.capture_frame());
            }
        }
    }
    // 退出时在工作线程内销毁窗口并反初始化放大镜
    drop(inner);
}

/// 基于 Windows 放大镜 API 的屏幕采集源（隐私屏兼容降级）。
pub(crate) struct MagnifierScreenSource {
    width: u32,
    height: u32,
    tx: Option<mpsc::Sender<MagRequest>>,
    join: Option<JoinHandle<()>>,
}

impl MagnifierScreenSource {
    fn new(monitor: MonitorRect) -> Result<Self, PlatformError> {
        enable_dpi_awareness();
        if monitor.width == 0 || monitor.height == 0 {
            return Err(PlatformError::NoDisplay);
        }
        if !is_magnifier_supported() {
            return Err(PlatformError::Unsupported("放大镜屏幕采集"));
        }
        let rect = RECT {
            left: monitor.left,
            top: monitor.top,
            right: monitor.left + monitor.width as i32,
            bottom: monitor.top + monitor.height as i32,
        };
        let (tx, rx) = mpsc::channel::<MagRequest>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let join = thread::Builder::new()
            .name("restdesk-magnifier".to_string())
            .spawn(move || mag_worker(rect, init_tx, rx))
            .map_err(|e| PlatformError::Api(format!("创建放大镜采集线程失败: {e}")))?;
        match init_rx.recv_timeout(INIT_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                width: monitor.width,
                height: monitor.height,
                tx: Some(tx),
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(PlatformError::Api(e))
            }
            Err(_) => {
                let _ = join.join();
                Err(PlatformError::Api("放大镜采集初始化超时".into()))
            }
        }
    }
}

impl ScreenSource for MagnifierScreenSource {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn capture(&mut self, out: &mut ScreenFrame) -> Result<(), PlatformError> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| PlatformError::Api("放大镜采集源已关闭".into()))?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        tx.send(MagRequest::Capture { reply: reply_tx })
            .map_err(|_| PlatformError::Api("放大镜采集线程已退出".into()))?;
        let frame = match reply_rx.recv_timeout(CAPTURE_TIMEOUT) {
            Ok(Ok(frame)) => frame,
            Ok(Err(e)) => return Err(PlatformError::Api(e)),
            Err(_) => return Err(PlatformError::Api("放大镜采集超时".into())),
        };
        out.width = frame.width;
        out.height = frame.height;
        out.rgb = frame.rgb;
        Ok(())
    }
}

impl Drop for MagnifierScreenSource {
    fn drop(&mut self) {
        // 关闭请求通道，工作线程在自身线程内销毁窗口
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 创建指定显示器序号的放大镜采集源（用于隐私屏兼容降级）。
pub(crate) fn create_magnifier_screen_source_for(
    index: u32,
) -> Result<Box<dyn ScreenSource>, PlatformError> {
    enable_dpi_awareness();
    let monitors = enumerate_monitors();
    let monitor = monitors
        .get(index as usize)
        .copied()
        .ok_or_else(|| PlatformError::Api(format!("显示器序号不存在: {index}")))?;
    Ok(Box::new(MagnifierScreenSource::new(monitor)?))
}

/// 创建主显示器的放大镜采集源（用于隐私屏兼容降级）。
#[allow(dead_code)]
pub(crate) fn create_magnifier_screen_source() -> Result<Box<dyn ScreenSource>, PlatformError> {
    enable_dpi_awareness();
    let monitors = enumerate_monitors();
    let monitor = monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
        .copied()
        .ok_or(PlatformError::NoDisplay)?;
    Ok(Box::new(MagnifierScreenSource::new(monitor)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 放大镜支持探测返回确定结果() {
        // 只验证探测可重复调用且不崩溃
        let first = is_magnifier_supported();
        let second = is_magnifier_supported();
        assert_eq!(first, second);
    }

    #[test]
    #[ignore = "需要真实交互式桌面，手动执行"]
    fn 真实放大镜采集一帧() {
        let mut src = create_magnifier_screen_source_for(0).expect("应能创建放大镜采集源");
        let (w, h) = src.dimensions();
        assert!(w > 0 && h > 0);
        let mut frame = ScreenFrame::default();
        src.capture(&mut frame).expect("应能采集一帧");
        assert_eq!(frame.width, w);
        assert_eq!(frame.height, h);
        assert_eq!(frame.rgb.len(), (w * h * 3) as usize);
    }

    #[test]
    #[ignore = "需要真实交互式桌面，手动执行"]
    fn 真实放大镜采集排除隐私遮罩窗口() {
        use restdesk_protocol::PrivacyMode;

        let mut shield = crate::create_privacy_shield();
        let opts = crate::PrivacyOptions {
            lock_input: false,
            mode: PrivacyMode::Magnifier,
        };
        let report = shield.set_options(true, &opts).expect("开启放大镜隐私屏");
        if !report.enabled {
            eprintln!("当前系统不支持放大镜隐私屏：{}", report.message);
            return;
        }
        let overlays = find_privacy_windows();
        assert!(!overlays.is_empty(), "隐私屏开启后应能查到遮罩窗口");

        let mut src = create_magnifier_screen_source_for(0).expect("创建放大镜采集源");
        let mut frame = ScreenFrame::default();
        src.capture(&mut frame).expect("应能采集一帧");
        let _ = shield.set_options(false, &opts);
        assert!(
            frame.rgb.iter().any(|&p| p > 32),
            "过滤遮罩窗口后不应整帧为遮罩黑色"
        );
    }
}
