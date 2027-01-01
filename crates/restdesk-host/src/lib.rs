//! RustDeskLocal 被控端 crate。
//!
//! - [`service`]：监听端口、会话占位、访问密码、认证失败限速、对外状态
//! - [`session`]：单次连接的握手、认证、屏幕推流、输入执行、剪贴板同步、隐私屏与文件接收
//! - [`audio`]：远程音频采集、重采样与 Opus 编码
//! - [`file_rx`]：主控端发送文件的接收状态机（文件名清洗、临时文件、唯一命名）
//! - [`encode`]：JPEG 编码公共函数
//! - [`testing`]：测试替身后端（合成屏幕 + 记录型输入 + 内存剪贴板）

pub mod audio;
pub mod dir_ops;
pub mod encode;
pub mod file_rx;
mod port_forward;
pub mod service;
pub mod session;
pub mod switch;
pub mod testing;
pub mod video_qos;

pub use encode::{EncodeError, downscale_rgb, encode_jpeg};
pub use file_rx::FileReceiver;
pub use restdesk_protocol::filename::{sanitize_file_name, sanitize_relative_path, unique_path};
pub use service::{
    AUTH_LOCK_DURATION, ActiveClient, AuthGuard, ChatLogEntry, HostBackend, HostConfig,
    HostService, HostState, ID_WHITELIST_FAILURE_DECAY, IdWhitelistGuard, MAX_AUTH_FAILURES,
    MAX_ID_WHITELIST_FAILURES_PER_MINUTE, MAX_ID_WHITELIST_FAILURES_TOTAL, PendingVoiceCall,
    SystemBackend, random_password,
};
pub use session::content_hash;
pub use switch::{SWITCH_UUID_TTL, SwitchOutboundRequest};
