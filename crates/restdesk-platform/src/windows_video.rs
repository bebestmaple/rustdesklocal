//! Windows Media Foundation 硬件 H.264/H.265 编解码实现。
//!
//! 仅枚举带 `MFT_ENUM_FLAG_HARDWARE` 的编码器/解码器 MFT，不做软件 MFT 回退；
//! 调用方在创建失败或编码/解码出错时回退到 JPEG 推流。

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::sync::OnceLock;

use windows::Win32::Foundation::VARIANT_BOOL;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFAttributes, IMFMediaType, IMFSample, IMFTransform, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

use super::video_codec::{DecodedRgb, VideoChroma, VideoCodec, VideoDecoder, VideoEncoder};

/// 本线程是否由我们成功调用了 CoInitializeEx（需要配对 CoUninitialize）。
struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init() -> Self {
        let should_uninit = unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            // S_OK(0) 表示本次初始化成功需要反初始化；S_FALSE(1) 表示已初始化；失败 RPC_E_CHANGED_MODE 仍可使用现有套间
            hr.0 == 0
        };
        Self { should_uninit }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

fn ensure_mf() -> Result<(), String> {
    static MF_INIT: OnceLock<bool> = OnceLock::new();
    let ok = *MF_INIT.get_or_init(|| unsafe {
        windows::Win32::Media::MediaFoundation::MFStartup(
            windows::Win32::Media::MediaFoundation::MF_VERSION,
            windows::Win32::Media::MediaFoundation::MFSTARTUP_LITE,
        )
        .is_ok()
    });
    if ok {
        Ok(())
    } else {
        Err("初始化 Windows Media Foundation 失败".to_string())
    }
}

fn win_err(context: &str, err: windows::core::Error) -> String {
    format!("{context}: {err}")
}

fn subtype_for(codec: VideoCodec) -> Result<GUID, String> {
    match codec {
        VideoCodec::H264 => Ok(windows::Win32::Media::MediaFoundation::MFVideoFormat_H264),
        VideoCodec::Hevc => Ok(windows::Win32::Media::MediaFoundation::MFVideoFormat_HEVC),
        VideoCodec::Jpeg => Err("JPEG 不使用硬件 MFT 编解码".to_string()),
        VideoCodec::Vp8 | VideoCodec::Vp9 | VideoCodec::Av1 => {
            Err(format!("{} 使用软件编解码，不走硬件 MFT", codec.name()))
        }
    }
}

/// 枚举指定类别与 subtype 的硬件 MFT 激活对象。
unsafe fn enum_hardware_mfts(
    category: GUID,
    input_subtype: GUID,
    output_subtype: GUID,
) -> Result<Vec<IMFActivate>, String> {
    use windows::Win32::Media::MediaFoundation::{
        MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
    };
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: input_subtype,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_subtype,
    };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SYNCMFT;
    let mut activates: *mut Option<IMFActivate> = null_mut();
    let mut count: u32 = 0;
    unsafe {
        MFTEnumEx(
            category,
            flags,
            Some(&input),
            Some(&output),
            &mut activates,
            &mut count,
        )
    }
    .map_err(|e| win_err("枚举硬件视频 MFT 失败", e))?;
    let mut out = Vec::new();
    if !activates.is_null() {
        unsafe {
            let slice = std::slice::from_raw_parts(activates, count as usize);
            for item in slice {
                if let Some(a) = item {
                    out.push(a.clone());
                }
            }
            CoTaskMemFree(Some(activates as *const c_void));
        }
    }
    Ok(out)
}

/// NV12 是解码与编码共同使用的原始像素格式。
fn mf_video_format_nv12() -> GUID {
    windows::Win32::Media::MediaFoundation::MFVideoFormat_NV12
}

unsafe fn new_media_type(
    subtype: GUID,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<IMFMediaType, String> {
    use windows::Win32::Media::MediaFoundation::{
        MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MFVideoInterlace_Progressive,
    };
    let ty = unsafe { MFCreateMediaType() }.map_err(|e| win_err("创建媒体类型失败", e))?;
    let attrs: IMFAttributes = ty.cast().map_err(|e| win_err("查询媒体类型属性失败", e))?;
    unsafe {
        attrs
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| win_err("设置主媒体类型失败", e))?;
        attrs
            .SetGUID(&MF_MT_SUBTYPE, &subtype)
            .map_err(|e| win_err("设置子媒体类型失败", e))?;
        if width > 0 && height > 0 {
            attrs
                .SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(width) << 32) | u64::from(height),
                )
                .map_err(|e| win_err("设置帧尺寸失败", e))?;
        }
        if fps > 0 {
            attrs
                .SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps) << 32) | 1)
                .map_err(|e| win_err("设置帧率失败", e))?;
            attrs
                .SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)
                .map_err(|e| win_err("设置像素宽高比失败", e))?;
        }
        attrs
            .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .map_err(|e| win_err("设置逐行扫描失败", e))?;
    }
    let _ = MF_MT_AVG_BITRATE;
    Ok(ty)
}

