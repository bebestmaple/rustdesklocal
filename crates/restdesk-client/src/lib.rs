//! RustDeskLocal 主控端 crate。
//!
//! [`session`] 模块实现与被控端的连接、挑战响应认证、后台收帧线程与输入/剪贴板/隐私屏/文件发送。

pub mod port_forward;
pub mod session;

pub use port_forward::PortForwardClient;
pub use session::{
    ClientEvent, ClientSession, ConnectError, ConnectOptions, DEFAULT_CONNECT_TIMEOUT,
    FILE_CHUNK_SIZE, FileTransferUpdate, HEARTBEAT_TIMEOUT, PING_INTERVAL, TransferDirection,
    file_fingerprint,
};
