//! RustDeskLocal 公共协议 crate（纯逻辑、无 IO）。
//!
//! 该 crate 被被控端（host）、主控端（client）与桌面程序（app）共同依赖，
//! 所有跨端共享的常量、分帧编码、消息结构、鉴权算法、加密协商、设备码与地址判断都集中在这里，
//! 避免在多个 crate 中重复实现。

pub mod auth;
pub mod clipboard;
pub mod crypto;
pub mod device;
pub mod filename;
pub mod frame;
pub mod id_whitelist;
pub mod key;
pub mod message;
pub mod netaddr;
pub mod netfilter;
pub mod port_forward;
pub mod totp;
mod wire;

pub use clipboard::{
    CLIPBOARD_CHUNK_HEADER_LEN, CLIPBOARD_SINGLE_FRAME_THRESHOLD, ClipboardChunk,
    ClipboardChunkReassembler, ClipboardTransfer, MAX_CLIPBOARD_CHUNK_DATA, MAX_CLIPBOARD_CHUNKS,
    MAX_CLIPBOARD_TOTAL_BYTES, decode_clipboard_chunk, encode_clipboard_chunks,
    encode_clipboard_transfer,
};
pub use crypto::{
    CryptoError, ED25519_KEY_LEN, ED25519_SIGNATURE_LEN, EncryptionMismatch, EncryptionMode,
    EphemeralKeypair, HandshakeTranscript, HostIdentity, SESSION_KEY_LEN, SESSION_KEYS_LEN,
    X25519_KEY_LEN, decode_hex32, derive_session_keys, handshake_transcript, negotiate_encryption,
};
pub use frame::{
    DEFAULT_CONTROL_PORT, DEFAULT_DISCOVERY_PORT, FRAME_HEADER_LEN, FrameDecoder, FrameKind,
    MAX_FRAME_LEN, PROTOCOL_VERSION, ProtocolError, decode_frame, encode_frame,
};
pub use id_whitelist::{id_whitelist_allows, normalize_id_whitelist, wildcard_match};
pub use key::KeyCode;
pub use message::{
    ALL_DISPLAYS_INDEX, ApprovalMode, AudioControlMsg, AudioFormatMsg, AuthFail, AuthRequest,
    AuthResult, BackNotificationMsg, BlockInputState, ByeMsg, CLIPBOARD_FORMAT_EXCEL_XML,
    Challenge, ChatMsg, ClipboardEntry, ClipboardFormat, CloseTerminal, ConnType, CursorDataMsg,
    CursorPositionMsg, DirEntryInfo, DirOp, DirRequest, DirResponse, DisplayInfo, DisplayListMsg,
    DisplayMsg, DownloadStart, FILE_CHUNK_FLAG_COMPRESSED, FILE_CHUNK_HEADER_LEN, FILE_CHUNK_SIZE,
    FileAccept, FileCancel, FileDone, FileOffer, FilePullRequest, FileResult,
    FollowCurrentDisplayMsg, InputEvent, KeyboardMode, MAX_AUDIO_FRAME_DATA, MAX_CURSOR_DIMENSION,
    MAX_FILE_CHUNK_DATA, MAX_MULTI_CLIPBOARD_ENTRIES, MAX_MULTI_CLIPBOARD_ENTRY_BYTES,
    MAX_MULTI_CLIPBOARD_TOTAL_BYTES, MAX_TERMINAL_DATA, MouseButton, MultiClipboardsMsg,
    OpenTerminal, OwnedVideoFrame, PermissionInfoMsg, PermissionKind, Permissions, PingMsg,
    PongMsg, PortForwardChannel, PortForwardClose, PortForwardData, PortForwardOpen,
    PortForwardOpened, PortForwardWindowUpdate, PrivacyMode, PrivacyMsg, QualityMsg,
    RemoteClipboardFiles, RemoteFileEntry, ResizeTerminal, SUPPORTED_AUDIO_SAMPLE_RATES,
    SWITCH_UUID_LEN, SelectedSidMsg, SessionInfo, SessionOptionMsg, SwitchSidesMsg,
    SystemActionKind, SystemActionMsg, TERMINAL_COMPRESS_THRESHOLD, TerminalActionMsg,
    TerminalClosed, TerminalData, TerminalError, TerminalOpened, TerminalResponseMsg, TestDelayMsg,
    TrustGrant, TrustedClient, VerificationMethod, VideoCodecKind, VideoCodecPreference,
    VideoCodecUpdateMsg, VideoFrameData, VirtualDisplayMsg, VoiceCallRequestMsg,
    VoiceCallResponseMsg, WindowsSession, WindowsSessions, WireMessage, compress_terminal_data,
    decode_file_chunk, decode_msg, decode_video_payload, decompress_terminal_data,
    encode_file_chunk, encode_msg, encode_video_payload, generate_switch_uuid,
    is_valid_switch_uuid, merged_display_info,
};
pub use netaddr::{is_lan_ip, is_lan_ipv4};
pub use netfilter::{
    IpRule, example_rules_hint, ip_matches_rules, is_ip_allowed, normalize_ip_rules, parse_ip_rule,
    validate_ip_rules,
};
pub use port_forward::{
    CHANNEL_WINDOW, INITIAL_WINDOW, MAX_CHANNELS, MAX_FRAME, MAX_PACKET, MAX_SEND_CREDIT,
    MIN_FRAME_CHARGE, RecvWindow, SendCredit, UPDATE_THRESHOLD, charge, effective_window,
    normalize_target, parse_target,
};