unsafe fn set_bitrate(ty: &IMFMediaType, bitrate: u32) -> Result<(), String> {
    use windows::Win32::Media::MediaFoundation::MF_MT_AVG_BITRATE;
    let attrs: IMFAttributes = ty.cast().map_err(|e| win_err("查询媒体类型属性失败", e))?;
    unsafe { attrs.SetUINT32(&MF_MT_AVG_BITRATE, bitrate) }
        .map_err(|e| win_err("设置编码码率失败", e))
}

/// 构造 `VT_UI4` 变体，供 `ICodecAPI::SetValue` 传入码率。
fn bitrate_variant(bitrate_bps: u32) -> VARIANT {
    let mut inner = VARIANT_0_0::default();
    inner.vt = VT_UI4;
    inner.Anonymous.ulVal = bitrate_bps;
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(inner),
        },
    }
}

/// 构造 `VT_BOOL` 变体，供 `ICodecAPI::SetValue` 传入布尔型编码器属性。
fn bool_variant(value: bool) -> VARIANT {
    let mut inner = VARIANT_0_0::default();
    inner.vt = VT_BOOL;
    inner.Anonymous.boolVal = if value {
        VARIANT_BOOL(-1)
    } else {
        VARIANT_BOOL(0)
    };
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(inner),
        },
    }
}

/// 通过 `ICodecAPI` 运行时修改编码器平均码率（Windows Media Foundation / 硬件 MFT）。
fn apply_runtime_bitrate(api: &ICodecAPI, bitrate_kbps: u32) -> Result<(), String> {
    let bitrate_bps = bitrate_kbps.clamp(200, 200_000).saturating_mul(1000);
    let value = bitrate_variant(bitrate_bps);
    unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &value) }
        .map_err(|e| win_err("设置硬件编码器运行时码率失败", e))
}

/// 通过 `ICodecAPI` 设置布尔型编码器属性。
fn apply_codec_bool(api: &ICodecAPI, key: &GUID, value: bool) -> Result<(), String> {
    let variant = bool_variant(value);
    unsafe { api.SetValue(key, &variant) }.map_err(|e| win_err("设置硬件编码器布尔属性失败", e))
}

/// 请求硬件编码器把下一帧编码为关键帧（对应 FFmpeg/hwcodec 的 forced idr）。
///
/// Media Foundation H.264/H.265 编码器文档规定 `CODECAPI_AVEncVideoForceKeyFrame`
/// 使用 `VT_UI4` 值（非零即请求强制关键帧），编码器在输出关键帧后自动复位。
fn apply_force_keyframe(api: &ICodecAPI) -> Result<(), String> {
    let value = bitrate_variant(1);
    unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &value) }
        .map_err(|e| win_err("设置硬件编码器强制关键帧失败", e))
}

/// 通过 `ICodecAPI` 设置 `VT_UI4` 编码器属性。
fn apply_codec_u32(api: &ICodecAPI, key: &GUID, value: u32) -> Result<(), String> {
    let variant = bitrate_variant(value);
    unsafe { api.SetValue(key, &variant) }.map_err(|e| win_err("设置硬件编码器数值属性失败", e))
}

/// 启用编码器低延迟设置：无 B 帧重排与实时低延迟模式，消除首帧 3 帧启动缓冲。
fn apply_low_latency(api: &ICodecAPI) {
    // 各硬件厂商 MFT 支持的属性子集不同，不支持时静默忽略，不影响编码
    let _ = apply_codec_bool(api, &CODECAPI_AVLowLatencyMode, true);
    let _ = apply_codec_bool(api, &CODECAPI_AVEncCommonLowLatency, true);
    let _ = apply_codec_u32(
        api,
        &windows::Win32::Media::MediaFoundation::CODECAPI_AVEncMPVDefaultBPictureCount,
        0,
    );
}

fn start_streaming(transform: &IMFTransform) {
    use windows::Win32::Media::MediaFoundation::{
        MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    };
    unsafe {
        let _ = transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }
    let _ = MFT_MESSAGE_NOTIFY_END_OF_STREAM;
}

/// 从硬件 MFT 激活对象创建 IMFTransform 并启用低延迟属性。
unsafe fn activate_transform(activate: &IMFActivate) -> Result<IMFTransform, String> {
    let transform: IMFTransform =
        unsafe { activate.ActivateObject() }.map_err(|e| win_err("激活硬件 MFT 失败", e))?;
    if let Ok(attrs) = unsafe { transform.GetAttributes() } {
        // 硬件 MFT 多数是异步 MFT：先解自锁，再配合事件模型/同步调用使用
        unsafe {
            let _ = attrs.SetUINT32(
                &windows::Win32::Media::MediaFoundation::MF_TRANSFORM_ASYNC_UNLOCK,
                1,
            );
            let _ = attrs.SetUINT32(&windows::Win32::Media::MediaFoundation::MF_LOW_LATENCY, 1);
        }
    }
    Ok(transform)
}

