//! Windows 屏幕采集：优先 DXGI 桌面复制（Desktop Duplication），失败时回退 GDI。
//!
//! 行为对照 RustDesk 的采集策略：
//! - 设置关闭 DirectX 捕获、DXGI 初始化失败、显示器旋转、输出格式非 BGRA8、
//!   输入桌面切换（锁屏/UAC 等安全桌面）、`DXGI_ERROR_ACCESS_LOST`/设备丢失等情况下，
//!   当前采集源降级为 GDI `BitBlt` 并继续工作；
//! - 桌面长期静止时 DXGI 没有新帧，采集源返回缓存的上一帧（保持 `ScreenSource` 语义），
//!   避免把静态桌面误判为采集失败；
//! - 旋转显示器暂不引入 D3D11 VideoProcessor，直接使用 GDI 采集。

use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_FLAG, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_IDENTITY,
    DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource,
};
use windows::core::Interface;

use crate::PlatformError;
use crate::screen::{ScreenCaptureOptions, ScreenFrame, ScreenSource, bgra_rows_to_rgb};
use crate::windows::{
    GdiScreenSource, MonitorRect, current_thread_desktop_name, enumerate_monitors,
    select_input_desktop,
};

/// 首次画面等待超时次数；连续超时后认为 DXGI 不可用并回退 GDI。
const INITIAL_TIMEOUT_LIMIT: u32 = 4;
/// 首次画面等待单次超时（毫秒）；已有缓存帧后使用 0 非阻塞轮询。
const INITIAL_ACQUIRE_TIMEOUT_MS: u32 = 200;

/// 按采集选项创建主显示器采集源。
pub(crate) fn create_screen_source(
    options: ScreenCaptureOptions,
) -> Result<Box<dyn ScreenSource>, PlatformError> {
    if !options.prefer_dxgi {
        return Ok(Box::new(GdiScreenSource::new()?));
    }
    let monitors = enumerate_monitors();
    let monitor = monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| monitors.first())
        .copied()
        .ok_or(PlatformError::NoDisplay)?;
    create_for_monitor(monitor, options)
}

/// 按采集选项创建指定显示器序号的采集源。
pub(crate) fn create_screen_source_for(
    index: u32,
    options: ScreenCaptureOptions,
) -> Result<Box<dyn ScreenSource>, PlatformError> {
    if !options.prefer_dxgi {
        return Ok(Box::new(GdiScreenSource::new_for(index)?));
    }
    let monitors = enumerate_monitors();
    let monitor = monitors
        .get(index as usize)
        .copied()
        .ok_or_else(|| PlatformError::Api(format!("显示器序号不存在: {index}")))?;
    create_for_monitor(monitor, options)
}

/// 构造采集源：开启 DirectX 捕获时先尝试 DXGI，失败自动创建 GDI 采集源。
fn create_for_monitor(
    monitor: MonitorRect,
    options: ScreenCaptureOptions,
) -> Result<Box<dyn ScreenSource>, PlatformError> {
    if options.prefer_dxgi {
        match DxgiCapture::new(monitor) {
            Ok(dxgi) => {
                log::info!(
                    "显示器 {}x{}@({},{}) 使用 DXGI 桌面复制采集",
                    monitor.width,
                    monitor.height,
                    monitor.left,
                    monitor.top
                );
                return Ok(Box::new(DxgiScreenSource {
                    monitor,
                    desktop_name: current_thread_desktop_name(),
                    state: CaptureState::Dxgi(dxgi),
                    last_frame: ScreenFrame::default(),
                    has_frame: false,
                    initial_timeouts: 0,
                }));
            }
            Err(e) => {
                log::warn!("DXGI 桌面复制不可用，回退 GDI 采集: {e}");
            }
        }
    }
    Ok(Box::new(GdiScreenSource::new_with_rect(monitor)?))
}

/// 显示器采集源状态：DXGI 运行中或已降级 GDI。
enum CaptureState {
    Dxgi(DxgiCapture),
    Gdi(GdiScreenSource),
}

/// 包装采集源：运行期发生不可恢复的 DXGI 错误时自动切换到 GDI。
struct DxgiScreenSource {
    monitor: MonitorRect,
    /// 创建 DXGI 复制时的线程输入桌面名，用于发现锁屏/UAC 等桌面切换
    desktop_name: String,
    state: CaptureState,
    /// 最近一次成功采集的画面，用于 DXGI 无新帧时复用
    last_frame: ScreenFrame,
    has_frame: bool,
    initial_timeouts: u32,
}

