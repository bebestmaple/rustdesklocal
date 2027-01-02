//! 视频编解码公共抽象：硬件 H.264/H.265 优先，软件 VP8/VP9/AV1 作为多格式与回退路径，
//! 全部不可用时回退 JPEG。
//!
//! 平台层只负责编码/解码与能力探测，协议协商与回退策略由主控端/被控端决定。

/// 视频帧编码格式（与协议 `VideoFrame` 负载中的 codec 字节保持一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VideoCodec {
    /// 软件 JPEG（兜底，所有平台可用）
    #[default]
    Jpeg,
    /// H.264 / AVC
    H264,
    /// H.265 / HEVC
    Hevc,
    /// VP8（libvpx 软件编解码）
    Vp8,
    /// VP9（libvpx 软件编解码）
    Vp9,
    /// AV1（libaom 软件编解码）
    Av1,
}

impl VideoCodec {
    /// 协议编码值。
    pub fn code(self) -> u8 {
        match self {
            Self::Jpeg => 0,
            Self::H264 => 1,
            Self::Hevc => 2,
            Self::Vp8 => 3,
            Self::Vp9 => 4,
            Self::Av1 => 5,
        }
    }

    /// 从协议字节解析，未知值返回 `None`。
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Jpeg),
            1 => Some(Self::H264),
            2 => Some(Self::Hevc),
            3 => Some(Self::Vp8),
            4 => Some(Self::Vp9),
            5 => Some(Self::Av1),
            _ => None,
        }
    }

    /// 人类可读名称。
    pub fn name(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::H264 => "H.264",
            Self::Hevc => "H.265",
            Self::Vp8 => "VP8",
            Self::Vp9 => "VP9",
            Self::Av1 => "AV1",
        }
    }

    /// 是否使用 libvpx/libaom 软件编解码路径。
    pub fn is_software_video(self) -> bool {
        matches!(self, Self::Vp8 | Self::Vp9 | Self::Av1)
    }

    /// 是否支持 4:4:4 真彩色编码（与 RustDesk 一致：仅 VP9、AV1 软件编码器）。
    pub fn supports_i444(self) -> bool {
        matches!(self, Self::Vp9 | Self::Av1)
    }
}

/// 解码帧色度采样方式（用于 RustDesk 真彩色 4:4:4 状态显示与解码路径选择）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VideoChroma {
    /// 4:2:0
    #[default]
    I420,
    /// 4:4:4（RustDesk `i444` 真彩色）
    I444,
}

/// 解码得到的一帧 RGB 图像（width * height * 3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedRgb {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    /// 压缩帧的色度采样方式（JPEG/硬件解码按 4:2:0 处理）
    pub chroma: VideoChroma,
}

/// RustDesk 的分辨率基准码率预设（kbps），按像素数就近插值。
pub fn base_bitrate_kbps(width: u32, height: u32) -> u32 {
    const RESOLUTION_PRESETS: &[(u32, u32, u32)] = &[
        (640, 480, 400),
        (800, 600, 500),
        (1024, 768, 800),
        (1280, 720, 1000),
        (1366, 768, 1100),
        (1440, 900, 1300),
        (1600, 900, 1500),
        (1920, 1080, 2073),
        (2048, 1080, 2200),
        (2560, 1440, 3000),
        (3440, 1440, 4000),
        (3840, 2160, 5000),
        (7680, 4320, 12000),
    ];
    let pixels = width.max(1) * height.max(1);
    let (preset_pixels, preset_bitrate) = RESOLUTION_PRESETS
        .iter()
        .map(|(w, h, bitrate)| (w * h, *bitrate))
        .min_by_key(|(preset_pixels, _)| preset_pixels.abs_diff(pixels))
        .unwrap_or((1920 * 1080, 2073));
    let bitrate = (preset_bitrate as f32 * (pixels as f32 / preset_pixels as f32)).round() as u32;
    bitrate.max(1)
}

/// 参照 RustDesk `calc_bitrate`：基准码率乘以 QoS 比例，并为低码率 H.264/H.265 留出倍率。
pub fn hardware_bitrate_kbps(width: u32, height: u32, ratio: f32, h264: bool) -> u32 {
    let baseline = base_bitrate_kbps(width, height) as f32 * ratio.max(0.01);
    let factor = if baseline > 2000.0 {
        let extra = if h264 { 1.0 } else { 0.5 };
        1.0 + extra / (1.0 + (baseline - 2000.0) * 0.001)
    } else if h264 {
        2.0
    } else {
        1.5
    };
    (baseline * factor).round().clamp(1.0, 200_000.0) as u32
}

/// 软件编码器码率：与 RustDesk `VpxEncoder/AomEncoder::bitrate` 一致，直接为
/// `base_bitrate × QoS 比例`，不叠加 H.264/H.265 硬件倍率。
pub fn software_bitrate_kbps(width: u32, height: u32, ratio: f32) -> u32 {
    (base_bitrate_kbps(width, height) as f32 * ratio.max(0.01))
        .round()
        .clamp(1.0, 200_000.0) as u32
}