unsafe fn make_sample(
    data: &[u8],
    time_100ns: i64,
    duration_100ns: i64,
) -> Result<IMFSample, String> {
    let sample = unsafe { MFCreateSample() }.map_err(|e| win_err("创建媒体采样失败", e))?;
    let buffer = unsafe { MFCreateMemoryBuffer(data.len().max(1) as u32) }
        .map_err(|e| win_err("创建媒体缓冲区失败", e))?;
    let mut ptr: *mut u8 = null_mut();
    unsafe { buffer.Lock(&mut ptr, None, None) }.map_err(|e| win_err("锁定媒体缓冲区失败", e))?;
    if !ptr.is_null() && !data.is_empty() {
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len()) };
    }
    unsafe { buffer.Unlock() }.map_err(|e| win_err("解锁媒体缓冲区失败", e))?;
    unsafe { buffer.SetCurrentLength(data.len() as u32) }
        .map_err(|e| win_err("设置媒体缓冲区长度失败", e))?;
    unsafe { sample.AddBuffer(&buffer) }.map_err(|e| win_err("挂载媒体缓冲区失败", e))?;
    unsafe { sample.SetSampleTime(time_100ns) }.map_err(|e| win_err("设置采样时间戳失败", e))?;
    unsafe { sample.SetSampleDuration(duration_100ns) }
        .map_err(|e| win_err("设置采样时长失败", e))?;
    Ok(sample)
}

/// 读取一个输出采样，返回 Annex B 字节流。
unsafe fn read_sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, String> {
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|e| win_err("转换连续缓冲区失败", e))?;
    let mut ptr: *mut u8 = null_mut();
    let mut len: u32 = 0;
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut len)) }
        .map_err(|e| win_err("锁定输出缓冲区失败", e))?;
    let bytes = if ptr.is_null() || len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len as usize).to_vec() }
    };
    let unlock = unsafe { buffer.Unlock() };
    unlock.map_err(|e| win_err("解锁输出缓冲区失败", e))?;
    Ok(bytes)
}

/// 对一次 `METransformHaveOutput` 事件调用 `ProcessOutput`，取出一帧压缩/原始数据。
unsafe fn process_output_once(
    transform: &IMFTransform,
    provides_samples: bool,
    min_size: u32,
) -> Result<Option<Vec<u8>>, String> {
    use windows::Win32::Media::MediaFoundation::{
        MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MFT_OUTPUT_DATA_BUFFER,
    };
    let mut buffer = MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(None),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    };
    if !provides_samples {
        unsafe {
            let sample = MFCreateSample().map_err(|e| win_err("创建输出采样失败", e))?;
            let mem_buf = MFCreateMemoryBuffer(min_size.max(64 * 1024))
                .map_err(|e| win_err("创建输出缓冲区失败", e))?;
            sample
                .AddBuffer(&mem_buf)
                .map_err(|e| win_err("挂载输出缓冲区失败", e))?;
            buffer.pSample = ManuallyDrop::new(Some(sample));
        }
    }
    let mut status: u32 = 0;
    let result =
        unsafe { transform.ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut status) };
    // SAFETY: ManuallyDrop 字段由我们接管所有权并负责释放
    let sample = unsafe { ManuallyDrop::take(&mut buffer.pSample) };
    let events = unsafe { ManuallyDrop::take(&mut buffer.pEvents) };
    drop(events);
    match result {
        Ok(()) => {
            if let Some(s) = sample {
                let bytes = unsafe { read_sample_bytes(&s) }?;
                if bytes.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(bytes))
                }
            } else {
                Ok(None)
            }
        }
        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
            // 硬件 MFT 在首帧或分辨率变化后要求重新协商输出类型，再重试取输出
            let new_type = unsafe { transform.GetOutputAvailableType(0, 0) }
                .map_err(|e| win_err("查询新的视频输出类型失败", e))?;
            unsafe { transform.SetOutputType(0, &new_type, 0) }
                .map_err(|e| win_err("重新协商视频输出类型失败", e))?;
            // 流变化后当前输出采样作废，等待下一帧输入/输出事件再取数据
            Ok(None)
        }
        Err(e) => Err(win_err("读取 MFT 输出失败", e)),
    }
}

