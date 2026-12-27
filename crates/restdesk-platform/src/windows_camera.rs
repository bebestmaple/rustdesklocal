//! Windows 摄像头采集（Media Foundation SourceReader）。
//!
//! 采集源在独立工作线程内持有 COM 对象并同步读取样本，避免跨线程调用 COM 接口；
//! 主线程通过通道提交复用的 `ScreenFrame`，工作线程转换为紧凑 RGB24 后回传。

use std::ffi::c_void;
use std::ptr::{null_mut, slice_from_raw_parts};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaBuffer, IMFMediaSource, IMFSample, IMFSourceReader,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromMediaSource, MFEnumDeviceSources, MFMediaType_Video, MFSTARTUP_LITE,
    MFShutdown, MFStartup, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};

use super::PlatformError;
use super::camera::CameraInfo;
use super::screen::{ScreenFrame, ScreenSource, bgra_rows_to_rgb};

/// Media Foundation 会话守卫：进入时初始化 COM 与 Media Foundation，退出时配对释放。
struct MfGuard {
    com_initialized: bool,
}

impl MfGuard {
    fn new() -> Result<Self, PlatformError> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let com_initialized = if hr.is_ok() {
                true
            } else if hr == RPC_E_CHANGED_MODE {
                false
            } else {
                return Err(PlatformError::Api(format!("初始化 COM 失败: {hr:?}")));
            };
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                if com_initialized {
                    CoUninitialize();
                }
                return Err(PlatformError::Api(format!(
                    "初始化 Media Foundation 失败: {e}"
                )));
            }
            Ok(Self { com_initialized })
        }
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
            if self.com_initialized {
                CoUninitialize();
            }
        }
    }
}

/// 枚举视频采集设备激活对象（调用方负责持有返回列表）。
fn enumerate_activates() -> Result<Vec<IMFActivate>, PlatformError> {
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 1)
            .map_err(|e| PlatformError::Api(format!("创建设备枚举属性失败: {e}")))?;
        let attrs = attrs.ok_or_else(|| PlatformError::Api("设备枚举属性为空".into()))?;
        attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(|e| PlatformError::Api(format!("设置采集设备类型失败: {e}")))?;
        let mut raw: *mut Option<IMFActivate> = null_mut();
        let mut count: u32 = 0;
        MFEnumDeviceSources(&attrs, &mut raw, &mut count)
            .map_err(|e| PlatformError::Api(format!("枚举摄像头失败: {e}")))?;
        if count == 0 || raw.is_null() {
            return Ok(Vec::new());
        }
        let slice = &*slice_from_raw_parts(raw as *const Option<IMFActivate>, count as usize);
        let list: Vec<IMFActivate> = slice.iter().filter_map(|item| item.clone()).collect();
        CoTaskMemFree(Some(raw as *const c_void));
        Ok(list)
    }
}

/// 读取设备友好名称，失败时回退为“摄像头 N”。
fn activate_name(activate: &IMFActivate, index: usize) -> String {
    unsafe {
        let len = activate
            .GetStringLength(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
            .unwrap_or(0) as usize;
        if len > 0 {
            let mut buf = vec![0u16; len + 1];
            if activate
                .GetString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut buf, None)
                .is_ok()
            {
                let name = String::from_utf16_lossy(&buf[..len]);
                if !name.trim().is_empty() {
                    return name;
                }
            }
        }
    }
    format!("摄像头 {}", index + 1)
}

/// 已打开并配置为 RGB32 输出的摄像头读取器。
struct OpenedCamera {
    reader: IMFSourceReader,
    _source: IMFMediaSource,
    _activate: IMFActivate,
    width: u32,
    height: u32,
    /// 默认行跨距（负数表示自下而上存储）
    stride: i32,
}