/// 按编码格式返回目标码率（JPEG 不使用该接口，兜底返回基准码率）。
pub fn codec_bitrate_kbps(codec: VideoCodec, width: u32, height: u32, ratio: f32) -> u32 {
    match codec {
        VideoCodec::H264 => hardware_bitrate_kbps(width, height, ratio, true),
        VideoCodec::Hevc => hardware_bitrate_kbps(width, height, ratio, false),
        VideoCodec::Vp8 | VideoCodec::Vp9 | VideoCodec::Av1 => {
            software_bitrate_kbps(width, height, ratio)
        }
        VideoCodec::Jpeg => base_bitrate_kbps(width, height),
    }
}

/// 视频编码器：输入 RGB24 帧，输出压缩码流
/// （H.264/H.265 为 Annex B；VP8/VP9/AV1 为原始帧/OBU 数据）。
pub trait VideoEncoder {
    fn codec(&self) -> VideoCodec;
    /// 编码器名称/实现描述（用于日志与状态展示）。
    fn description(&self) -> String;
    /// 编码一帧 RGB24；`force_keyframe` 在切换显示器后请求关键帧。
    /// 返回空 `Vec` 表示编码器暂未吐出输出（例如首帧缓冲），不算错误。
    fn encode_rgb(
        &mut self,
        rgb: &[u8],
        width: u32,
        height: u32,
        ts_ms: u32,
        force_keyframe: bool,
    ) -> Result<Vec<u8>, String>;
    /// 运行时调整目标码率（kbps）；默认实现适用于忽略码率调整的编码器。
    fn set_bitrate(&mut self, _bitrate_kbps: u32) -> Result<(), String> {
        Ok(())
    }
}

/// 视频解码器：输入压缩帧，按需输出 RGB24 帧。
pub trait VideoDecoder {
    fn codec(&self) -> VideoCodec;
    fn description(&self) -> String;
    /// 送入一帧压缩数据；解码器可能需要多帧输入才输出一帧时返回 `Ok(None)`。
    fn decode(
        &mut self,
        data: &[u8],
        width: u16,
        height: u16,
    ) -> Result<Option<DecodedRgb>, String>;
}

