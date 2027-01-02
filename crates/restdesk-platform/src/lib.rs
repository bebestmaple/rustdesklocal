//! RustDeskLocal 平台能力抽象 crate。
//!
//! 通过 trait 把操作系统相关能力与业务逻辑解耦：
//! - [`screen`]：屏幕采集（Windows 优先 DXGI 桌面复制，失败回退 GDI `BitBlt`）
//! - [`input`]：键鼠输入注入（Windows 使用 `SendInput`）
//! - [`clipboard`]：剪贴板文本与文件列表读写（Windows 使用 `CF_UNICODETEXT` / `CF_HDROP`）
//! - [`privacy`]：隐私屏遮罩（Windows 使用置顶穿透分层窗口 + `WDA_EXCLUDEFROMCAPTURE`）
//! - [`audio`]：远程音频采集/播放抽象、重采样与声道转换（Windows 使用 CPAL/WASAPI）
//! - [`keymap`]：平台无关键码到 Windows 虚拟键码的映射
//! - [`system`]：主机名、DPI 感知等系统辅助
//!
//! 非 Windows 平台提供占位实现（返回“不支持”错误或测试替身），
//! 以便代码在其它系统上也能编译、测试核心逻辑。

pub mod audio;
pub mod audio_codec;
pub mod audio_resampler;
pub mod camera;
pub mod clipboard;
pub mod cursor;
pub mod input;
pub mod keymap;
pub mod privacy;
pub mod screen;
pub mod system;
pub mod terminal;
#[cfg(windows)]
pub mod terminal_helper;
pub mod video_codec;
pub mod virtual_display;
pub mod wallpaper;
pub mod whiteboard;
pub mod window;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_audio;
#[cfg(windows)]
mod windows_camera;
#[cfg(windows)]
mod windows_cursor;
#[cfg(windows)]
mod windows_dxgi;
#[cfg(windows)]
mod windows_mag;
#[cfg(windows)]
mod windows_software_video;
#[cfg(windows)]
mod windows_video;

pub use video_codec::{
    DecodedRgb, VideoChroma, VideoCodec, VideoDecoder, VideoEncoder, base_bitrate_kbps,
    codec_bitrate_kbps, create_video_decoder, create_video_encoder, hardware_bitrate_kbps,
    software_bitrate_kbps, supported_video_decode_codecs, supported_video_encode_codecs,
};

use std::fmt;

pub use audio::{
    AudioCapture, AudioFormatInfo, AudioSink, MemoryAudioSink, SyntheticAudioCapture,
    create_audio_capture_for, create_default_audio_input_capture, create_default_audio_sink,
    create_system_audio_capture, is_supported_audio_channels, list_audio_input_devices, rechannel,
    select_opus_sample_rate,
};
pub use audio_codec::{
    AudioEncoder, AudioPlayback, AudioPlayer, MAX_AUDIO_ZERO_COUNT, VoiceCaptureHandle,
};
pub use audio_resampler::{
    AudioResampler, AudioResamplerConfig, AudioResamplerError, FixedFrameAudioResampler,
};
pub use camera::{CameraInfo, create_camera_source, list_cameras};
pub use clipboard::{ClipboardAccess, MemoryClipboard, create_clipboard, rgba_to_png};
pub use cursor::{CursorShape, CursorSnapshot, MAX_CURSOR_DIMENSION, capture_cursor};
pub use input::{InputSink, NullInputSink, RecordingInputSink, create_input_sink};
pub use privacy::{
    PrivacyOptions, PrivacyReport, PrivacyShield, create_privacy_shield, list_privacy_modes,
};
pub use screen::{
    CompositeScreenSource, ScreenCaptureOptions, ScreenFrame, ScreenSource, SyntheticScreenSource,
    bgra_rows_to_rgb, create_screen_source, create_screen_source_for,
    create_screen_source_for_with_options, create_screen_source_with_options, list_displays,
};
pub use terminal::{
    TerminalManager, acquire_terminal_service, finish_terminal_service, release_terminal_service,
};
pub use wallpaper::{
    is_desktop_wallpaper_removed, remove_desktop_wallpaper, restore_desktop_wallpaper,
    support_remove_wallpaper,
};
pub use whiteboard::{
    WhiteboardCursor, WhiteboardEvent, WhiteboardHandle, WhiteboardSink, argb_to_rgba,
    create_whiteboard,
};
pub use window::is_main_window_open;

/// 返回当前前台窗口矩形中心点（虚拟桌面坐标，用于跟随远端窗口焦点切换显示器）。
#[cfg(windows)]
pub use windows::focused_window_center;
/// 非 Windows 平台不支持前台窗口跟踪。
#[cfg(not(windows))]
pub fn focused_window_center() -> Option<(i32, i32)> {
    None
}

/// 平台能力错误。
#[derive(Debug)]
pub enum PlatformError {
    /// 当前平台不支持该能力
    Unsupported(&'static str),
    /// 没有可用的显示输出
    NoDisplay,
    /// 系统 API 调用失败
    Api(String),
    /// IO 错误
    Io(std::io::Error),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "当前平台不支持: {what}"),
            Self::NoDisplay => write!(f, "未检测到可用的显示输出"),
            Self::Api(msg) => write!(f, "系统调用失败: {msg}"),
            Self::Io(e) => write!(f, "IO 错误: {e}"),
        }
    }
}

impl std::error::Error for PlatformError {}

impl From<std::io::Error> for PlatformError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