/// 打开指定序号的摄像头并配置为选定分辨率的 RGB32 输出。
fn open_camera(index: u32) -> Result<OpenedCamera, PlatformError> {
    let activates = enumerate_activates()?;
    let activate = activates
        .get(index as usize)
        .cloned()
        .ok_or_else(|| PlatformError::Api(format!("摄像头序号不存在: {index}")))?;
    unsafe {
        let source: IMFMediaSource = activate
            .ActivateObject()
            .map_err(|e| PlatformError::Api(format!("打开摄像头失败: {e}")))?;
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 1)
            .map_err(|e| PlatformError::Api(format!("创建摄像头属性失败: {e}")))?;
        let attrs = attrs.ok_or_else(|| PlatformError::Api("摄像头属性为空".into()))?;
        attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(|e| PlatformError::Api(format!("启用摄像头视频处理失败: {e}")))?;
        let reader = MFCreateSourceReaderFromMediaSource(&source, &attrs)
            .map_err(|e| PlatformError::Api(format!("创建摄像头读取器失败: {e}")))?;

        // 查询原生支持的最大分辨率，尽量以最高分辨率输出
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let mut best = (0u32, 0u32);
        for i in 0..64u32 {
            let Ok(mt) = reader.GetNativeMediaType(stream, i) else {
                break;
            };
            if let Ok(size) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                let w = (size >> 32) as u32;
                let h = (size & 0xffff_ffff) as u32;
                if u64::from(w) * u64::from(h) > u64::from(best.0) * u64::from(best.1) {
                    best = (w, h);
                }
            }
        }

        let media = MFCreateMediaType()
            .map_err(|e| PlatformError::Api(format!("创建摄像头媒体类型失败: {e}")))?;
        media
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| PlatformError::Api(format!("设置视频主类型失败: {e}")))?;
        media
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|e| PlatformError::Api(format!("设置 RGB32 格式失败: {e}")))?;
        if best.0 > 0 && best.1 > 0 {
            let packed = (u64::from(best.0) << 32) | u64::from(best.1);
            // 部分摄像头不支持指定帧尺寸时退回默认输出尺寸，不视为失败
            let _ = media.SetUINT64(&MF_MT_FRAME_SIZE, packed);
        }
        reader
            .SetCurrentMediaType(stream, None, &media)
            .map_err(|e| PlatformError::Api(format!("设置摄像头输出格式失败: {e}")))?;
        let actual = reader
            .GetCurrentMediaType(stream)
            .map_err(|e| PlatformError::Api(format!("读取摄像头输出格式失败: {e}")))?;
        let size = actual
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .map_err(|e| PlatformError::Api(format!("读取摄像头分辨率失败: {e}")))?;
        let width = (size >> 32) as u32;
        let height = (size & 0xffff_ffff) as u32;
        if width == 0 || height == 0 {
            return Err(PlatformError::Api("摄像头分辨率无效".into()));
        }
        let stride = actual
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or(width as i32 * 4);
        Ok(OpenedCamera {
            reader,
            _source: source,
            _activate: activate,
            width,
            height,
            stride,
        })
    }
}

/// 读取一帧样本并转换为紧凑 RGB24。
fn read_camera_frame(camera: &OpenedCamera, frame: &mut ScreenFrame) -> Result<(), String> {
    unsafe {
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let mut actual_stream = 0u32;
        let mut flags = 0u32;
        let mut timestamp = 0i64;
        let mut sample: Option<IMFSample> = None;
        loop {
            camera
                .reader
                .ReadSample(
                    stream,
                    0,
                    Some(&mut actual_stream),
                    Some(&mut flags),
                    Some(&mut timestamp),
                    Some(&mut sample),
                )
                .map_err(|e| format!("读取摄像头画面失败: {e}"))?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Err("摄像头流已结束".to_string());
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
                log::debug!("摄像头输出媒体类型发生变化");
            }
            if sample.is_some() {
                break;
            }
        }
        let sample = sample.ok_or_else(|| "摄像头未返回画面样本".to_string())?;
        let buffer: IMFMediaBuffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| format!("获取摄像头帧缓冲失败: {e}"))?;
        let mut ptr: *mut u8 = null_mut();
        let mut max_len = 0u32;
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))
            .map_err(|e| format!("锁定摄像头帧缓冲失败: {e}"))?;
        let _ = max_len;
        let result = if ptr.is_null() {
            Err("摄像头帧缓冲为空".to_string())
        } else {
            let data = std::slice::from_raw_parts(ptr, cur_len as usize);
            convert_camera_bgra(data, camera.stride, camera.width, camera.height, frame)
                .map_err(|e| e.to_string())
        };
        let _ = buffer.Unlock();
        result
    }
}

