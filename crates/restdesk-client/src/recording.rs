//! 主控端会话录制：复用 [`restdesk_recording`] 的 MJPEG AVI 写入器与会话级录制开关。
//!
//! 主控端录制远端画面时使用 `outgoing_` 文件名前缀；被控端自动录制传入会话的
//! `incoming_` 录制同样复用该 crate，避免两处重复实现录制逻辑。

pub use restdesk_recording::{
    AviError, AviSummary, MjpegAviWriter, RECORDING_EXTENSION, RecorderSwitch, RecordingDirection,
    RecordingSummary, recording_file_name, recording_file_name_for,
};