impl DxgiScreenSource {
    /// 释放 DXGI 资源并重建 GDI 采集源（跟随当前输入桌面）。
    fn switch_to_gdi(&mut self) -> Result<(), PlatformError> {
        let gdi = GdiScreenSource::new_with_rect(self.monitor)?;
        self.state = CaptureState::Gdi(gdi);
        self.has_frame = false;
        self.last_frame = ScreenFrame::default();
        self.desktop_name = current_thread_desktop_name();
        Ok(())
    }

    /// 把缓存帧拷贝到调用方输出缓冲（多个显示器共享 scratch 时必须真实拷贝）。
    fn copy_cached(&self, out: &mut ScreenFrame) {
        out.width = self.monitor.width;
        out.height = self.monitor.height;
        out.rgb.clear();
        out.rgb.extend_from_slice(&self.last_frame.rgb);
    }
}

impl ScreenSource for DxgiScreenSource {
    fn dimensions(&self) -> (u32, u32) {
        (self.monitor.width, self.monitor.height)
    }

    fn capture(&mut self, out: &mut ScreenFrame) -> Result<(), PlatformError> {
        if let CaptureState::Gdi(gdi) = &mut self.state {
            return gdi.capture(out);
        }

        // 跟随当前输入桌面；桌面切换（锁屏/UAC 等）后 DXGI 无法再访问旧桌面
        select_input_desktop();
        let desktop_name = current_thread_desktop_name();
        if desktop_name != self.desktop_name {
            log::info!(
                "输入桌面已切换（{} -> {}），屏幕采集回退 GDI",
                self.desktop_name,
                desktop_name
            );
            self.switch_to_gdi()?;
            return match &mut self.state {
                CaptureState::Gdi(gdi) => gdi.capture(out),
                CaptureState::Dxgi(_) => Err(PlatformError::Api("采集源状态异常".into())),
            };
        }

        let timeout = if self.has_frame {
            0
        } else {
            INITIAL_ACQUIRE_TIMEOUT_MS
        };
        let poll = match &mut self.state {
            CaptureState::Dxgi(dxgi) => dxgi.poll(&mut self.last_frame.rgb, timeout),
            CaptureState::Gdi(_) => unreachable!("上方已处理 GDI 状态"),
        };
        match poll {
            Ok(FramePoll::NewFrame) => {
                self.has_frame = true;
                self.initial_timeouts = 0;
                self.copy_cached(out);
                Ok(())
            }
            Ok(FramePoll::NoFrame) if self.has_frame => {
                // 桌面静止或瞬时超时：复用上一帧，避免被上层当作采集失败
                self.copy_cached(out);
                Ok(())
            }
            Ok(FramePoll::NoFrame) => {
                self.initial_timeouts += 1;
                if self.initial_timeouts >= INITIAL_TIMEOUT_LIMIT {
                    log::warn!("DXGI 首帧等待多次超时，回退 GDI 采集");
                    self.switch_to_gdi()?;
                    return match &mut self.state {
                        CaptureState::Gdi(gdi) => gdi.capture(out),
                        CaptureState::Dxgi(_) => Err(PlatformError::Api("采集源状态异常".into())),
                    };
                }
                Err(PlatformError::Api("DXGI 暂时没有可用画面帧".into()))
            }
            Err(e) => {
                log::warn!("DXGI 采集失败，回退 GDI 采集: {e}");
                self.switch_to_gdi()?;
                match &mut self.state {
                    CaptureState::Gdi(gdi) => gdi.capture(out),
                    CaptureState::Dxgi(_) => Err(PlatformError::Api("采集源状态异常".into())),
                }
            }
        }
    }
}

/// 一次 DXGI 轮询的结果。
enum FramePoll {
    /// 获取到新帧并已转换为 RGB24。
    NewFrame,
    /// 超时或没有新桌面画面。
    NoFrame,
}

/// DXGI 桌面复制上下文（D3D11 设备 + 输出复制 + 暂存纹理）。
struct DxgiCapture {
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    /// 保留设备引用，确保输出复制期间设备存活
    _device: ID3D11Device,
    /// 延迟创建的 CPU 可读暂存纹理（尺寸跟随首帧）
    staging: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    /// 暂存纹理尺寸（用于发现分辨率变化）
    staging_size: (u32, u32),
}