/// 创建指定格式的视频编码器：H.264/H.265 走 Windows Media Foundation 硬件编码，
/// VP8/VP9/AV1 走 libvpx/libaom 软件编码。`prefer_i444` 对应 RustDesk `use_i444`：
/// 仅 VP9/AV1 软件编码器支持 4:4:4 真彩色，其余格式忽略该选项。不可用时返回中文错误。
pub fn create_video_encoder(
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    prefer_i444: bool,
) -> Result<Box<dyn VideoEncoder>, String> {
    #[cfg(windows)]
    {
        if codec.is_software_video() {
            crate::windows_software_video::create_software_encoder(
                codec,
                width,
                height,
                fps,
                bitrate_kbps,
                prefer_i444,
            )
        } else {
            let _ = prefer_i444;
            crate::windows_video::create_hardware_encoder(codec, width, height, fps, bitrate_kbps)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (codec, width, height, fps, bitrate_kbps, prefer_i444);
        Err("当前平台暂不支持视频编码".to_string())
    }
}

/// 创建指定格式的视频解码器：H.264/H.265 走硬件解码，VP8/VP9/AV1 走软件解码。
pub fn create_video_decoder(
    codec: VideoCodec,
    width: u16,
    height: u16,
) -> Result<Box<dyn VideoDecoder>, String> {
    #[cfg(windows)]
    {
        if codec.is_software_video() {
            crate::windows_software_video::create_software_decoder(codec, width, height)
        } else {
            crate::windows_video::create_hardware_decoder(codec, width, height)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (codec, width, height);
        Err("当前平台暂不支持视频解码".to_string())
    }
}

/// 探测当前机器可用的视频解码格式（不含 JPEG），结果在本进程内缓存。
///
/// 顺序与 RustDesk 自动偏好一致：硬件 H.264/H.265 可用时在前，随后是软件
/// AV1、VP9、VP8。
pub fn supported_video_decode_codecs() -> Vec<VideoCodec> {
    #[cfg(windows)]
    {
        let mut codecs = crate::windows_video::supported_hardware_decode_codecs();
        for codec in crate::windows_software_video::supported_software_codecs() {
            if !codecs.contains(&codec) {
                codecs.push(codec);
            }
        }
        codecs
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// 探测当前机器可用的视频编码格式（不含 JPEG），结果在本进程内缓存。
///
/// 顺序与 RustDesk 自动偏好一致：硬件 H.264/H.265 可用时在前，随后是软件
/// AV1、VP9、VP8。
pub fn supported_video_encode_codecs() -> Vec<VideoCodec> {
    #[cfg(windows)]
    {
        let mut codecs = crate::windows_video::supported_hardware_encode_codecs();
        for codec in crate::windows_software_video::supported_software_codecs() {
            if !codecs.contains(&codec) {
                codecs.push(codec);
            }
        }
        codecs
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 基准码率按分辨率预设与画质比例映射() {
        assert_eq!(base_bitrate_kbps(640, 480), 400);
        assert_eq!(base_bitrate_kbps(1280, 720), 1000);
        assert_eq!(base_bitrate_kbps(1920, 1080), 2073);
        assert_eq!(base_bitrate_kbps(3840, 2160), 5000);
        // 1080p 均衡比例 0.67：1389 < 2000，H.264 倍率 2、H.265 倍率 1.5
        assert_eq!(hardware_bitrate_kbps(1920, 1080, 0.67, true), 2778);
        assert_eq!(hardware_bitrate_kbps(1920, 1080, 0.67, false), 2083);
        // 软件编码器与 RustDesk Vpx/Aom 一致，直接按基准码率乘比例
        assert_eq!(software_bitrate_kbps(1920, 1080, 0.67), 1389);
        assert_eq!(codec_bitrate_kbps(VideoCodec::Vp8, 1920, 1080, 0.67), 1389);
        assert_eq!(codec_bitrate_kbps(VideoCodec::Vp9, 1920, 1080, 0.67), 1389);
        assert_eq!(codec_bitrate_kbps(VideoCodec::Av1, 1920, 1080, 0.67), 1389);
        assert_eq!(codec_bitrate_kbps(VideoCodec::H264, 1920, 1080, 0.67), 2778);
        assert_eq!(codec_bitrate_kbps(VideoCodec::Hevc, 1920, 1080, 0.67), 2083);
        // 高码率区间倍率逐渐回落到 1 附近
        let best = hardware_bitrate_kbps(1920, 1080, 1.5, true);
        assert!(best > 4000 && best < 6219);
        // 拥塞降比例后目标码率应明显下降
        assert!(hardware_bitrate_kbps(1920, 1080, 0.2, true) < best);
        assert!(software_bitrate_kbps(1920, 1080, 0.2) < software_bitrate_kbps(1920, 1080, 1.5));
    }

    #[test]
    fn 视频编码格式编号与名称保持稳定() {
        for (codec, code, name) in [
            (VideoCodec::Jpeg, 0, "JPEG"),
            (VideoCodec::H264, 1, "H.264"),
            (VideoCodec::Hevc, 2, "H.265"),
            (VideoCodec::Vp8, 3, "VP8"),
            (VideoCodec::Vp9, 4, "VP9"),
            (VideoCodec::Av1, 5, "AV1"),
        ] {
            assert_eq!(codec.code(), code);
            assert_eq!(VideoCodec::from_code(code), Some(codec));
            assert_eq!(codec.name(), name);
        }
        assert_eq!(VideoCodec::from_code(6), None);
        assert!(VideoCodec::Vp8.is_software_video());
        assert!(VideoCodec::Vp9.is_software_video());
        assert!(VideoCodec::Av1.is_software_video());
        assert!(!VideoCodec::H264.is_software_video());
        assert!(!VideoCodec::Jpeg.is_software_video());
        assert!(VideoCodec::Vp9.supports_i444());
        assert!(VideoCodec::Av1.supports_i444());
        assert!(!VideoCodec::Vp8.supports_i444());
        assert!(!VideoCodec::H264.supports_i444());
    }

    #[test]
    fn 硬件编码器支持运行时调整码率() {
        // 无硬件 MFT 的环境跳过；有硬件时应能通过 ICodecAPI 修改平均码率
        if let Ok(mut enc) = create_video_encoder(VideoCodec::H264, 640, 480, 30, 800, false) {
            enc.set_bitrate(1500)
                .expect("硬件 H.264 编码器应支持运行时调整码率");
            enc.set_bitrate(600)
                .expect("硬件 H.264 编码器应支持多次调整码率");
        }
    }

    #[test]
    fn 软件视频格式始终出现在能力列表且顺序贴近rustdesk() {
        let encode = supported_video_encode_codecs();
        let decode = supported_video_decode_codecs();
        for codec in [VideoCodec::Av1, VideoCodec::Vp9, VideoCodec::Vp8] {
            assert!(encode.contains(&codec), "编码能力缺少 {}", codec.name());
            assert!(decode.contains(&codec), "解码能力缺少 {}", codec.name());
        }
        // 软件格式相对顺序为 AV1 > VP9 > VP8
        let av1 = encode.iter().position(|c| *c == VideoCodec::Av1).unwrap();
        let vp9 = encode.iter().position(|c| *c == VideoCodec::Vp9).unwrap();
        let vp8 = encode.iter().position(|c| *c == VideoCodec::Vp8).unwrap();
        assert!(av1 < vp9 && vp9 < vp8);
    }
}
