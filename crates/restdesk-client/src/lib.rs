//! RustDeskLocal 主控端 crate。
//!
//! [`session`] 模块实现与被控端的连接、挑战响应认证、后台收帧线程与输入/剪贴板/隐私屏/文件发送。
//! [`audio`] 模块实现远程音频的 Opus 解码、重采样与系统输出播放。
//! [`recording`] 模块实现主控端会话录制（MJPEG AVI）。

pub mod audio;
pub mod port_forward;
pub mod recording;
pub mod session;

pub use audio::{AudioPlayback, AudioPlayer};
pub use port_forward::PortForwardClient;
pub use recording::{
    RECORDING_EXTENSION, RecordingDirection, RecordingSummary, recording_file_name,
    recording_file_name_for,
};
pub use session::{
    ClientEvent, ClientSession, ConnectError, ConnectOptions, DEFAULT_CONNECT_TIMEOUT,
    FILE_CHUNK_SIZE, FileTransferUpdate, HEARTBEAT_TIMEOUT, MultiClipboardsContent, PING_INTERVAL,
    TransferDirection, file_fingerprint,
};