impl DxgiCapture {
    /// 找到与目标显示器矩形匹配的 DXGI 输出并创建桌面复制。
    fn new(monitor: MonitorRect) -> Result<Self, PlatformError> {
        select_input_desktop();
        if monitor.width == 0 || monitor.height == 0 {
            return Err(PlatformError::NoDisplay);
        }
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()
                .map_err(|e| PlatformError::Api(format!("CreateDXGIFactory1 失败: {e}")))?;
            let (adapter, output1) = find_output(&factory, monitor)?;
            let adapter_base: IDXGIAdapter = adapter
                .cast()
                .map_err(|e| PlatformError::Api(format!("查询 IDXGIAdapter 失败: {e}")))?;

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter_base,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE(std::ptr::null_mut()),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| PlatformError::Api(format!("D3D11CreateDevice 失败: {e}")))?;
            let device =
                device.ok_or_else(|| PlatformError::Api("D3D11CreateDevice 未返回设备".into()))?;
            let context = context
                .ok_or_else(|| PlatformError::Api("D3D11CreateDevice 未返回上下文".into()))?;

            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| PlatformError::Api(format!("DuplicateOutput 失败: {e}")))?;
            let desc: DXGI_OUTDUPL_DESC = duplication.GetDesc();
            if desc.ModeDesc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                return Err(PlatformError::Api(format!(
                    "DXGI 输出格式 {:?} 不是 BGRA8",
                    desc.ModeDesc.Format
                )));
            }
            if is_rotated(desc.Rotation) {
                return Err(PlatformError::Api("显示器已旋转，DXGI 采集回退 GDI".into()));
            }
            if desc.ModeDesc.Width != monitor.width || desc.ModeDesc.Height != monitor.height {
                return Err(PlatformError::Api(format!(
                    "DXGI 输出尺寸 {}x{} 与显示器 {}x{} 不一致",
                    desc.ModeDesc.Width, desc.ModeDesc.Height, monitor.width, monitor.height
                )));
            }
            Ok(Self {
                context,
                duplication,
                _device: device,
                staging: None,
                width: monitor.width,
                height: monitor.height,
                staging_size: (0, 0),
            })
        }
    }

    /// 非阻塞/限时轮询一帧；有新帧时写入 `rgb`（紧凑 RGB24）。
    fn poll(&mut self, rgb: &mut Vec<u8>, timeout_ms: u32) -> Result<FramePoll, PlatformError> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            if let Err(e) = self
                .duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
            {
                if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(FramePoll::NoFrame);
                }
                return Err(PlatformError::Api(format!("AcquireNextFrame 失败: {e}")));
            }
            // 已成功 AcquireNextFrame：无论处理结果如何都必须 ReleaseFrame
            let acquired = self.copy_acquired(&info, resource.as_ref(), rgb);
            let released = self.duplication.ReleaseFrame();
            match (acquired, released) {
                (Err(e), _) => Err(e),
                (Ok(_), Err(e)) => Err(PlatformError::Api(format!("ReleaseFrame 失败: {e}"))),
                (Ok(poll), Ok(())) => Ok(poll),
            }
        }
    }

    /// 将已获取的桌面资源拷贝到暂存纹理并转换；调用方负责 `ReleaseFrame`。
    unsafe fn copy_acquired(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<&IDXGIResource>,
        rgb: &mut Vec<u8>,
    ) -> Result<FramePoll, PlatformError> {
        // 仅指针/鼠标移动或空帧时 LastPresentTime 为 0，没有新的桌面图像
        if info.LastPresentTime == 0 || info.AccumulatedFrames == 0 {
            return Ok(FramePoll::NoFrame);
        }
        let Some(resource) = resource else {
            return Ok(FramePoll::NoFrame);
        };
        let texture: ID3D11Texture2D = resource
            .cast()
            .map_err(|e| PlatformError::Api(format!("获取 ID3D11Texture2D 失败: {e}")))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(PlatformError::Api(format!(
                "桌面帧格式 {:?} 不是 BGRA8",
                desc.Format
            )));
        }
        if desc.Width != self.width || desc.Height != self.height {
            return Err(PlatformError::Api(format!(
                "桌面帧尺寸 {}x{} 与显示器 {}x{} 不一致",
                desc.Width, desc.Height, self.width, self.height
            )));
        }
        self.ensure_staging(desc.Width, desc.Height)?;
        let staging = self
            .staging
            .as_ref()
            .ok_or_else(|| PlatformError::Api("DXGI 暂存纹理未创建".into()))?;
        unsafe {
            self.context.CopyResource(staging, &texture);
            let mut mapped =
                windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| PlatformError::Api(format!("Map 暂存纹理失败: {e}")))?;
            let convert = (|| -> Result<(), PlatformError> {
                if mapped.pData.is_null() {
                    return Err(PlatformError::Api("暂存纹理映射地址为空".into()));
                }
                let pitch = mapped.RowPitch as usize;
                let row_len = self.width as usize * 4;
                let height = self.height as usize;
                let need = if height == 0 {
                    0
                } else {
                    (height - 1)
                        .checked_mul(pitch)
                        .and_then(|n| n.checked_add(row_len))
                        .ok_or_else(|| PlatformError::Api("屏幕尺寸溢出".into()))?
                };
                let src = std::slice::from_raw_parts(mapped.pData as *const u8, need);
                bgra_rows_to_rgb(src, pitch, self.width as usize, height, rgb)
            })();
            self.context.Unmap(staging, 0);
            convert?;
        }
        Ok(FramePoll::NewFrame)
    }

    /// 延迟创建 CPU 可读的暂存纹理；分辨率变化时重建。
    fn ensure_staging(&mut self, width: u32, height: u32) -> Result<(), PlatformError> {
        if self.staging.is_some() && self.staging_size == (width, height) {
            return Ok(());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe {
            self._device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(|e| PlatformError::Api(format!("创建暂存纹理失败: {e}")))?;
        }
        let texture =
            texture.ok_or_else(|| PlatformError::Api("CreateTexture2D 未返回纹理".into()))?;
        self.staging = Some(texture);
        self.staging_size = (width, height);
        Ok(())
    }
}