/// 取尽 MFT 已产出的采样：异步硬件 MFT 必须按 `HaveOutput` 事件驱动调用 `ProcessOutput`。
unsafe fn drain_output(
    transform: &IMFTransform,
    provides_samples: bool,
    min_size: u32,
    wait_ms: u64,
) -> Result<Vec<Vec<u8>>, String> {
    use std::time::{Duration, Instant};
    use windows::Win32::Media::MediaFoundation::{
        IMFMediaEventGenerator, METransformDrainComplete, METransformHaveOutput,
        METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_EVENT_FLAG_NO_WAIT,
    };
    let generator: Option<IMFMediaEventGenerator> = transform.cast().ok();
    let Some(generator) = generator else {
        // 同步 MFT：直接循环 ProcessOutput 到 NEED_MORE_INPUT
        let mut outputs = Vec::new();
        for _ in 0..16 {
            match unsafe { process_output_once(transform, provides_samples, min_size) } {
                Ok(Some(bytes)) => outputs.push(bytes),
                Ok(None) => break,
                Err(e) => {
                    if e.contains("0x800C0006") {
                        break;
                    }
                    return Err(e);
                }
            }
        }
        let _ = MF_E_TRANSFORM_NEED_MORE_INPUT;
        return Ok(outputs);
    };
    let mut outputs = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(wait_ms.max(1));
    loop {
        let event = match unsafe { generator.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(ev) => ev,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                if outputs.is_empty() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                break;
            }
            Err(_) => break,
        };
        let kind = unsafe { event.GetType() }.unwrap_or(0);
        if kind == METransformHaveOutput.0 as u32 {
            if let Some(bytes) =
                unsafe { process_output_once(transform, provides_samples, min_size) }?
            {
                outputs.push(bytes);
            }
        } else if kind == METransformNeedInput.0 as u32 {
            // 编码器已就绪等待下一帧输入；如果还没产出输出则直接结束本轮等待
            if !outputs.is_empty() {
                break;
            }
        } else if kind == METransformDrainComplete.0 as u32 {
            break;
        }
    }
    Ok(outputs)
}

/// RGB24 转 NV12（BT.601 limited range，2x2 块平均色度）。
fn rgb_to_nv12(
    rgb: &[u8],
    src_stride_px: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
) -> Vec<u8> {
    let mut out = vec![0u8; dst_width * dst_height * 3 / 2];
    let (y_plane, uv_plane) = out.split_at_mut(dst_width * dst_height);
    for y in 0..dst_height {
        let sy = y.min(src_height.saturating_sub(1));
        for x in 0..dst_width {
            let sx = x.min(src_stride_px.saturating_sub(1));
            let idx = (sy * src_stride_px + sx) * 3;
            let (r, g, b) = if idx + 2 < rgb.len() {
                (rgb[idx] as i32, rgb[idx + 1] as i32, rgb[idx + 2] as i32)
            } else {
                (0, 0, 0)
            };
            let luma = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[y * dst_width + x] = luma.clamp(0, 255) as u8;
        }
    }
    for cy in 0..dst_height / 2 {
        for cx in 0..dst_width / 2 {
            let mut sum_r = 0i32;
            let mut sum_g = 0i32;
            let mut sum_b = 0i32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let sy = (cy * 2 + dy).min(src_height.saturating_sub(1));
                    let sx = (cx * 2 + dx).min(src_stride_px.saturating_sub(1));
                    let idx = (sy * src_stride_px + sx) * 3;
                    if idx + 2 < rgb.len() {
                        sum_r += rgb[idx] as i32;
                        sum_g += rgb[idx + 1] as i32;
                        sum_b += rgb[idx + 2] as i32;
                    }
                }
            }
            let r = sum_r / 4;
            let g = sum_g / 4;
            let b = sum_b / 4;
            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            let uv_idx = (cy * (dst_width / 2) + cx) * 2;
            uv_plane[uv_idx] = u.clamp(0, 255) as u8;
            uv_plane[uv_idx + 1] = v.clamp(0, 255) as u8;
        }
    }
    out
}

/// NV12 转 RGB24（BT.601 limited range；支持带行填充的 stride）。
fn nv12_to_rgb(
    data: &[u8],
    width: usize,
    height: usize,
    y_stride: usize,
    uv_stride: usize,
) -> Vec<u8> {
    let mut out = vec![0u8; width * height * 3];
    let uv_base = y_stride.saturating_mul(height);
    for y in 0..height {
        for x in 0..width {
            let y_idx = y * y_stride + x;
            let uv_idx = uv_base + (y / 2) * uv_stride + (x / 2) * 2;
            let luma = if y_idx < data.len() {
                data[y_idx] as i32
            } else {
                16
            };
            let (u, v) = if uv_idx + 1 < data.len() {
                (data[uv_idx] as i32, data[uv_idx + 1] as i32)
            } else {
                (128, 128)
            };
            let c = luma - 16;
            let d = u - 128;
            let e = v - 128;
            let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
            let o = (y * width + x) * 3;
            out[o] = r;
            out[o + 1] = g;
            out[o + 2] = b;
        }
    }
    out
}

struct MfEncoder {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    codec: VideoCodec,
    width: u32,
    height: u32,
    frame_duration: i64,
    frame_index: i64,
    provides_samples: bool,
    output_size: u32,
    _com: ComGuard,
}

