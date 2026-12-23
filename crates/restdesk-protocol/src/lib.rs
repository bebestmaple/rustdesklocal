//! RestDesk 公共协议 crate（纯逻辑、无 IO）。
//!
//! 该 crate 被被控端（host）、主控端（client）与桌面程序（app）共同依赖，
//! 所有跨端共享的常量、分帧编码、消息结构、鉴权算法、设备码与地址判断都集中在这里，
//! 避免在多个 crate 中重复实现。

pub mod auth;
pub mod device;
pub mod frame;
pub mod key;
pub mod message;
pub mod netaddr;

pub use frame::{
    DEFAULT_CONTROL_PORT, DEFAULT_DISCOVERY_PORT, FRAME_HEADER_LEN, FrameDecoder, FrameKind,
    MAX_FRAME_LEN, PROTOCOL_VERSION, ProtocolError, decode_frame, encode_frame,
};
pub use key::KeyCode;
pub use message::{
    AuthFail, AuthRequest, AuthResult, ByeMsg, Challenge, ClipboardMsg, FILE_CHUNK_HEADER_LEN,
    FileAccept, FileDone, FileOffer, FileResult, InputEvent, MAX_FILE_CHUNK_DATA, MouseButton,
    OwnedVideoFrame, PingMsg, PongMsg, PrivacyMsg, QualityMsg, SessionInfo, VideoFrameData,
    decode_file_chunk, decode_json, decode_video_payload, encode_file_chunk, encode_json,
    encode_video_payload,
};
pub use netaddr::{is_lan_ip, is_lan_ipv4};