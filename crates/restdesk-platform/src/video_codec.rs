//! 视频编解码公共抽象：优先硬件 H.264/H.265，不支持或失败时回退 JPEG。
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
}

impl VideoCodec {
    /// 协议编码值。
    pub fn code(self) -> u8 {
        match self {
            Self::Jpeg => 0,
            Self::H264 => 1,
            Self::Hevc => 2,
        }
    }

    /// 从协议字节解析，未知值返回 `None`。
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Jpeg),
            1 => Some(Self::H264),
            2 => Some(Self::Hevc),
            _ => None,
        }
    }

    /// 人类可读名称。
    pub fn name(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG",
            Self::H264 => "H.264",
            Self::Hevc => "H.265",
        }
    }
}

/// 硬件解码得到的一帧 RGB 图像（width * height * 3）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedRgb {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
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

/// 参照 RustDesk `calc_bitrate`：基准码率乘以 QoS 比例，并为低码率 H.264 留出更高倍率。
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

/// 视频编码器：输入 RGB24 帧，输出带 Annex B 起始码的压缩码流。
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

/// 创建指定格式的硬件编码器。平台不支持或驱动不可用时返回中文错误。
pub fn create_hardware_encoder(
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
) -> Result<Box<dyn VideoEncoder>, String> {
    #[cfg(windows)]
    {
        crate::windows_video::create_hardware_encoder(codec, width, height, fps, bitrate_kbps)
    }
    #[cfg(not(windows))]
    {
        let _ = (codec, width, height, fps, bitrate_kbps);
        Err("当前平台暂不支持硬件视频编码".to_string())
    }
}

/// 创建指定格式的硬件解码器。平台不支持或驱动不可用时返回中文错误。
pub fn create_hardware_decoder(
    codec: VideoCodec,
    width: u16,
    height: u16,
) -> Result<Box<dyn VideoDecoder>, String> {
    #[cfg(windows)]
    {
        crate::windows_video::create_hardware_decoder(codec, width, height)
    }
    #[cfg(not(windows))]
    {
        let _ = (codec, width, height);
        Err("当前平台暂不支持硬件视频解码".to_string())
    }
}

/// 探测当前机器可用的硬件解码格式（不含 JPEG），结果在本进程内缓存。
pub fn supported_hardware_decode_codecs() -> Vec<VideoCodec> {
    #[cfg(windows)]
    {
        crate::windows_video::supported_hardware_decode_codecs()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// 探测当前机器可用的硬件编码格式（不含 JPEG），结果在本进程内缓存。
pub fn supported_hardware_encode_codecs() -> Vec<VideoCodec> {
    #[cfg(windows)]
    {
        crate::windows_video::supported_hardware_encode_codecs()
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
        // 高码率区间倍率逐渐回落到 1 附近
        let best = hardware_bitrate_kbps(1920, 1080, 1.5, true);
        assert!(best > 4000 && best < 6219);
        // 拥塞降比例后目标码率应明显下降
        assert!(hardware_bitrate_kbps(1920, 1080, 0.2, true) < best);
    }

    #[test]
    fn 硬件编码器支持运行时调整码率() {
        // 无硬件 MFT 的环境跳过；有硬件时应能通过 ICodecAPI 修改平均码率
        if let Ok(mut enc) = create_hardware_encoder(VideoCodec::H264, 640, 480, 30, 800) {
            enc.set_bitrate(1500)
                .expect("硬件 H.264 编码器应支持运行时调整码率");
            enc.set_bitrate(600)
                .expect("硬件 H.264 编码器应支持多次调整码率");
        }
    }
}
