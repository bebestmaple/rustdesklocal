//! 线协议消息的 protobuf 结构定义与领域类型映射。
//!
//! 协议负载统一采用 protobuf 二进制线格式：控制消息按消息类型使用字段标签 1..N 编码，
//! 字段名仅用于 Rust 侧可读性；枚举在线上以整数表示，0 对应各字段的默认语义。

use crate::crypto::EncryptionMode;
use crate::frame::ProtocolError;
use crate::key::KeyCode;
use crate::message::{
    ApprovalMode, AudioControlMsg, AudioFormatMsg, AuthFail, AuthRequest, AuthResult,
    BackNotificationMsg, BlockInputState, ByeMsg, Challenge, ChatMsg, ClipboardEntry,
    ClipboardFormat, CloseTerminal, ConnType, CursorDataMsg, CursorPositionMsg, DirEntryInfo,
    DirOp, DirRequest, DirResponse, DisplayInfo, DisplayListMsg, DisplayMsg, DownloadStart,
    FileAccept, FileCancel, FileDone, FileOffer, FilePullRequest, FileResult,
    FollowCurrentDisplayMsg, InputEvent, KeyboardMode, MAX_MULTI_CLIPBOARD_ENTRIES,
    MAX_MULTI_CLIPBOARD_ENTRY_BYTES, MAX_MULTI_CLIPBOARD_TOTAL_BYTES, MouseButton,
    MultiClipboardsMsg, OpenTerminal, PermissionInfoMsg, Permissions, PingMsg, PongMsg,
    PortForwardChannel, PortForwardClose, PortForwardData, PortForwardOpen, PortForwardOpened,
    PortForwardWindowUpdate, PrivacyMode, PrivacyMsg, QualityMsg, RemoteClipboardFiles,
    RemoteFileEntry, ResizeTerminal, SessionInfo, SessionOptionMsg, SwitchSidesMsg,
    SystemActionKind, SystemActionMsg, TerminalActionMsg, TerminalClosed, TerminalData,
    TerminalError, TerminalOpened, TerminalResponseMsg, TestDelayMsg, TrustGrant,
    VerificationMethod, VideoCodecKind, VideoCodecUpdateMsg, VirtualDisplayMsg,
    VoiceCallRequestMsg, VoiceCallResponseMsg, WireMessage,
};

fn encode_proto<M: prost::Message>(msg: &M) -> Result<Vec<u8>, ProtocolError> {
    let mut out = Vec::with_capacity(msg.encoded_len());
    msg.encode(&mut out)
        .map_err(|e| ProtocolError::Protobuf(e.to_string()))?;
    Ok(out)
}

fn decode_proto<M: prost::Message + Default>(bytes: &[u8]) -> Result<M, ProtocolError> {
    M::decode(bytes).map_err(|e| ProtocolError::Protobuf(e.to_string()))
}

fn field_error(field: &str, value: impl std::fmt::Display) -> ProtocolError {
    ProtocolError::Protobuf(format!("字段 {field} 的取值非法: {value}"))
}

fn to_u8(value: u32, field: &str) -> Result<u8, ProtocolError> {
    u8::try_from(value).map_err(|_| field_error(field, value))
}

fn to_u16(value: u32, field: &str) -> Result<u16, ProtocolError> {
    u16::try_from(value).map_err(|_| field_error(field, value))
}

fn enum_from_i32<E: TryFrom<i32>>(value: i32, field: &str) -> Result<E, ProtocolError> {
    E::try_from(value).map_err(|_| field_error(field, value))
}

fn opt_enum_from_i32<E: TryFrom<i32>>(
    value: Option<i32>,
    field: &str,
) -> Result<Option<E>, ProtocolError> {
    value.map(|v| enum_from_i32(v, field)).transpose()
}

macro_rules! wire_enum {
    ($ty:ty { $($variant:ident => $value:expr),+ $(,)? }) => {
        impl From<$ty> for i32 {
            fn from(value: $ty) -> i32 {
                match value {
                    $(<$ty>::$variant => $value),+
                }
            }
        }

        impl TryFrom<i32> for $ty {
            type Error = prost::UnknownEnumValue;

            fn try_from(value: i32) -> Result<Self, Self::Error> {
                match value {
                    $($value => Ok(<$ty>::$variant),)+
                    _ => Err(prost::UnknownEnumValue(value)),
                }
            }
        }
    };
}

// 枚举线上编号：0 始终是该字段缺省时的默认语义。
wire_enum!(EncryptionMode { Preferred => 0, Off => 1, Required => 2 });
wire_enum!(ApprovalMode { Password => 0, Click => 1, Both => 2 });
wire_enum!(VerificationMethod { Both => 0, OneTime => 1, Permanent => 2 });
wire_enum!(ConnType { Desktop => 0, ViewCamera => 1, FileTransfer => 2, Terminal => 3, PortForward => 4, Rdp => 5 });
wire_enum!(AuthFail {
    BadPassword => 0,
    Busy => 1,
    Paused => 2,
    NotLan => 3,
    ProtocolMismatch => 4,
    EncryptionMismatch => 5,
    Internal => 6,
    NotAllowed => 7,
    ApprovalDenied => 8,
    ApprovalTimeout => 9,
    TotpRequired => 10,
    BadTotp => 11,
    SwitchRejected => 12,
    CameraNotAllowed => 13,
    CameraUnavailable => 14,
    FileTransferNotAllowed => 15,
    TerminalNotAllowed => 17,
    TunnelNotAllowed => 18,
    InvalidPortForwardTarget => 19,
    HandshakeFailed => 16,
    IdNotAllowed => 20,
    TooManyAttempts => 21,
});
wire_enum!(ClipboardFormat {
    Text => 0,
    Rtf => 1,
    Html => 2,
    ImageRgba => 3,
    ImagePng => 4,
    ImageSvg => 5,
    Special => 6,
});
wire_enum!(MouseButton { Left => 0, Right => 1, Middle => 2 });
wire_enum!(KeyboardMode { Translate => 0, Map => 1, Legacy => 2 });
wire_enum!(DirOp { Home => 0, List => 1, CreateDir => 2, Delete => 3, Rename => 4 });
wire_enum!(PrivacyMode {
    Auto => 0,
    ExcludeFromCapture => 1,
    Magnifier => 2,
    VirtualDisplay => 3,
});
wire_enum!(SystemActionKind { CtrlAltDel => 0, Lock => 1, Restart => 2 });

impl Default for AuthFail {
    fn default() -> Self {
        Self::BadPassword
    }
}

impl Default for MouseButton {
    fn default() -> Self {
        Self::Left
    }
}

impl Default for DirOp {
    fn default() -> Self {
        Self::Home
    }
}

impl Default for SystemActionKind {
    fn default() -> Self {
        Self::CtrlAltDel
    }
}

impl Default for KeyCode {
    fn default() -> Self {
        Self::A
    }
}

// 键码沿用 KeyCode::ALL 的稳定顺序作为 protobuf 枚举编号，避免维护第二份键码表。
impl From<KeyCode> for i32 {
    fn from(value: KeyCode) -> i32 {
        KeyCode::ALL
            .iter()
            .position(|code| *code == value)
            .unwrap_or(0) as i32
    }
}

impl TryFrom<i32> for KeyCode {
    type Error = prost::UnknownEnumValue;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        usize::try_from(value)
            .ok()
            .and_then(|idx| KeyCode::ALL.get(idx).copied())
            .ok_or(prost::UnknownEnumValue(value))
    }
}

// ============================== 认证与会话 ==============================

#[derive(Clone, PartialEq, prost::Message)]
struct ChallengeWire {
    #[prost(uint32, tag = "1")]
    protocol: u32,
    #[prost(string, tag = "2")]
    device_id: String,
    #[prost(string, tag = "3")]
    hostname: String,
    #[prost(string, tag = "4")]
    nonce: String,
    #[prost(int32, tag = "5")]
    encryption: i32,
    #[prost(int32, tag = "6")]
    approval_mode: i32,
    #[prost(string, tag = "7")]
    host_ephemeral_pub: String,
    #[prost(string, tag = "8")]
    host_identity_pub: String,
}