impl VideoEncoder for MfEncoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn description(&self) -> String {
        format!(
            "Windows Media Foundation 硬件编码器（{}）",
            self.codec.name()
        )
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        let api = self
            .codec_api
            .as_ref()
            .ok_or_else(|| "当前硬件编码器不支持动态调整码率".to_string())?;
        apply_runtime_bitrate(api, bitrate_kbps)
    }

    fn encode_rgb(
        &mut self,
        rgb: &[u8],
        width: u32,
        height: u32,
        ts_ms: u32,
        force_keyframe: bool,
    ) -> Result<Vec<u8>, String> {
        let nv12 = rgb_to_nv12(
            rgb,
            width as usize,
            height as usize,
            self.width as usize,
            self.height as usize,
        );
        let time = (i64::from(ts_ms) * 10_000).max(self.frame_index * self.frame_duration);
        let sample = unsafe { make_sample(&nv12, time, self.frame_duration) }?;
        if force_keyframe && let Some(api) = &self.codec_api {
            // 硬件 HEVC 编码器默认按 GOP 输出；切换显示器/缩放/首帧需要 IDR 时通过
            // CODECAPI_AVEncVideoForceKeyFrame 明确请求下一帧为关键帧。
            let _ = apply_force_keyframe(api);
        }
        let mut all: Vec<u8> = Vec::new();
        let mut pending_outputs = Vec::new();
        if let Err(_e) = unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            // 编码器输出尚未取尽时会返回 NOTACCEPTING：先取尽已有输出，再重试送入当前帧
            pending_outputs = unsafe {
                drain_output(&self.transform, self.provides_samples, self.output_size, 1)
            }?;
            if force_keyframe && let Some(api) = &self.codec_api {
                let _ = apply_force_keyframe(api);
            }
            unsafe { self.transform.ProcessInput(0, &sample, 0) }
                .map_err(|e| win_err("送入硬件编码器失败", e))?;
        }
        self.frame_index += 1;
        for out in pending_outputs {
            all.extend_from_slice(&out);
        }
        let outputs =
            unsafe { drain_output(&self.transform, self.provides_samples, self.output_size, 40) }?;
        for out in outputs {
            all.extend_from_slice(&out);
        }
        Ok(all)
    }
}

impl Drop for MfEncoder {
    fn drop(&mut self) {
        // 释放界面/Buffer，COM 接口随后自动 Release
        let _ = unsafe {
            self.transform.ProcessMessage(
                windows::Win32::Media::MediaFoundation::MFT_MESSAGE_COMMAND_FLUSH,
                0,
            )
        };
    }
}

struct MfDecoder {
    transform: IMFTransform,
    codec: VideoCodec,
    width: u32,
    height: u32,
    frame_duration: i64,
    frame_index: i64,
    provides_samples: bool,
    output_size: u32,
    y_stride: usize,
    uv_stride: usize,
    _com: ComGuard,
}

impl VideoDecoder for MfDecoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn description(&self) -> String {
        format!(
            "Windows Media Foundation 硬件解码器（{}）",
            self.codec.name()
        )
    }

    fn decode(
        &mut self,
        data: &[u8],
        width: u16,
        height: u16,
    ) -> Result<Option<DecodedRgb>, String> {
        if data.is_empty() {
            return Err("收到空的压缩视频帧".to_string());
        }
        if u32::from(width) != self.width || u32::from(height) != self.height {
            return Err(format!(
                "视频帧尺寸 {}x{} 与解码器 {}x{} 不一致",
                width, height, self.width, self.height
            ));
        }
        let time = self.frame_index * self.frame_duration;
        let sample = unsafe { make_sample(data, time, self.frame_duration) }?;
        if let Err(e) = unsafe { self.transform.ProcessInput(0, &sample, 0) } {
            let pending = unsafe {
                drain_output(&self.transform, self.provides_samples, self.output_size, 1)
            }?;
            if pending.is_empty() {
                return Err(win_err("送入硬件解码器失败", e));
            }
            unsafe { self.transform.ProcessInput(0, &sample, 0) }
                .map_err(|e| win_err("送入硬件解码器失败", e))?;
        }
        self.frame_index += 1;
        let outputs =
            unsafe { drain_output(&self.transform, self.provides_samples, self.output_size, 30) }?;
        let Some(last) = outputs.last() else {
            return Ok(None);
        };
        let need = self.y_stride.max(self.width as usize) * self.height as usize;
        if last.len() < need {
            return Err(format!("硬件解码输出长度不足: {} < {}", last.len(), need));
        }
        let rgb = nv12_to_rgb(
            last,
            self.width as usize,
            self.height as usize,
            self.y_stride,
            self.uv_stride,
        );
        Ok(Some(DecodedRgb {
            width: self.width,
            height: self.height,
            rgb,
            // 硬件 H.264/H.265 输出 NV12（4:2:0）
            chroma: VideoChroma::I420,
        }))
    }
}

