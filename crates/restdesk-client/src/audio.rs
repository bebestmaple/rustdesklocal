//! 主控端远程音频播放：复用 `restdesk-platform::audio_codec` 中的 Opus 解码与输出设备播放实现。
//!
//! 主控端收到被控端下发的 `AudioFormat` / `AudioFrame` 后交给 [`AudioPlayer`] 播放；
//! 语音通话接收远端麦克风音频时也复用同一播放器。

pub use restdesk_platform::audio_codec::{AudioPlayback, AudioPlayer};
