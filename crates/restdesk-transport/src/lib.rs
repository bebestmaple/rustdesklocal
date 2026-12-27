//! RustDeskLocal 公共传输层 crate。
//!
//! - [`conn`]：基于 TCP 长度前缀分帧的连接封装（读写帧、超时设置、拆分读写端）
//! - [`discovery`]：基于 UDP 广播的局域网设备发现

pub mod cipher;
pub mod conn;
pub mod discovery;

pub use cipher::FrameCipher;
pub use conn::{Conn, read_frame_from, write_clipboard_payload, write_frame_to};
pub use discovery::{
    Announce, DeviceBook, DeviceEntry, DiscoveryConfig, DiscoveryHandle, DiscoveryPacket,
    broadcast_addrs, local_ipv4_addresses, start_discovery,
};
