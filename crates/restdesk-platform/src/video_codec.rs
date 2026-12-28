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