/// 在适配器/输出中查找与显示器矩形匹配且已连接到桌面的 DXGI 输出。
unsafe fn find_output(
    factory: &IDXGIFactory1,
    monitor: MonitorRect,
) -> Result<(IDXGIAdapter1, IDXGIOutput1), PlatformError> {
    let mut adapter_index = 0u32;
    loop {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_index) }) else {
            break;
        };
        let mut output_index = 0u32;
        loop {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                break;
            };
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                output_index += 1;
                continue;
            };
            if desc.AttachedToDesktop.as_bool() && rect_matches(&desc.DesktopCoordinates, monitor) {
                if is_rotated(desc.Rotation) {
                    return Err(PlatformError::Api("显示器已旋转，DXGI 采集回退 GDI".into()));
                }
                let output1: IDXGIOutput1 = output
                    .cast()
                    .map_err(|e| PlatformError::Api(format!("查询 IDXGIOutput1 失败: {e}")))?;
                return Ok((adapter, output1));
            }
            output_index += 1;
        }
        adapter_index += 1;
    }
    Err(PlatformError::Api(format!(
        "未找到与显示器 {}x{}@({},{}) 匹配的 DXGI 输出",
        monitor.width, monitor.height, monitor.left, monitor.top
    )))
}

/// 显示器矩形是否匹配（位置与尺寸完全一致）。
fn rect_matches(rect: &RECT, monitor: MonitorRect) -> bool {
    rect.left == monitor.left
        && rect.top == monitor.top
        && (rect.right - rect.left) == monitor.width as i32
        && (rect.bottom - rect.top) == monitor.height as i32
}