impl Drop for MfDecoder {
    fn drop(&mut self) {
        let _ = unsafe {
            self.transform.ProcessMessage(
                windows::Win32::Media::MediaFoundation::MFT_MESSAGE_COMMAND_FLUSH,
                0,
            )
        };
    }
}

fn normalize_even(v: u32) -> u32 {
    (v & !1).max(2)
}

fn configure_encoder(
    transform: &IMFTransform,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
) -> Result<(), String> {
    let out_subtype = subtype_for(codec)?;
    let out_type = unsafe { new_media_type(out_subtype, width, height, fps) }?;
    unsafe { set_bitrate(&out_type, bitrate) }?;
    let in_type = unsafe { new_media_type(mf_video_format_nv12(), width, height, fps) }?;
    // 常见编码器要求先设置输出类型再设置输入类型；失败时再尝试相反顺序
    let first = unsafe {
        transform
            .SetOutputType(0, &out_type, 0)
            .and_then(|_| transform.SetInputType(0, &in_type, 0))
    };
    if first.is_ok() {
        return Ok(());
    }
    unsafe {
        transform
            .SetInputType(0, &in_type, 0)
            .and_then(|_| transform.SetOutputType(0, &out_type, 0))
    }
    .map_err(|e| win_err("配置硬件编码器媒体类型失败", e))
}

fn configure_decoder(
    transform: &IMFTransform,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<(), String> {
    let in_subtype = subtype_for(codec)?;
    let in_type = unsafe { new_media_type(in_subtype, width, height, fps) }?;
    let out_type = unsafe { new_media_type(mf_video_format_nv12(), width, height, fps) }?;
    // NV12 输出显式指定步长，部分硬件/同步解码器缺少该属性会拒绝输出类型
    if let Ok(attrs) = out_type.cast::<IMFAttributes>() {
        let _ = unsafe {
            attrs.SetUINT32(
                &windows::Win32::Media::MediaFoundation::MF_MT_DEFAULT_STRIDE,
                width,
            )
        };
    }
    let first = unsafe {
        transform
            .SetInputType(0, &in_type, 0)
            .and_then(|_| transform.SetOutputType(0, &out_type, 0))
    };
    if first.is_ok() {
        return Ok(());
    }
    unsafe {
        transform
            .SetOutputType(0, &out_type, 0)
            .and_then(|_| transform.SetInputType(0, &in_type, 0))
    }
    .map_err(|e| win_err("配置硬件解码器媒体类型失败", e))
}

pub fn create_hardware_encoder(
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<Box<dyn VideoEncoder>, String> {
    ensure_mf()?;
    let com = ComGuard::init();
    let subtype = subtype_for(codec)?;
    let enc_w = normalize_even(width);
    let enc_h = normalize_even(height);
    let fps = fps.clamp(1, 120);
    let bitrate = bitrate_kbps.clamp(200, 200_000).saturating_mul(1000);
    let activates = unsafe {
        enum_hardware_mfts(
            windows::Win32::Media::MediaFoundation::MFT_CATEGORY_VIDEO_ENCODER,
            mf_video_format_nv12(),
            subtype,
        )
    }?;
    let mut last_err = "未找到可用的硬件视频编码器".to_string();
    for activate in activates {
        let transform = match unsafe { activate_transform(&activate) } {
            Ok(t) => t,
            Err(e) => {
                last_err = e;
                continue;
            }
        };
        if let Err(e) = configure_encoder(&transform, codec, enc_w, enc_h, fps, bitrate) {
            last_err = e;
            continue;
        }
        let info = match unsafe { transform.GetOutputStreamInfo(0) } {
            Ok(i) => i,
            Err(e) => {
                last_err = win_err("查询编码器输出信息失败", e);
                continue;
            }
        };
        let provides = info.dwFlags
            & windows::Win32::Media::MediaFoundation::MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
            != 0;
        // 初始码率已写入输出媒体类型；有 ICodecAPI 时同步设置一次平均码率，供后续运行时调整沿用
        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        if let Some(api) = &codec_api {
            let _ = apply_runtime_bitrate(api, bitrate / 1000);
            apply_low_latency(api);
        }
        start_streaming(&transform);
        return Ok(Box::new(MfEncoder {
            transform,
            codec_api,
            codec,
            width: enc_w,
            height: enc_h,
            frame_duration: 10_000_000 / i64::from(fps),
            frame_index: 0,
            provides_samples: provides,
            output_size: info.cbSize.max(enc_w * enc_h),
            _com: com,
        }));
    }
    Err(last_err)
}

pub fn create_hardware_decoder(
    codec: VideoCodec,
    width: u16,
    height: u16,
) -> Result<Box<dyn VideoDecoder>, String> {
    ensure_mf()?;
    let com = ComGuard::init();
    let subtype = subtype_for(codec)?;
    let dec_w = normalize_even(u32::from(width));
    let dec_h = normalize_even(u32::from(height));
    let activates = unsafe {
        enum_hardware_mfts(
            windows::Win32::Media::MediaFoundation::MFT_CATEGORY_VIDEO_DECODER,
            subtype,
            mf_video_format_nv12(),
        )
    }?;
    let mut last_err = "未找到可用的硬件视频解码器".to_string();
    for activate in activates {
        let transform = match unsafe { activate_transform(&activate) } {
            Ok(t) => t,
            Err(e) => {
                last_err = e;
                continue;
            }
        };
        if let Err(e) = configure_decoder(&transform, codec, dec_w, dec_h, 30) {
            last_err = e;
            continue;
        }
        let info = match unsafe { transform.GetOutputStreamInfo(0) } {
            Ok(i) => i,
            Err(e) => {
                last_err = win_err("查询解码器输出信息失败", e);
                continue;
            }
        };
        let provides = info.dwFlags
            & windows::Win32::Media::MediaFoundation::MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
            != 0;
        // 尝试读取输出媒体类型的实际步长（部分硬件解码器会对齐行宽）
        let (out_w, out_h, stride) = unsafe {
            match transform.GetOutputCurrentType(0) {
                Ok(ty) => {
                    let attrs: Result<IMFAttributes, _> = ty.cast();
                    let (mut w, mut h) = (dec_w, dec_h);
                    let mut stride = dec_w as i32;
                    if let Ok(attrs) = attrs {
                        if let Ok(size) = attrs
                            .GetUINT64(&windows::Win32::Media::MediaFoundation::MF_MT_FRAME_SIZE)
                        {
                            w = (size >> 32) as u32;
                            h = (size & 0xffff_ffff) as u32;
                        }
                        if let Ok(s) = attrs.GetUINT32(
                            &windows::Win32::Media::MediaFoundation::MF_MT_DEFAULT_STRIDE,
                        ) {
                            let signed = s as i32;
                            if signed != 0 {
                                stride = signed.abs();
                            }
                        }
                    }
                    (w.max(2), h.max(2), stride.max(dec_w as i32) as usize)
                }
                Err(_) => (dec_w, dec_h, dec_w as usize),
            }
        };
        let uv_stride = (stride + 1) & !1;
        start_streaming(&transform);
        return Ok(Box::new(MfDecoder {
            transform,
            codec,
            width: out_w,
            height: out_h,
            frame_duration: 10_000_000 / 30,
            frame_index: 0,
            provides_samples: provides,
            output_size: info.cbSize.max(out_w * out_h),
            y_stride: stride,
            uv_stride,
            _com: com,
        }));
    }
    Err(last_err)
}

/// 探测硬件解码器：实际创建并配置一次（1280x720），避免仅枚举到但驱动不可用。
pub fn supported_hardware_decode_codecs() -> Vec<VideoCodec> {
    static CACHE: OnceLock<Vec<VideoCodec>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut out = Vec::new();
            for codec in [VideoCodec::H264, VideoCodec::Hevc] {
                if create_hardware_decoder(codec, 1280, 720).is_ok() {
                    out.push(codec);
                }
            }
            out
        })
        .clone()
}