impl WireMessage for Challenge {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&ChallengeWire {
            protocol: self.protocol,
            device_id: self.device_id.clone(),
            hostname: self.hostname.clone(),
            nonce: self.nonce.clone(),
            encryption: self.encryption.into(),
            approval_mode: self.approval_mode.into(),
            host_ephemeral_pub: self.host_ephemeral_pub.clone(),
            host_identity_pub: self.host_identity_pub.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: ChallengeWire = decode_proto(bytes)?;
        Ok(Self {
            protocol: wire.protocol,
            device_id: wire.device_id,
            hostname: wire.hostname,
            nonce: wire.nonce,
            encryption: enum_from_i32(wire.encryption, "encryption")?,
            approval_mode: enum_from_i32(wire.approval_mode, "approval_mode")?,
            host_ephemeral_pub: wire.host_ephemeral_pub,
            host_identity_pub: wire.host_identity_pub,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct AuthRequestWire {
    #[prost(string, tag = "1")]
    client_name: String,
    #[prost(string, tag = "2")]
    hmac: String,
    #[prost(bool, tag = "3")]
    want_control: bool,
    #[prost(string, tag = "4")]
    client_nonce: String,
    #[prost(int32, tag = "5")]
    encryption: i32,
    #[prost(string, tag = "6")]
    totp_code: String,
    #[prost(string, tag = "7")]
    client_device_id: String,
    #[prost(string, tag = "8")]
    trust_token: String,
    #[prost(bool, tag = "9")]
    remember_device: bool,
    #[prost(string, tag = "10")]
    switch_uuid: String,
    #[prost(int32, tag = "11")]
    conn_type: i32,
    #[prost(string, tag = "12")]
    client_ephemeral_pub: String,
    #[prost(int32, repeated, tag = "13")]
    video_codecs: Vec<i32>,
    #[prost(string, tag = "14")]
    terminal_service_id: String,
    #[prost(bool, tag = "15")]
    terminal_persistent: bool,
    #[prost(string, tag = "16")]
    port_forward_host: String,
    #[prost(int32, tag = "17")]
    port_forward_port: i32,
    /// 主控端请求 4:4:4 真彩色（兼容旧端：缺省 false）
    #[prost(bool, tag = "18")]
    video_i444: bool,
}

impl WireMessage for AuthRequest {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&AuthRequestWire {
            client_name: self.client_name.clone(),
            hmac: self.hmac.clone(),
            want_control: self.want_control,
            client_nonce: self.client_nonce.clone(),
            encryption: self.encryption.into(),
            totp_code: self.totp_code.clone(),
            client_device_id: self.client_device_id.clone(),
            trust_token: self.trust_token.clone(),
            remember_device: self.remember_device,
            switch_uuid: self.switch_uuid.clone(),
            conn_type: self.conn_type.into(),
            client_ephemeral_pub: self.client_ephemeral_pub.clone(),
            video_codecs: self
                .video_codecs
                .iter()
                .map(|c| i32::from(c.code()))
                .collect(),
            terminal_service_id: self.terminal_service_id.clone(),
            terminal_persistent: self.terminal_persistent,
            port_forward_host: self.port_forward_host.clone(),
            port_forward_port: i32::try_from(self.port_forward_port).unwrap_or(0),
            video_i444: self.video_i444,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: AuthRequestWire = decode_proto(bytes)?;
        Ok(Self {
            client_name: wire.client_name,
            hmac: wire.hmac,
            want_control: wire.want_control,
            client_nonce: wire.client_nonce,
            encryption: enum_from_i32(wire.encryption, "encryption")?,
            totp_code: wire.totp_code,
            client_device_id: wire.client_device_id,
            trust_token: wire.trust_token,
            remember_device: wire.remember_device,
            switch_uuid: wire.switch_uuid,
            conn_type: enum_from_i32(wire.conn_type, "conn_type")?,
            client_ephemeral_pub: wire.client_ephemeral_pub,
            video_codecs: wire
                .video_codecs
                .into_iter()
                .filter_map(|c| u8::try_from(c).ok())
                .filter_map(crate::message::VideoCodecKind::from_code_opt)
                .collect(),
            terminal_service_id: wire.terminal_service_id,
            terminal_persistent: wire.terminal_persistent,
            port_forward_host: wire.port_forward_host,
            port_forward_port: u32::try_from(wire.port_forward_port).unwrap_or(0),
            video_i444: wire.video_i444,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct TrustGrantWire {
    #[prost(string, tag = "1")]
    token: String,
    #[prost(uint64, tag = "2")]
    expires_at: u64,
}

impl TrustGrant {
    fn to_wire(&self) -> TrustGrantWire {
        TrustGrantWire {
            token: self.token.clone(),
            expires_at: self.expires_at,
        }
    }

    fn from_wire(wire: TrustGrantWire) -> Self {
        Self {
            token: wire.token,
            expires_at: wire.expires_at,
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct PermissionsWire {
    #[prost(bool, tag = "1")]
    keyboard_mouse: bool,
    #[prost(bool, tag = "2")]
    clipboard: bool,
    #[prost(bool, tag = "3")]
    file_transfer: bool,
    #[prost(bool, tag = "4")]
    privacy_mode: bool,
    #[prost(bool, tag = "5")]
    audio: bool,
    #[prost(bool, tag = "6")]
    recording: bool,
    #[prost(bool, tag = "7")]
    camera: bool,
    #[prost(bool, tag = "8")]
    terminal: bool,
    #[prost(bool, tag = "9")]
    tunnel: bool,
    #[prost(bool, tag = "10")]
    block_input: bool,
}

impl PermissionsWire {
    fn from_permissions(value: &Permissions) -> Self {
        Self {
            keyboard_mouse: value.keyboard_mouse,
            clipboard: value.clipboard,
            file_transfer: value.file_transfer,
            privacy_mode: value.privacy_mode,
            audio: value.audio,
            recording: value.recording,
            camera: value.camera,
            terminal: value.terminal,
            tunnel: value.tunnel,
            block_input: value.block_input,
        }
    }

    fn into_permissions(self) -> Permissions {
        Permissions {
            keyboard_mouse: self.keyboard_mouse,
            clipboard: self.clipboard,
            file_transfer: self.file_transfer,
            privacy_mode: self.privacy_mode,
            audio: self.audio,
            recording: self.recording,
            camera: self.camera,
            terminal: self.terminal,
            tunnel: self.tunnel,
            block_input: self.block_input,
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct DisplayInfoWire {
    #[prost(uint32, tag = "1")]
    index: u32,
    #[prost(string, tag = "2")]
    name: String,
    #[prost(uint32, tag = "3")]
    width: u32,
    #[prost(uint32, tag = "4")]
    height: u32,
    #[prost(sint32, tag = "5")]
    origin_x: i32,
    #[prost(sint32, tag = "6")]
    origin_y: i32,
    #[prost(bool, tag = "7")]
    primary: bool,
}

impl DisplayInfo {
    fn to_wire(&self) -> DisplayInfoWire {
        DisplayInfoWire {
            index: self.index,
            name: self.name.clone(),
            width: self.width,
            height: self.height,
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            primary: self.primary,
        }
    }

    fn from_wire(wire: DisplayInfoWire) -> Self {
        Self {
            index: wire.index,
            name: wire.name,
            width: wire.width,
            height: wire.height,
            origin_x: wire.origin_x,
            origin_y: wire.origin_y,
            primary: wire.primary,
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct SessionInfoWire {
    #[prost(string, tag = "1")]
    device_id: String,
    #[prost(string, tag = "2")]
    hostname: String,
    #[prost(uint32, tag = "3")]
    screen_width: u32,
    #[prost(uint32, tag = "4")]
    screen_height: u32,
    #[prost(uint32, tag = "5")]
    fps: u32,
    #[prost(uint32, tag = "6")]
    quality: u32,
    #[prost(uint32, tag = "7")]
    display_index: u32,
    #[prost(message, repeated, tag = "8")]
    displays: Vec<DisplayInfoWire>,
    #[prost(int32, tag = "9")]
    conn_type: i32,
    /// 参照 RustDesk `PeerInfo.windows_sessions = 13`，本项目 SessionInfo 新分配字段 10
    #[prost(message, optional, tag = "10")]
    windows_sessions: Option<WindowsSessionsWire>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WindowsSessionWire {
    #[prost(uint32, tag = "1")]
    sid: u32,
    #[prost(string, tag = "2")]
    name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct WindowsSessionsWire {
    #[prost(message, repeated, tag = "1")]
    sessions: Vec<WindowsSessionWire>,
    #[prost(uint32, tag = "2")]
    current_sid: u32,
}

impl SessionInfo {
    fn to_wire(&self) -> SessionInfoWire {
        SessionInfoWire {
            device_id: self.device_id.clone(),
            hostname: self.hostname.clone(),
            screen_width: self.screen_width,
            screen_height: self.screen_height,
            fps: self.fps.into(),
            quality: self.quality.into(),
            display_index: self.display_index,
            displays: self.displays.iter().map(DisplayInfo::to_wire).collect(),
            conn_type: self.conn_type.into(),
            windows_sessions: self
                .windows_sessions
                .as_ref()
                .map(|ws| WindowsSessionsWire {
                    sessions: ws
                        .sessions
                        .iter()
                        .map(|s| WindowsSessionWire {
                            sid: s.sid,
                            name: s.name.clone(),
                        })
                        .collect(),
                    current_sid: ws.current_sid,
                }),
        }
    }

    fn from_wire(wire: SessionInfoWire) -> Result<Self, ProtocolError> {
        Ok(Self {
            device_id: wire.device_id,
            hostname: wire.hostname,
            screen_width: wire.screen_width,
            screen_height: wire.screen_height,
            fps: to_u8(wire.fps, "fps")?,
            quality: to_u8(wire.quality, "quality")?,
            display_index: wire.display_index,
            displays: wire
                .displays
                .into_iter()
                .map(DisplayInfo::from_wire)
                .collect(),
            conn_type: enum_from_i32(wire.conn_type, "conn_type")?,
            windows_sessions: wire.windows_sessions.map(|ws| crate::WindowsSessions {
                sessions: ws
                    .sessions
                    .into_iter()
                    .map(|s| crate::WindowsSession {
                        sid: s.sid,
                        name: s.name,
                    })
                    .collect(),
                current_sid: ws.current_sid,
            }),
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct AuthResultWire {
    #[prost(bool, tag = "1")]
    ok: bool,
    #[prost(int32, optional, tag = "2")]
    reason: Option<i32>,
    #[prost(message, optional, tag = "3")]
    info: Option<SessionInfoWire>,
    #[prost(bool, tag = "4")]
    encryption: bool,
    #[prost(message, optional, tag = "5")]
    permissions: Option<PermissionsWire>,
    #[prost(message, optional, tag = "6")]
    trust_grant: Option<TrustGrantWire>,
    #[prost(string, tag = "7")]
    host_signature: String,
    #[prost(int32, tag = "8")]
    video_codec: i32,
    #[prost(bool, tag = "9")]
    virtual_display_supported: bool,
    #[prost(uint32, tag = "10")]
    virtual_display_count: u32,
}

impl WireMessage for AuthResult {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&AuthResultWire {
            ok: self.ok,
            reason: self.reason.map(Into::into),
            info: self.info.as_ref().map(SessionInfo::to_wire),
            encryption: self.encryption,
            permissions: Some(PermissionsWire::from_permissions(&self.permissions)),
            trust_grant: self.trust_grant.as_ref().map(TrustGrant::to_wire),
            host_signature: self.host_signature.clone(),
            video_codec: i32::from(self.video_codec.code()),
            virtual_display_supported: self.virtual_display_supported,
            virtual_display_count: self.virtual_display_count,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: AuthResultWire = decode_proto(bytes)?;
        Ok(Self {
            ok: wire.ok,
            reason: opt_enum_from_i32(wire.reason, "reason")?,
            info: wire.info.map(SessionInfo::from_wire).transpose()?,
            encryption: wire.encryption,
            permissions: wire
                .permissions
                .map(PermissionsWire::into_permissions)
                .unwrap_or_default(),
            trust_grant: wire.trust_grant.map(TrustGrant::from_wire),
            host_signature: wire.host_signature,
            video_codec: u8::try_from(wire.video_codec)
                .ok()
                .and_then(crate::message::VideoCodecKind::from_code_opt)
                .unwrap_or(crate::message::VideoCodecKind::Jpeg),
            virtual_display_supported: wire.virtual_display_supported,
            virtual_display_count: wire.virtual_display_count,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct PermissionInfoWire {
    #[prost(message, optional, tag = "1")]
    permissions: Option<PermissionsWire>,
}

impl WireMessage for PermissionInfoMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&PermissionInfoWire {
            permissions: Some(PermissionsWire::from_permissions(&self.permissions)),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: PermissionInfoWire = decode_proto(bytes)?;
        Ok(Self {
            permissions: wire
                .permissions
                .map(PermissionsWire::into_permissions)
                .unwrap_or_default(),
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct DisplayMsgWire {
    #[prost(uint32, tag = "1")]
    index: u32,
    #[prost(uint32, tag = "2")]
    width: u32,
    #[prost(uint32, tag = "3")]
    height: u32,
    #[prost(sint32, tag = "4")]
    origin_x: i32,
    #[prost(sint32, tag = "5")]
    origin_y: i32,
    #[prost(string, tag = "6")]
    name: String,
    #[prost(bool, tag = "7")]
    primary: bool,
}

impl WireMessage for DisplayMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&DisplayMsgWire {
            index: self.index,
            width: self.width,
            height: self.height,
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            name: self.name.clone(),
            primary: self.primary,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: DisplayMsgWire = decode_proto(bytes)?;
        Ok(Self {
            index: wire.index,
            width: wire.width,
            height: wire.height,
            origin_x: wire.origin_x,
            origin_y: wire.origin_y,
            name: wire.name,
            primary: wire.primary,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct DisplayListMsgWire {
    #[prost(message, repeated, tag = "1")]
    displays: Vec<DisplayInfoWire>,
}

impl WireMessage for DisplayListMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&DisplayListMsgWire {
            displays: self.displays.iter().map(DisplayInfo::to_wire).collect(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: DisplayListMsgWire = decode_proto(bytes)?;
        Ok(Self {
            displays: wire
                .displays
                .into_iter()
                .map(DisplayInfo::from_wire)
                .collect(),
        })
    }
}

// ============================== 键鼠输入 ==============================

#[derive(Clone, PartialEq, prost::Message)]
struct MouseMoveWire {
    #[prost(sint32, tag = "1")]
    x: i32,
    #[prost(sint32, tag = "2")]
    y: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MouseButtonWire {
    #[prost(int32, tag = "1")]
    button: i32,
    #[prost(bool, tag = "2")]
    pressed: bool,
    #[prost(sint32, tag = "3")]
    x: i32,
    #[prost(sint32, tag = "4")]
    y: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MouseWheelWire {
    #[prost(sint32, tag = "1")]
    delta: i32,
    #[prost(sint32, tag = "2")]
    x: i32,
    #[prost(sint32, tag = "3")]
    y: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct KeyInputWire {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(bool, tag = "2")]
    pressed: bool,
    #[prost(int32, tag = "3")]
    mode: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct TextInputWire {
    #[prost(string, tag = "1")]
    text: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ModifiersWire {
    #[prost(bool, tag = "1")]
    ctrl: bool,
    #[prost(bool, tag = "2")]
    shift: bool,
    #[prost(bool, tag = "3")]
    alt: bool,
    #[prost(bool, tag = "4")]
    meta: bool,
    #[prost(bool, tag = "5")]
    alt_right: bool,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum InputEventKindWire {
    #[prost(message, tag = "1")]
    MouseMove(MouseMoveWire),
    #[prost(message, tag = "2")]
    MouseButton(MouseButtonWire),
    #[prost(message, tag = "3")]
    MouseWheel(MouseWheelWire),
    #[prost(message, tag = "4")]
    Key(KeyInputWire),
    #[prost(message, tag = "5")]
    Text(TextInputWire),
    #[prost(message, tag = "6")]
    Modifiers(ModifiersWire),
}

#[derive(Clone, PartialEq, prost::Message)]
struct InputEventWire {
    #[prost(oneof = "InputEventKindWire", tags = "1, 2, 3, 4, 5, 6")]
    kind: Option<InputEventKindWire>,
}

impl WireMessage for InputEvent {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        let kind = match self {
            Self::MouseMove { x, y } => {
                InputEventKindWire::MouseMove(MouseMoveWire { x: *x, y: *y })
            }
            Self::MouseButton {
                button,
                pressed,
                x,
                y,
            } => InputEventKindWire::MouseButton(MouseButtonWire {
                button: (*button).into(),
                pressed: *pressed,
                x: *x,
                y: *y,
            }),
            Self::MouseWheel { delta, x, y } => InputEventKindWire::MouseWheel(MouseWheelWire {
                delta: *delta,
                x: *x,
                y: *y,
            }),
            Self::Key {
                code,
                pressed,
                mode,
            } => InputEventKindWire::Key(KeyInputWire {
                code: (*code).into(),
                pressed: *pressed,
                mode: (*mode).into(),
            }),
            Self::Text { text } => InputEventKindWire::Text(TextInputWire { text: text.clone() }),
            Self::Modifiers {
                ctrl,
                shift,
                alt,
                meta,
                alt_right,
            } => InputEventKindWire::Modifiers(ModifiersWire {
                ctrl: *ctrl,
                shift: *shift,
                alt: *alt,
                meta: *meta,
                alt_right: *alt_right,
            }),
        };
        encode_proto(&InputEventWire { kind: Some(kind) })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: InputEventWire = decode_proto(bytes)?;
        match wire.kind {
            Some(InputEventKindWire::MouseMove(ev)) => Ok(Self::MouseMove { x: ev.x, y: ev.y }),
            Some(InputEventKindWire::MouseButton(ev)) => Ok(Self::MouseButton {
                button: enum_from_i32(ev.button, "button")?,
                pressed: ev.pressed,
                x: ev.x,
                y: ev.y,
            }),
            Some(InputEventKindWire::MouseWheel(ev)) => Ok(Self::MouseWheel {
                delta: ev.delta,
                x: ev.x,
                y: ev.y,
            }),
            Some(InputEventKindWire::Key(ev)) => Ok(Self::Key {
                code: enum_from_i32(ev.code, "code")?,
                pressed: ev.pressed,
                mode: enum_from_i32(ev.mode, "mode")?,
            }),
            Some(InputEventKindWire::Text(ev)) => Ok(Self::Text { text: ev.text }),
            Some(InputEventKindWire::Modifiers(ev)) => Ok(Self::Modifiers {
                ctrl: ev.ctrl,
                shift: ev.shift,
                alt: ev.alt,
                meta: ev.meta,
                alt_right: ev.alt_right,
            }),
            None => Err(ProtocolError::Protobuf("InputEvent 缺少事件类型".into())),
        }
    }
}

// ============================== 剪贴板 / 聊天 / 端口转发 ==============================

#[derive(Clone, PartialEq, prost::Message)]
struct ClipboardEntryWire {
    #[prost(int32, tag = "1")]
    format: i32,
    #[prost(bytes = "vec", tag = "2")]
    content: Vec<u8>,
    #[prost(bool, tag = "3")]
    compress: bool,
    #[prost(uint32, tag = "4")]
    width: u32,
    #[prost(uint32, tag = "5")]
    height: u32,
    #[prost(string, tag = "6")]
    special_name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MultiClipboardsMsgWire {
    #[prost(message, repeated, tag = "1")]
    clipboards: Vec<ClipboardEntryWire>,
}

impl ClipboardEntry {
    fn to_wire(&self) -> ClipboardEntryWire {
        ClipboardEntryWire {
            format: self.format.into(),
            content: self.content.clone(),
            compress: self.compress,
            width: self.width,
            height: self.height,
            special_name: self.special_name.clone(),
        }
    }

    fn from_wire(wire: ClipboardEntryWire) -> Result<Self, ProtocolError> {
        Ok(Self {
            format: enum_from_i32(wire.format, "format")?,
            content: wire.content,
            compress: wire.compress,
            width: wire.width,
            height: wire.height,
            special_name: wire.special_name,
        })
    }
}

impl WireMessage for MultiClipboardsMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        if !self.is_valid() {
            return Err(ProtocolError::Protobuf(
                "MultiClipboards 条目数量或内容非法".to_string(),
            ));
        }
        if self.clipboards.len() > MAX_MULTI_CLIPBOARD_ENTRIES
            || self
                .clipboards
                .iter()
                .any(|c| c.content.len() > MAX_MULTI_CLIPBOARD_ENTRY_BYTES)
        {
            return Err(ProtocolError::Protobuf(
                "MultiClipboards 条目超过上限".to_string(),
            ));
        }
        encode_proto(&MultiClipboardsMsgWire {
            clipboards: self
                .clipboards
                .iter()
                .map(ClipboardEntry::to_wire)
                .collect(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: MultiClipboardsMsgWire = decode_proto(bytes)?;
        if wire.clipboards.len() > MAX_MULTI_CLIPBOARD_ENTRIES {
            return Err(ProtocolError::Protobuf(
                "MultiClipboards 条目数量超过上限".to_string(),
            ));
        }
        let mut clipboards = Vec::with_capacity(wire.clipboards.len());
        let mut wire_total = 0usize;
        for entry in wire.clipboards {
            wire_total = wire_total.saturating_add(entry.content.len());
            if wire_total > MAX_MULTI_CLIPBOARD_TOTAL_BYTES {
                return Err(ProtocolError::Protobuf(
                    "MultiClipboards 条目总大小超过上限".to_string(),
                ));
            }
            clipboards.push(ClipboardEntry::from_wire(entry)?);
        }
        let msg = Self { clipboards };
        if !msg.is_valid() {
            return Err(ProtocolError::Protobuf(
                "MultiClipboards 内容校验失败".to_string(),
            ));
        }
        Ok(msg)
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct ChatMsgWire {
    #[prost(string, tag = "1")]
    text: String,
}

impl WireMessage for ChatMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&ChatMsgWire {
            text: self.text.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        Ok(Self {
            text: decode_proto::<ChatMsgWire>(bytes)?.text,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct PortForwardOpenWire {
    #[prost(int32, tag = "1")]
    channel_id: i32,
    #[prost(string, tag = "2")]
    host: String,
    #[prost(int32, tag = "3")]
    port: i32,
    #[prost(uint32, tag = "4")]
    window: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PortForwardOpenedWire {
    #[prost(int32, tag = "1")]
    channel_id: i32,
    #[prost(bool, tag = "2")]
    success: bool,
    #[prost(string, tag = "3")]
    message: String,
    #[prost(uint32, tag = "4")]
    window: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PortForwardDataWire {
    #[prost(int32, tag = "1")]
    channel_id: i32,
    #[prost(bytes = "vec", tag = "2")]
    data: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PortForwardCloseWire {
    #[prost(int32, tag = "1")]
    channel_id: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PortForwardWindowUpdateWire {
    #[prost(int32, tag = "1")]
    channel_id: i32,
    #[prost(uint32, tag = "2")]
    add: u32,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum PortForwardChannelUnionWire {
    #[prost(message, tag = "1")]
    Open(PortForwardOpenWire),
    #[prost(message, tag = "2")]
    Opened(PortForwardOpenedWire),
    #[prost(message, tag = "3")]
    Data(PortForwardDataWire),
    #[prost(message, tag = "4")]
    Close(PortForwardCloseWire),
    #[prost(message, tag = "5")]
    WindowUpdate(PortForwardWindowUpdateWire),
}

#[derive(Clone, PartialEq, prost::Message)]
struct PortForwardChannelWire {
    #[prost(oneof = "PortForwardChannelUnionWire", tags = "1, 2, 3, 4, 5")]
    union: Option<PortForwardChannelUnionWire>,
}

impl WireMessage for PortForwardChannel {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        let union = match self {
            Self::Open(open) => PortForwardChannelUnionWire::Open(PortForwardOpenWire {
                channel_id: open.channel_id,
                host: open.host.clone(),
                port: open.port,
                window: open.window,
            }),
            Self::Opened(opened) => PortForwardChannelUnionWire::Opened(PortForwardOpenedWire {
                channel_id: opened.channel_id,
                success: opened.success,
                message: opened.message.clone(),
                window: opened.window,
            }),
            Self::Data(data) => PortForwardChannelUnionWire::Data(PortForwardDataWire {
                channel_id: data.channel_id,
                data: data.data.clone(),
            }),
            Self::Close(close) => PortForwardChannelUnionWire::Close(PortForwardCloseWire {
                channel_id: close.channel_id,
            }),
            Self::WindowUpdate(update) => {
                PortForwardChannelUnionWire::WindowUpdate(PortForwardWindowUpdateWire {
                    channel_id: update.channel_id,
                    add: update.add,
                })
            }
        };
        encode_proto(&PortForwardChannelWire { union: Some(union) })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: PortForwardChannelWire = decode_proto(bytes)?;
        let union = wire.union.ok_or_else(|| {
            ProtocolError::Protobuf("端口转发通道消息缺少 union 字段".to_string())
        })?;
        Ok(match union {
            PortForwardChannelUnionWire::Open(open) => Self::Open(PortForwardOpen {
                channel_id: open.channel_id,
                host: open.host,
                port: open.port,
                window: open.window,
            }),
            PortForwardChannelUnionWire::Opened(opened) => Self::Opened(PortForwardOpened {
                channel_id: opened.channel_id,
                success: opened.success,
                message: opened.message,
                window: opened.window,
            }),
            PortForwardChannelUnionWire::Data(data) => Self::Data(PortForwardData {
                channel_id: data.channel_id,
                data: data.data,
            }),
            PortForwardChannelUnionWire::Close(close) => Self::Close(PortForwardClose {
                channel_id: close.channel_id,
            }),
            PortForwardChannelUnionWire::WindowUpdate(update) => {
                Self::WindowUpdate(PortForwardWindowUpdate {
                    channel_id: update.channel_id,
                    add: update.add,
                })
            }
        })
    }
}

// ============================== 文件管理器 / 文件传输 ==============================

#[derive(Clone, PartialEq, prost::Message)]
struct DirRequestWire {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(int32, tag = "2")]
    op: i32,
    #[prost(string, tag = "3")]
    path: String,
    #[prost(string, tag = "4")]
    target: String,
}

impl WireMessage for DirRequest {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&DirRequestWire {
            id: self.id,
            op: self.op.into(),
            path: self.path.clone(),
            target: self.target.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: DirRequestWire = decode_proto(bytes)?;
        Ok(Self {
            id: wire.id,
            op: enum_from_i32(wire.op, "op")?,
            path: wire.path,
            target: wire.target,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct DirEntryInfoWire {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(string, tag = "2")]
    path: String,
    #[prost(bool, tag = "3")]
    is_dir: bool,
    #[prost(uint64, tag = "4")]
    size: u64,
    #[prost(uint64, tag = "5")]
    modified_ms: u64,
    #[prost(bool, tag = "6")]
    hidden: bool,
}

impl DirEntryInfo {
    fn to_wire(&self) -> DirEntryInfoWire {
        DirEntryInfoWire {
            name: self.name.clone(),
            path: self.path.clone(),
            is_dir: self.is_dir,
            size: self.size,
            modified_ms: self.modified_ms,
            hidden: self.hidden,
        }
    }

    fn from_wire(wire: DirEntryInfoWire) -> Self {
        Self {
            name: wire.name,
            path: wire.path,
            is_dir: wire.is_dir,
            size: wire.size,
            modified_ms: wire.modified_ms,
            hidden: wire.hidden,
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct DirResponseWire {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(bool, tag = "2")]
    ok: bool,
    #[prost(string, tag = "3")]
    path: String,
    #[prost(string, tag = "4")]
    home: String,
    #[prost(string, optional, tag = "5")]
    parent: Option<String>,
    #[prost(message, repeated, tag = "6")]
    entries: Vec<DirEntryInfoWire>,
    #[prost(string, optional, tag = "7")]
    error: Option<String>,
}

impl WireMessage for DirResponse {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&DirResponseWire {
            id: self.id,
            ok: self.ok,
            path: self.path.clone(),
            home: self.home.clone(),
            parent: self.parent.clone(),
            entries: self.entries.iter().map(DirEntryInfo::to_wire).collect(),
            error: self.error.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: DirResponseWire = decode_proto(bytes)?;
        Ok(Self {
            id: wire.id,
            ok: wire.ok,
            path: wire.path,
            home: wire.home,
            parent: wire.parent,
            entries: wire
                .entries
                .into_iter()
                .map(DirEntryInfo::from_wire)
                .collect(),
            error: wire.error,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct FileOfferWire {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(string, tag = "2")]
    name: String,
    #[prost(uint64, tag = "3")]
    size: u64,
    #[prost(bool, tag = "4")]
    to_clipboard: bool,
    #[prost(string, tag = "5")]
    relative_path: String,
    #[prost(bool, tag = "6")]
    is_dir: bool,
    #[prost(string, tag = "7")]
    fingerprint: String,
    #[prost(string, tag = "8")]
    dest_dir: String,
}

impl WireMessage for FileOffer {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&FileOfferWire {
            id: self.id,
            name: self.name.clone(),
            size: self.size,
            to_clipboard: self.to_clipboard,
            relative_path: self.relative_path.clone(),
            is_dir: self.is_dir,
            fingerprint: self.fingerprint.clone(),
            dest_dir: self.dest_dir.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: FileOfferWire = decode_proto(bytes)?;
        Ok(Self {
            id: wire.id,
            name: wire.name,
            size: wire.size,
            to_clipboard: wire.to_clipboard,
            relative_path: wire.relative_path,
            is_dir: wire.is_dir,
            fingerprint: wire.fingerprint,
            dest_dir: wire.dest_dir,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct FileAcceptWire {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(bool, tag = "2")]
    accepted: bool,
    #[prost(string, optional, tag = "3")]
    reason: Option<String>,
    #[prost(uint64, tag = "4")]
    offset: u64,
}

impl WireMessage for FileAccept {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&FileAcceptWire {
            id: self.id,
            accepted: self.accepted,
            reason: self.reason.clone(),
            offset: self.offset,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: FileAcceptWire = decode_proto(bytes)?;
        Ok(Self {
            id: wire.id,
            accepted: wire.accepted,
            reason: wire.reason,
            offset: wire.offset,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct FileCancelWire {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(string, tag = "2")]
    reason: String,
}

impl WireMessage for FileCancel {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&FileCancelWire {
            id: self.id,
            reason: self.reason.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: FileCancelWire = decode_proto(bytes)?;
        Ok(Self {
            id: wire.id,
            reason: wire.reason,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct RemoteFileEntryWire {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(uint64, tag = "2")]
    size: u64,
    #[prost(bool, tag = "3")]
    is_dir: bool,
}

impl RemoteFileEntry {
    fn to_wire(&self) -> RemoteFileEntryWire {
        RemoteFileEntryWire {
            name: self.name.clone(),
            size: self.size,
            is_dir: self.is_dir,
        }
    }

    fn from_wire(wire: RemoteFileEntryWire) -> Self {
        Self {
            name: wire.name,
            size: wire.size,
            is_dir: wire.is_dir,
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct RemoteClipboardFilesWire {
    #[prost(uint32, tag = "1")]
    batch: u32,
    #[prost(message, repeated, tag = "2")]
    files: Vec<RemoteFileEntryWire>,
}

impl WireMessage for RemoteClipboardFiles {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&RemoteClipboardFilesWire {
            batch: self.batch,
            files: self.files.iter().map(RemoteFileEntry::to_wire).collect(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: RemoteClipboardFilesWire = decode_proto(bytes)?;
        Ok(Self {
            batch: wire.batch,
            files: wire
                .files
                .into_iter()
                .map(RemoteFileEntry::from_wire)
                .collect(),
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct FilePullRequestWire {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(uint32, tag = "2")]
    batch: u32,
    #[prost(uint32, tag = "3")]
    index: u32,
    #[prost(string, optional, tag = "4")]
    path: Option<String>,
    #[prost(uint64, tag = "5")]
    offset: u64,
    #[prost(bool, tag = "6")]
    to_clipboard: bool,
}

impl WireMessage for FilePullRequest {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&FilePullRequestWire {
            id: self.id,
            batch: self.batch,
            index: self.index,
            path: self.path.clone(),
            offset: self.offset,
            to_clipboard: self.to_clipboard,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: FilePullRequestWire = decode_proto(bytes)?;
        Ok(Self {
            id: wire.id,
            batch: wire.batch,
            index: wire.index,
            path: wire.path,
            offset: wire.offset,
            to_clipboard: wire.to_clipboard,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct DownloadStartWire {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(bool, tag = "2")]
    ok: bool,
    #[prost(string, tag = "3")]
    name: String,
    #[prost(uint64, tag = "4")]
    size: u64,
    #[prost(uint64, tag = "5")]
    offset: u64,
    #[prost(string, tag = "6")]
    relative_path: String,
    #[prost(bool, tag = "7")]
    is_dir: bool,
    #[prost(string, optional, tag = "8")]
    reason: Option<String>,
}

impl WireMessage for DownloadStart {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&DownloadStartWire {
            id: self.id,
            ok: self.ok,
            name: self.name.clone(),
            size: self.size,
            offset: self.offset,
            relative_path: self.relative_path.clone(),
            is_dir: self.is_dir,
            reason: self.reason.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: DownloadStartWire = decode_proto(bytes)?;
        Ok(Self {
            id: wire.id,
            ok: wire.ok,
            name: wire.name,
            size: wire.size,
            offset: wire.offset,
            relative_path: wire.relative_path,
            is_dir: wire.is_dir,
            reason: wire.reason,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct FileDoneWire {
    #[prost(uint32, tag = "1")]
    id: u32,
}

impl WireMessage for FileDone {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&FileDoneWire { id: self.id })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        Ok(Self {
            id: decode_proto::<FileDoneWire>(bytes)?.id,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct FileResultWire {
    #[prost(uint32, tag = "1")]
    id: u32,
    #[prost(bool, tag = "2")]
    ok: bool,
    #[prost(string, optional, tag = "3")]
    path: Option<String>,
    #[prost(string, optional, tag = "4")]
    reason: Option<String>,
}

impl WireMessage for FileResult {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&FileResultWire {
            id: self.id,
            ok: self.ok,
            path: self.path.clone(),
            reason: self.reason.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: FileResultWire = decode_proto(bytes)?;
        Ok(Self {
            id: wire.id,
            ok: wire.ok,
            path: wire.path,
            reason: wire.reason,
        })
    }
}

// ============================== 心跳 / 质量 / 隐私屏 / 系统动作 ==============================

#[derive(Clone, PartialEq, prost::Message)]
struct PingMsgWire {
    #[prost(uint64, tag = "1")]
    ts_ms: u64,
}

impl WireMessage for PingMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&PingMsgWire { ts_ms: self.ts_ms })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        Ok(Self {
            ts_ms: decode_proto::<PingMsgWire>(bytes)?.ts_ms,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct PongMsgWire {
    #[prost(uint64, tag = "1")]
    ts_ms: u64,
    #[prost(uint64, tag = "2")]
    host_ts_ms: u64,
}

impl WireMessage for PongMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&PongMsgWire {
            ts_ms: self.ts_ms,
            host_ts_ms: self.host_ts_ms,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: PongMsgWire = decode_proto(bytes)?;
        Ok(Self {
            ts_ms: wire.ts_ms,
            host_ts_ms: wire.host_ts_ms,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct TestDelayMsgWire {
    #[prost(sint64, tag = "1")]
    time: i64,
    #[prost(bool, tag = "2")]
    from_client: bool,
    #[prost(uint32, tag = "3")]
    last_delay: u32,
    #[prost(uint32, tag = "4")]
    target_bitrate: u32,
}

impl WireMessage for TestDelayMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&TestDelayMsgWire {
            time: self.time,
            from_client: self.from_client,
            last_delay: self.last_delay,
            target_bitrate: self.target_bitrate,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: TestDelayMsgWire = decode_proto(bytes)?;
        Ok(Self {
            time: wire.time,
            from_client: wire.from_client,
            last_delay: wire.last_delay,
            target_bitrate: wire.target_bitrate,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct ByeMsgWire {
    #[prost(string, tag = "1")]
    reason: String,
}

impl WireMessage for ByeMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&ByeMsgWire {
            reason: self.reason.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        Ok(Self {
            reason: decode_proto::<ByeMsgWire>(bytes)?.reason,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct QualityMsgWire {
    #[prost(uint32, tag = "1")]
    fps: u32,
    #[prost(uint32, tag = "2")]
    quality: u32,
    #[prost(uint32, optional, tag = "3")]
    scale: Option<u32>,
}

impl WireMessage for QualityMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&QualityMsgWire {
            fps: self.fps.into(),
            quality: self.quality.into(),
            scale: Some(self.scale.into()),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: QualityMsgWire = decode_proto(bytes)?;
        Ok(Self {
            fps: to_u8(wire.fps, "fps")?,
            quality: to_u8(wire.quality, "quality")?,
            scale: match wire.scale {
                Some(v) => to_u8(v, "scale")?,
                None => crate::message::default_quality_scale(),
            },
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct PrivacyMsgWire {
    #[prost(bool, tag = "1")]
    enabled: bool,
    #[prost(bool, tag = "2")]
    lock_input: bool,
    #[prost(int32, tag = "3")]
    mode: i32,
    #[prost(bool, tag = "4")]
    input_locked: bool,
    #[prost(string, tag = "5")]
    message: String,
}

impl WireMessage for PrivacyMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&PrivacyMsgWire {
            enabled: self.enabled,
            lock_input: self.lock_input,
            mode: self.mode.into(),
            input_locked: self.input_locked,
            message: self.message.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: PrivacyMsgWire = decode_proto(bytes)?;
        Ok(Self {
            enabled: wire.enabled,
            lock_input: wire.lock_input,
            mode: enum_from_i32(wire.mode, "mode")?,
            input_locked: wire.input_locked,
            message: wire.message,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct SystemActionMsgWire {
    #[prost(int32, tag = "1")]
    action: i32,
    #[prost(bool, tag = "2")]
    ok: bool,
    #[prost(string, optional, tag = "3")]
    error: Option<String>,
}

impl WireMessage for SystemActionMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&SystemActionMsgWire {
            action: self.action.into(),
            ok: self.ok,
            error: self.error.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: SystemActionMsgWire = decode_proto(bytes)?;
        Ok(Self {
            action: enum_from_i32(wire.action, "action")?,
            ok: wire.ok,
            error: wire.error,
        })
    }
}

// ============================== 切换控制端 / 音频 / 语音 / 光标 ==============================

#[derive(Clone, PartialEq, prost::Message)]
struct SwitchSidesMsgWire {
    #[prost(string, tag = "1")]
    uuid: String,
    #[prost(uint32, tag = "2")]
    control_port: u32,
}

impl WireMessage for SwitchSidesMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&SwitchSidesMsgWire {
            uuid: self.uuid.clone(),
            control_port: self.control_port.into(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: SwitchSidesMsgWire = decode_proto(bytes)?;
        Ok(Self {
            uuid: wire.uuid,
            control_port: to_u16(wire.control_port, "control_port")?,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct AudioFormatMsgWire {
    #[prost(uint32, tag = "1")]
    sample_rate: u32,
    #[prost(uint32, tag = "2")]
    channels: u32,
}

impl WireMessage for AudioFormatMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&AudioFormatMsgWire {
            sample_rate: self.sample_rate,
            channels: self.channels.into(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: AudioFormatMsgWire = decode_proto(bytes)?;
        Ok(Self {
            sample_rate: wire.sample_rate,
            channels: to_u16(wire.channels, "channels")?,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct AudioControlMsgWire {
    #[prost(bool, tag = "1")]
    enabled: bool,
}

impl WireMessage for AudioControlMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&AudioControlMsgWire {
            enabled: self.enabled,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        Ok(Self {
            enabled: decode_proto::<AudioControlMsgWire>(bytes)?.enabled,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct SessionOptionMsgWire {
    #[prost(bool, optional, tag = "1")]
    lock_after_session_end: Option<bool>,
    #[prost(bool, optional, tag = "2")]
    show_my_cursor: Option<bool>,
    #[prost(bool, optional, tag = "3")]
    block_input: Option<bool>,
    #[prost(bool, optional, tag = "4")]
    follow_remote_cursor: Option<bool>,
    #[prost(bool, optional, tag = "5")]
    follow_remote_window: Option<bool>,
}

impl WireMessage for SessionOptionMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&SessionOptionMsgWire {
            lock_after_session_end: self.lock_after_session_end,
            show_my_cursor: self.show_my_cursor,
            block_input: self.block_input,
            follow_remote_cursor: self.follow_remote_cursor,
            follow_remote_window: self.follow_remote_window,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire = decode_proto::<SessionOptionMsgWire>(bytes)?;
        Ok(Self {
            lock_after_session_end: wire.lock_after_session_end,
            show_my_cursor: wire.show_my_cursor,
            block_input: wire.block_input,
            follow_remote_cursor: wire.follow_remote_cursor,
            follow_remote_window: wire.follow_remote_window,
        })
    }
}

/// 线上格式对齐 RustDesk `Misc.follow_current_display`：字段 1 为目标显示器序号。
#[derive(Clone, PartialEq, prost::Message)]
struct FollowCurrentDisplayMsgWire {
    #[prost(uint32, tag = "1")]
    display: u32,
}

impl WireMessage for FollowCurrentDisplayMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&FollowCurrentDisplayMsgWire {
            display: self.display,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire = decode_proto::<FollowCurrentDisplayMsgWire>(bytes)?;
        Ok(Self {
            display: wire.display,
        })
    }
}

/// 线上格式对齐 RustDesk `BackNotification`：字段 2 为阻止输入状态枚举，字段 3 为补充说明。
#[derive(Clone, PartialEq, prost::Message)]
struct BackNotificationMsgWire {
    #[prost(uint32, tag = "2")]
    block_input_state: u32,
    #[prost(string, tag = "3")]
    details: String,
}

impl WireMessage for BackNotificationMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&BackNotificationMsgWire {
            block_input_state: self.block_input_state.as_u32(),
            details: self.details.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire = decode_proto::<BackNotificationMsgWire>(bytes)?;
        let block_input_state = BlockInputState::from_u32(wire.block_input_state)
            .ok_or_else(|| field_error("block_input_state", wire.block_input_state))?;
        Ok(Self {
            block_input_state,
            details: wire.details,
        })
    }
}

/// 线上格式对齐 RustDesk `ToggleVirtualDisplay`：字段 1 为显示器序号，字段 2 为开关；
/// 字段 3/4/5 为本实现的回执扩展（成功、操作后数量、错误说明）。
#[derive(Clone, PartialEq, prost::Message)]
struct VirtualDisplayMsgWire {
    #[prost(int32, tag = "1")]
    display: i32,
    #[prost(bool, tag = "2")]
    on: bool,
    #[prost(bool, tag = "3")]
    ok: bool,
    #[prost(uint32, tag = "4")]
    count: u32,
    #[prost(string, tag = "5")]
    error: String,
}

impl WireMessage for VirtualDisplayMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&VirtualDisplayMsgWire {
            display: self.display,
            on: self.on,
            ok: self.ok,
            count: self.count,
            error: self.error.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire = decode_proto::<VirtualDisplayMsgWire>(bytes)?;
        Ok(Self {
            display: wire.display,
            on: wire.on,
            ok: wire.ok,
            count: wire.count,
            error: wire.error,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct SelectedSidMsgWire {
    #[prost(uint32, tag = "1")]
    sid: u32,
}

impl WireMessage for crate::SelectedSidMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&SelectedSidMsgWire { sid: self.sid })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: SelectedSidMsgWire = decode_proto(bytes)?;
        Ok(Self { sid: wire.sid })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct VoiceCallRequestMsgWire {
    #[prost(bool, tag = "1")]
    is_connect: bool,
    #[prost(sint64, tag = "2")]
    req_timestamp: i64,
}

impl WireMessage for VoiceCallRequestMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&VoiceCallRequestMsgWire {
            is_connect: self.is_connect,
            req_timestamp: self.req_timestamp,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: VoiceCallRequestMsgWire = decode_proto(bytes)?;
        Ok(Self {
            is_connect: wire.is_connect,
            req_timestamp: wire.req_timestamp,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct VoiceCallResponseMsgWire {
    #[prost(bool, tag = "1")]
    accepted: bool,
    #[prost(sint64, tag = "2")]
    req_timestamp: i64,
    #[prost(sint64, tag = "3")]
    ack_timestamp: i64,
}

impl WireMessage for VoiceCallResponseMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&VoiceCallResponseMsgWire {
            accepted: self.accepted,
            req_timestamp: self.req_timestamp,
            ack_timestamp: self.ack_timestamp,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: VoiceCallResponseMsgWire = decode_proto(bytes)?;
        Ok(Self {
            accepted: wire.accepted,
            req_timestamp: wire.req_timestamp,
            ack_timestamp: wire.ack_timestamp,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct CursorPositionMsgWire {
    #[prost(sint32, tag = "1")]
    x: i32,
    #[prost(sint32, tag = "2")]
    y: i32,
    #[prost(bool, optional, tag = "3")]
    visible: Option<bool>,
}

impl WireMessage for CursorPositionMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&CursorPositionMsgWire {
            x: self.x,
            y: self.y,
            visible: Some(self.visible),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: CursorPositionMsgWire = decode_proto(bytes)?;
        Ok(Self {
            x: wire.x,
            y: wire.y,
            visible: wire.visible.unwrap_or(true),
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct CursorDataMsgWire {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(uint32, tag = "2")]
    width: u32,
    #[prost(uint32, tag = "3")]
    height: u32,
    #[prost(uint32, tag = "4")]
    hot_x: u32,
    #[prost(uint32, tag = "5")]
    hot_y: u32,
    #[prost(bytes = "vec", tag = "6")]
    rgba: Vec<u8>,
}

impl WireMessage for CursorDataMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        encode_proto(&CursorDataMsgWire {
            id: self.id,
            width: self.width,
            height: self.height,
            hot_x: self.hot_x,
            hot_y: self.hot_y,
            rgba: self.rgba.clone(),
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: CursorDataMsgWire = decode_proto(bytes)?;
        Ok(Self {
            id: wire.id,
            width: wire.width,
            height: wire.height,
            hot_x: wire.hot_x,
            hot_y: wire.hot_y,
            rgba: wire.rgba,
        })
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct VideoCodecUpdateMsgWire {
    #[prost(uint32, repeated, tag = "1")]
    codecs: Vec<u32>,
    /// 是否启用 4:4:4 真彩色（兼容旧端：缺省 false）
    #[prost(bool, tag = "2")]
    prefer_i444: bool,
}

impl WireMessage for VideoCodecUpdateMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        if !self.is_valid() {
            return Err(ProtocolError::Protobuf(
                "VideoCodecUpdate 候选编码列表非法".to_string(),
            ));
        }
        encode_proto(&VideoCodecUpdateMsgWire {
            codecs: self
                .codecs
                .iter()
                .map(|codec| u32::from(codec.code()))
                .collect(),
            prefer_i444: self.prefer_i444,
        })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: VideoCodecUpdateMsgWire = decode_proto(bytes)?;
        if wire.codecs.len() > VideoCodecUpdateMsg::MAX_CODECS {
            return Err(ProtocolError::Protobuf(
                "VideoCodecUpdate 候选编码列表超过上限".to_string(),
            ));
        }
        let mut codecs = Vec::with_capacity(wire.codecs.len());
        for value in wire.codecs {
            let raw = to_u8(value, "codec")?;
            let codec = VideoCodecKind::from_code(raw)
                .map_err(|_| ProtocolError::Protobuf(format!("字段 codec 的取值非法: {value}")))?;
            codecs.push(codec);
        }
        let msg = Self {
            codecs,
            prefer_i444: wire.prefer_i444,
        };
        if !msg.is_valid() {
            return Err(ProtocolError::Protobuf(
                "VideoCodecUpdate 候选编码列表非法".to_string(),
            ));
        }
        Ok(msg)
    }
}

// ============================== 远程终端 ==============================

#[derive(Clone, PartialEq, prost::Message)]
struct OpenTerminalWire {
    #[prost(int32, tag = "1")]
    terminal_id: i32,
    #[prost(uint32, tag = "2")]
    rows: u32,
    #[prost(uint32, tag = "3")]
    cols: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ResizeTerminalWire {
    #[prost(int32, tag = "1")]
    terminal_id: i32,
    #[prost(uint32, tag = "2")]
    rows: u32,
    #[prost(uint32, tag = "3")]
    cols: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct TerminalDataWire {
    #[prost(int32, tag = "1")]
    terminal_id: i32,
    #[prost(bytes = "vec", tag = "2")]
    data: Vec<u8>,
    #[prost(bool, tag = "3")]
    compressed: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
struct CloseTerminalWire {
    #[prost(int32, tag = "1")]
    terminal_id: i32,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum TerminalActionUnion {
    #[prost(message, tag = "1")]
    Open(OpenTerminalWire),
    #[prost(message, tag = "2")]
    Data(TerminalDataWire),
    #[prost(message, tag = "3")]
    Resize(ResizeTerminalWire),
    #[prost(message, tag = "4")]
    Close(CloseTerminalWire),
}

#[derive(Clone, PartialEq, prost::Message)]
struct TerminalActionWire {
    #[prost(oneof = "TerminalActionUnion", tags = "1, 2, 3, 4")]
    union: Option<TerminalActionUnion>,
}

impl WireMessage for TerminalActionMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        let union = match self {
            Self::Open(open) => TerminalActionUnion::Open(OpenTerminalWire {
                terminal_id: open.terminal_id,
                rows: open.rows,
                cols: open.cols,
            }),
            Self::Data(data) => TerminalActionUnion::Data(TerminalDataWire {
                terminal_id: data.terminal_id,
                data: data.data.clone(),
                compressed: data.compressed,
            }),
            Self::Resize(resize) => TerminalActionUnion::Resize(ResizeTerminalWire {
                terminal_id: resize.terminal_id,
                rows: resize.rows,
                cols: resize.cols,
            }),
            Self::Close(close) => TerminalActionUnion::Close(CloseTerminalWire {
                terminal_id: close.terminal_id,
            }),
        };
        encode_proto(&TerminalActionWire { union: Some(union) })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: TerminalActionWire = decode_proto(bytes)?;
        match wire.union {
            Some(TerminalActionUnion::Open(open)) => Ok(Self::Open(OpenTerminal {
                terminal_id: open.terminal_id,
                rows: open.rows,
                cols: open.cols,
            })),
            Some(TerminalActionUnion::Data(data)) => Ok(Self::Data(TerminalData {
                terminal_id: data.terminal_id,
                data: data.data,
                compressed: data.compressed,
            })),
            Some(TerminalActionUnion::Resize(resize)) => Ok(Self::Resize(ResizeTerminal {
                terminal_id: resize.terminal_id,
                rows: resize.rows,
                cols: resize.cols,
            })),
            Some(TerminalActionUnion::Close(close)) => Ok(Self::Close(CloseTerminal {
                terminal_id: close.terminal_id,
            })),
            None => Err(ProtocolError::Protobuf(
                "TerminalAction 缺少 union 字段".to_string(),
            )),
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
struct TerminalOpenedWire {
    #[prost(int32, tag = "1")]
    terminal_id: i32,
    #[prost(bool, tag = "2")]
    success: bool,
    #[prost(string, tag = "3")]
    message: String,
    #[prost(uint32, tag = "4")]
    pid: u32,
    #[prost(string, tag = "5")]
    service_id: String,
    #[prost(int32, repeated, tag = "6")]
    persistent_sessions: Vec<i32>,
    #[prost(bool, tag = "7")]
    replay_terminal_output: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
struct TerminalClosedWire {
    #[prost(int32, tag = "1")]
    terminal_id: i32,
    #[prost(int32, tag = "2")]
    exit_code: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct TerminalErrorWire {
    #[prost(int32, tag = "1")]
    terminal_id: i32,
    #[prost(string, tag = "2")]
    message: String,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum TerminalResponseUnion {
    #[prost(message, tag = "1")]
    Opened(TerminalOpenedWire),
    #[prost(message, tag = "2")]
    Data(TerminalDataWire),
    #[prost(message, tag = "3")]
    Closed(TerminalClosedWire),
    #[prost(message, tag = "4")]
    Error(TerminalErrorWire),
}

#[derive(Clone, PartialEq, prost::Message)]
struct TerminalResponseWire {
    #[prost(oneof = "TerminalResponseUnion", tags = "1, 2, 3, 4")]
    union: Option<TerminalResponseUnion>,
}

impl WireMessage for TerminalResponseMsg {
    fn encode_protobuf(&self) -> Result<Vec<u8>, ProtocolError> {
        let union = match self {
            Self::Opened(opened) => TerminalResponseUnion::Opened(TerminalOpenedWire {
                terminal_id: opened.terminal_id,
                success: opened.success,
                message: opened.message.clone(),
                pid: opened.pid,
                service_id: opened.service_id.clone(),
                persistent_sessions: opened.persistent_sessions.clone(),
                replay_terminal_output: opened.replay_terminal_output,
            }),
            Self::Data(data) => TerminalResponseUnion::Data(TerminalDataWire {
                terminal_id: data.terminal_id,
                data: data.data.clone(),
                compressed: data.compressed,
            }),
            Self::Closed(closed) => TerminalResponseUnion::Closed(TerminalClosedWire {
                terminal_id: closed.terminal_id,
                exit_code: closed.exit_code,
            }),
            Self::Error(error) => TerminalResponseUnion::Error(TerminalErrorWire {
                terminal_id: error.terminal_id,
                message: error.message.clone(),
            }),
        };
        encode_proto(&TerminalResponseWire { union: Some(union) })
    }

    fn decode_protobuf(bytes: &[u8]) -> Result<Self, ProtocolError> {
        let wire: TerminalResponseWire = decode_proto(bytes)?;
        match wire.union {
            Some(TerminalResponseUnion::Opened(opened)) => Ok(Self::Opened(TerminalOpened {
                terminal_id: opened.terminal_id,
                success: opened.success,
                message: opened.message,
                pid: opened.pid,
                service_id: opened.service_id,
                persistent_sessions: opened.persistent_sessions,
                replay_terminal_output: opened.replay_terminal_output,
            })),
            Some(TerminalResponseUnion::Data(data)) => Ok(Self::Data(TerminalData {
                terminal_id: data.terminal_id,
                data: data.data,
                compressed: data.compressed,
            })),
            Some(TerminalResponseUnion::Closed(closed)) => Ok(Self::Closed(TerminalClosed {
                terminal_id: closed.terminal_id,
                exit_code: closed.exit_code,
            })),
            Some(TerminalResponseUnion::Error(error)) => Ok(Self::Error(TerminalError {
                terminal_id: error.terminal_id,
                message: error.message,
            })),
            None => Err(ProtocolError::Protobuf(
                "TerminalResponse 缺少 union 字段".to_string(),
            )),
        }
    }
}