/// 输出是否处于 90/180/270 度旋转状态。
fn is_rotated(rotation: DXGI_MODE_ROTATION) -> bool {
    rotation != DXGI_MODE_ROTATION_IDENTITY && rotation != DXGI_MODE_ROTATION_UNSPECIFIED
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    fn monitor(left: i32, top: i32, width: u32, height: u32, primary: bool) -> MonitorRect {
        MonitorRect {
            left,
            top,
            width,
            height,
            primary,
        }
    }

    #[test]
    fn 显示器矩形匹配包含负坐标() {
        let m = monitor(-1920, 0, 1920, 1080, false);
        assert!(rect_matches(&rect(-1920, 0, 0, 1080), m));
        assert!(!rect_matches(&rect(0, 0, 1920, 1080), m));
        assert!(!rect_matches(&rect(-1920, 0, 0, 1079), m));
    }

    #[test]
    fn 旋转判断只把单位与未指定视为未旋转() {
        assert!(!is_rotated(DXGI_MODE_ROTATION_IDENTITY));
        assert!(!is_rotated(DXGI_MODE_ROTATION_UNSPECIFIED));
        for deg in [2, 3, 4] {
            assert!(is_rotated(DXGI_MODE_ROTATION(deg)));
        }
    }

    #[test]
    #[ignore = "需要真实交互式桌面，手动执行"]
    fn 真实_优先_dxgi_采集源不可用时回退仍可抓帧() {
        crate::windows::enable_dpi_awareness();
        let mut src = match create_screen_source(ScreenCaptureOptions {
            prefer_dxgi: true,
            ..Default::default()
        }) {
            Ok(s) => s,
            Err(PlatformError::NoDisplay) => return,
            Err(e) => panic!("创建采集源失败: {e}"),
        };
        let (w, h) = src.dimensions();
        assert!(w > 0 && h > 0);
        let mut frame = ScreenFrame::default();
        match src.capture(&mut frame) {
            Ok(()) => {
                assert_eq!((frame.width, frame.height), (w, h));
                assert_eq!(frame.rgb.len(), (w * h * 3) as usize);
                src.capture(&mut frame).expect("连续第二帧失败");
                assert_eq!(frame.rgb.len(), (w * h * 3) as usize);
            }
            Err(e) if e.to_string().contains("BitBlt") => {
                // 锁屏/无交互桌面时 GDI 回退也会失败，跳过断言
            }
            Err(e) => panic!("抓帧失败: {e}"),
        }
    }

    #[test]
    fn 采集选项默认优先_dxgi_且可关闭() {
        assert!(ScreenCaptureOptions::default().prefer_dxgi);
        assert!(
            !ScreenCaptureOptions {
                prefer_dxgi: false,
                ..Default::default()
            }
            .prefer_dxgi
        );
    }

    #[test]
    #[ignore = "需要真实交互式桌面，手动执行"]
    fn 真实_dxgi_采集一帧并复用缓存() {
        crate::windows::enable_dpi_awareness();
        let monitors = enumerate_monitors();
        let Some(m) = monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| monitors.first())
            .copied()
        else {
            return; // 无显示环境跳过
        };
        let mut dxgi = match DxgiCapture::new(m) {
            Ok(d) => d,
            Err(e) => {
                // 远程会话/其它程序占用桌面复制/无交互桌面时不可用，由上层自动回退 GDI
                eprintln!(
                    "当前环境 DXGI 不可用（桌面 {}），跳过真实 DXGI 抓帧: {e}",
                    current_thread_desktop_name()
                );
                return;
            }
        };
        let mut rgb = Vec::new();
        let mut got = false;
        for _ in 0..10 {
            match dxgi.poll(&mut rgb, 200).expect("DXGI 轮询失败") {
                FramePoll::NewFrame => {
                    got = true;
                    break;
                }
                FramePoll::NoFrame => {}
            }
        }
        assert!(got, "DXGI 应能采集到首帧");
        assert_eq!(rgb.len(), (m.width as usize) * (m.height as usize) * 3);

        // 通过包装采集源再抓一帧，并验证无新帧时复用缓存不报错
        let mut src = DxgiScreenSource {
            monitor: m,
            desktop_name: current_thread_desktop_name(),
            state: CaptureState::Dxgi(dxgi),
            last_frame: ScreenFrame::default(),
            has_frame: false,
            initial_timeouts: 0,
        };
        let mut frame = ScreenFrame::default();
        src.capture(&mut frame).expect("包装采集源首帧失败");
        assert_eq!((frame.width, frame.height), (m.width, m.height));
        assert_eq!(
            frame.rgb.len(),
            (m.width as usize) * (m.height as usize) * 3
        );
        let first = frame.rgb.clone();
        src.capture(&mut frame).expect("静态桌面应复用缓存帧");
        assert_eq!((frame.width, frame.height), (m.width, m.height));
        assert_eq!(frame.rgb.len(), first.len());
    }
}