/// 将摄像头 RGB32（BGRA/X）帧转换为紧凑 RGB24。
fn convert_camera_bgra(
    src: &[u8],
    stride: i32,
    width: u32,
    height: u32,
    frame: &mut ScreenFrame,
) -> Result<(), PlatformError> {
    let row_len = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| PlatformError::Api("摄像头宽度溢出".into()))?;
    let h = height as usize;
    let abs_stride = stride.unsigned_abs() as usize;
    if abs_stride < row_len {
        return Err(PlatformError::Api(format!(
            "摄像头行跨距不足: 需要至少 {row_len}，实际 {abs_stride}"
        )));
    }
    frame.resize(width, height);
    if stride >= 0 {
        bgra_rows_to_rgb(src, abs_stride, width as usize, h, &mut frame.rgb)
    } else {
        // 自下而上存储：先按行翻转成连续缓冲，再复用公共转换
        let need = abs_stride
            .checked_mul(h)
            .ok_or_else(|| PlatformError::Api("摄像头缓冲尺寸溢出".into()))?;
        if src.len() < need {
            return Err(PlatformError::Api(format!(
                "摄像头帧长度不足: 需要 {need}，实际 {}",
                src.len()
            )));
        }
        let mut flipped = vec![0u8; row_len * h];
        for y in 0..h {
            let src_row = (h - 1 - y) * abs_stride;
            flipped[y * row_len..(y + 1) * row_len]
                .copy_from_slice(&src[src_row..src_row + row_len]);
        }
        bgra_rows_to_rgb(&flipped, row_len, width as usize, h, &mut frame.rgb)
    }
}

/// 工作线程命令：提交待填充帧并等待结果。
enum CameraCmd {
    Capture(ScreenFrame, Sender<Result<ScreenFrame, String>>),
}

/// Windows 摄像头采集源（`ScreenSource` 实现）。
pub struct WindowsCameraSource {
    width: u32,
    height: u32,
    tx: Option<Sender<CameraCmd>>,
    join: Option<JoinHandle<()>>,
}

impl WindowsCameraSource {
    fn open(index: u32) -> Result<Self, PlatformError> {
        let (init_tx, init_rx) = mpsc::channel::<Result<(u32, u32), String>>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<CameraCmd>();
        let handle = thread::Builder::new()
            .name(format!("restdesk-camera-{index}"))
            .spawn(move || camera_worker(index, init_tx, cmd_rx))
            .map_err(|e| PlatformError::Api(format!("启动摄像头线程失败: {e}")))?;
        let (width, height) = match init_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(dims)) => dims,
            Ok(Err(e)) => {
                let _ = handle.join();
                return Err(PlatformError::Api(e));
            }
            Err(_) => {
                let _ = handle.join();
                return Err(PlatformError::Api("等待摄像头初始化超时".into()));
            }
        };
        Ok(Self {
            width,
            height,
            tx: Some(cmd_tx),
            join: Some(handle),
        })
    }
}