/// 探测硬件编码器：实际创建并配置一次（1280x720@30，4 Mbps）。
pub fn supported_hardware_encode_codecs() -> Vec<VideoCodec> {
    static CACHE: OnceLock<Vec<VideoCodec>> = OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut out = Vec::new();
            for codec in [VideoCodec::H264, VideoCodec::Hevc] {
                if create_hardware_encoder(codec, 1280, 720, 30, 4000).is_ok() {
                    out.push(codec);
                }
            }
            out
        })
        .clone()
}

/// 测试辅助：NV12 与 RGB 转换往返（供单测使用）。
#[cfg(test)]
pub(crate) fn rgb_nv12_rgb_roundtrip(rgb: &[u8], width: usize, height: usize) -> Vec<u8> {
    let nv12 = rgb_to_nv12(rgb, width, height, width, height);
    nv12_to_rgb(&nv12, width, height, width, width)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_与_rgb_转换保持主要颜色() {
        let (w, h) = (16usize, 8usize);
        let mut rgb = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                if x < w / 2 {
                    rgb.extend_from_slice(&[220, 40, 40]);
                } else if y < h / 2 {
                    rgb.extend_from_slice(&[40, 200, 40]);
                } else {
                    rgb.extend_from_slice(&[40, 40, 210]);
                }
            }
        }
        let out = rgb_nv12_rgb_roundtrip(&rgb, w, h);
        assert_eq!(out.len(), rgb.len());
        let diff: u32 = rgb
            .iter()
            .zip(out.iter())
            .map(|(a, b)| (*a as i32 - *b as i32).unsigned_abs())
            .sum();
        let avg = diff / rgb.len() as u32;
        assert!(avg < 45, "NV12 往返平均色差过大: {avg}");
    }

    /// 扫描 Annex B 字节流中的 HEVC NAL 单元类型。
    fn hevc_nal_types(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 3 <= data.len() {
            let sc3 = data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1;
            let sc4 = i + 4 <= data.len()
                && data[i] == 0
                && data[i + 1] == 0
                && data[i + 2] == 0
                && data[i + 3] == 1;
            if sc4 {
                i += 4;
            } else if sc3 {
                i += 3;
            } else {
                i += 1;
                continue;
            }
            if i + 1 < data.len() {
                out.push((data[i] >> 1) & 0x3f);
            }
        }
        out
    }

    /// HEVC 关键帧 NAL 类型：BLA_W_LP(16)..=CRA_NUT(21)。
    fn hevc_contains_keyframe(data: &[u8]) -> bool {
        hevc_nal_types(data)
            .into_iter()
            .any(|nal_type| (16..=21).contains(&nal_type))
    }

    #[test]
    fn hevc硬件编码器支持强制关键帧() {
        let Ok(mut enc) = create_hardware_encoder(VideoCodec::Hevc, 320, 240, 30, 800) else {
            return;
        };
        let mut rgb = vec![0u8; 320 * 240 * 3];
        for y in 0..240 {
            for x in 0..320 {
                let i = (y * 320 + x) * 3;
                rgb[i] = (x * 255 / 319) as u8;
                rgb[i + 1] = (y * 255 / 239) as u8;
                rgb[i + 2] = 128;
            }
        }
        let mut first = None;
        for frame in 0..12u32 {
            let packet = enc
                .encode_rgb(&rgb, 320, 240, frame * 33, true)
                .expect("HEVC 硬件编码调用应成功");
            if !packet.is_empty() {
                first = Some((frame, packet));
                break;
            }
        }
        let (first_frame, packet) = first.expect("HEVC 硬件编码器应能产出首个输出");
        assert!(
            hevc_contains_keyframe(&packet),
            "首帧强制关键帧后首个输出应包含 HEVC 关键帧 NAL（第 {first_frame} 次输入，NAL 类型 {:?}）",
            hevc_nal_types(&packet)
        );

        // 继续送普通帧后再次强制关键帧，输出中应出现新的关键帧 NAL
        let mut keyframe_after_force = false;
        let mut last_types = Vec::new();
        for frame in 12..24u32 {
            let force = frame == 18;
            let packet = enc
                .encode_rgb(&rgb, 320, 240, frame * 33, force)
                .expect("HEVC 硬件编码调用应成功");
            let types = hevc_nal_types(&packet);
            if force || frame > 18 && !keyframe_after_force {
                last_types = types;
            }
            if frame >= 18 && hevc_contains_keyframe(&packet) {
                keyframe_after_force = true;
                break;
            }
        }
        assert!(
            keyframe_after_force,
            "强制关键帧后应产出 HEVC 关键帧 NAL，最近 NAL 类型 {:?}",
            last_types
        );
    }

    #[test]
    fn 硬件编解码探测与合成帧编解码可在无设备时优雅回退() {
        let codecs = supported_hardware_encode_codecs();
        let decoders = supported_hardware_decode_codecs();
        // 无硬件时两个列表都可以为空，不得 panic；有硬件时尽量验证一次真实编解码往返
        if let (Ok(mut enc), Ok(mut dec)) = (
            create_hardware_encoder(VideoCodec::H264, 160, 120, 15, 800),
            create_hardware_decoder(VideoCodec::H264, 160, 120),
        ) {
            let mut rgb = vec![0u8; 160 * 120 * 3];
            for y in 0..120 {
                for x in 0..160 {
                    let i = (y * 160 + x) * 3;
                    rgb[i] = (x * 255 / 159) as u8;
                    rgb[i + 1] = (y * 255 / 119) as u8;
                    rgb[i + 2] = 128;
                }
            }
            let mut decoded = None;
            for frame in 0..12u32 {
                if let Ok(packet) = enc.encode_rgb(&rgb, 160, 120, frame * 66, frame == 0)
                    && !packet.is_empty()
                    && let Ok(Some(frame)) = dec.decode(&packet, 160, 120)
                {
                    decoded = Some(frame);
                    break;
                }
            }
            let frame = decoded.expect("硬件编码器与解码器均可用时，应能完成一次往返解码");
            assert_eq!(frame.width, 160);
            assert_eq!(frame.height, 120);
            assert_eq!(frame.rgb.len(), 160 * 120 * 3);
        }
        for codec in &codecs {
            if decoders.contains(codec) {
                assert!(create_hardware_encoder(*codec, 640, 480, 30, 2000).is_ok());
                assert!(create_hardware_decoder(*codec, 640, 480).is_ok());
            }
        }
    }
}