/// 摄像头工作线程：独占 COM 对象并循环处理采集请求。
fn camera_worker(
    index: u32,
    init_tx: Sender<Result<(u32, u32), String>>,
    rx: mpsc::Receiver<CameraCmd>,
) {
    let guard = match MfGuard::new() {
        Ok(g) => g,
        Err(e) => {
            let _ = init_tx.send(Err(e.to_string()));
            return;
        }
    };
    let camera = match open_camera(index) {
        Ok(c) => c,
        Err(e) => {
            let _ = init_tx.send(Err(e.to_string()));
            return;
        }
    };
    let _ = init_tx.send(Ok((camera.width, camera.height)));
    while let Ok(CameraCmd::Capture(mut frame, reply)) = rx.recv() {
        let result = match read_camera_frame(&camera, &mut frame) {
            Ok(()) => Ok(frame),
            Err(e) => Err(e),
        };
        let _ = reply.send(result);
    }
    drop(camera);
    drop(guard);
}

impl ScreenSource for WindowsCameraSource {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn capture(&mut self, out: &mut ScreenFrame) -> Result<(), PlatformError> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| PlatformError::Api("摄像头已关闭".into()))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(CameraCmd::Capture(std::mem::take(out), reply_tx))
            .map_err(|_| PlatformError::Api("摄像头工作线程已退出".into()))?;
        match reply_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(frame)) => {
                *out = frame;
                Ok(())
            }
            Ok(Err(e)) => Err(PlatformError::Api(e)),
            Err(_) => Err(PlatformError::Api("等待摄像头画面超时".into())),
        }
    }
}

impl Drop for WindowsCameraSource {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 枚举本机摄像头及分辨率。
pub fn list_cameras() -> Vec<CameraInfo> {
    let guard = match MfGuard::new() {
        Ok(g) => g,
        Err(e) => {
            log::warn!("初始化摄像头枚举失败: {e}");
            return Vec::new();
        }
    };
    let activates = match enumerate_activates() {
        Ok(list) => list,
        Err(e) => {
            log::warn!("枚举摄像头失败: {e}");
            drop(guard);
            return Vec::new();
        }
    };
    let mut list = Vec::new();
    for (i, activate) in activates.iter().enumerate() {
        let name = activate_name(activate, i);
        let (width, height) = match open_camera(i as u32) {
            Ok(camera) => (camera.width, camera.height),
            Err(e) => {
                log::debug!("查询摄像头「{name}」能力失败: {e}");
                continue;
            }
        };
        list.push(CameraInfo {
            index: i as u32,
            name,
            width,
            height,
        });
    }
    drop(guard);
    list
}

/// 按序号创建摄像头采集源。
pub fn create_camera_source(index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
    Ok(Box::new(WindowsCameraSource::open(index)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 摄像头帧转换支持正跨距与自下而上跨距() {
        let width = 2u32;
        let height = 2u32;
        // 2x2 四像素：左上红、右上绿、左下蓝、右下白（BGRA 顺序）
        let top_down = vec![
            0, 0, 255, 255, 0, 255, 0, 255, // 红, 绿
            255, 0, 0, 255, 255, 255, 255, 255, // 蓝, 白
        ];
        let mut frame = ScreenFrame::default();
        convert_camera_bgra(&top_down, 8, width, height, &mut frame).unwrap();
        assert_eq!(frame.pixel(0, 0), Some([255, 0, 0]));
        assert_eq!(frame.pixel(1, 0), Some([0, 255, 0]));
        assert_eq!(frame.pixel(0, 1), Some([0, 0, 255]));
        assert_eq!(frame.pixel(1, 1), Some([255, 255, 255]));

        // 自下而上存储（负跨距）：首行是画面底行（蓝、白）
        let bottom_up = vec![
            255, 0, 0, 255, 255, 255, 255, 255, // 蓝, 白
            0, 0, 255, 255, 0, 255, 0, 255, // 红, 绿
        ];
        convert_camera_bgra(&bottom_up, -8, width, height, &mut frame).unwrap();
        assert_eq!(frame.pixel(0, 0), Some([255, 0, 0]));
        assert_eq!(frame.pixel(1, 1), Some([255, 255, 255]));
    }
}
