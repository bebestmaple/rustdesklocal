//! 线上分帧格式与帧类型定义。
//!
//! 每一帧的线上格式为：
//!
//! ```text
//! +----------------------+------------+---------------------+
//! | u32 大端 长度(=1+N)  | u8 帧类型  | N 字节负载 (payload) |
//! +----------------------+------------+---------------------+
//! ```
//!
//! 长度字段包含 1 字节的帧类型字节，不包含长度字段自身（4 字节）。
//! 视频帧的负载是二进制结构，其余控制消息的负载均为 protobuf 二进制消息。

use std::fmt;

/// 协议版本号（主控端与被控端必须一致）。
pub const PROTOCOL_VERSION: u32 = 1;
/// 默认控制端口（TCP）。
pub const DEFAULT_CONTROL_PORT: u16 = 21118;
/// 默认局域网发现端口（UDP）。
pub const DEFAULT_DISCOVERY_PORT: u16 = 21117;
/// 单帧最大长度（含 1 字节帧类型），防止恶意超长帧耗尽内存（16 MiB）。
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
/// 帧头长度：4 字节长度 + 1 字节帧类型。
pub const FRAME_HEADER_LEN: usize = 5;

/// 帧类型枚举（线上以 u8 表示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameKind {
    /// 服务端 -> 客户端：认证挑战（含随机数）
    Challenge = 1,
    /// 客户端 -> 服务端：认证请求（含 HMAC 响应）
    Auth = 2,
    /// 服务端 -> 客户端：认证结果
    AuthResult = 3,
    /// 服务端 -> 客户端：屏幕视频帧（JPEG）
    VideoFrame = 4,
    /// 客户端 -> 服务端：键鼠输入事件
    Input = 5,
    // 原 6/19/24 为已移除的单格式剪贴板帧，编号保留空缺，统一使用 47 MultiClipboards。
    /// 客户端 -> 服务端：心跳探测
    Ping = 7,
    /// 服务端 -> 客户端：心跳应答
    Pong = 8,
    /// 双向：主动断开
    Bye = 9,
    /// 客户端 -> 服务端：画质/帧率调整
    Quality = 10,
    /// 双向：隐私屏开关（主控端请求开启/关闭，被控端回发实际生效状态）
    Privacy = 11,
    /// 客户端 -> 服务端：发送文件前的元数据
    FileOffer = 12,
    /// 服务端 -> 客户端：是否接受本次文件传输
    FileAccept = 13,
    /// 客户端 -> 服务端 / 服务端 -> 客户端：文件数据块（二进制：`id(4,BE) + flags(1) + 数据`，128 KiB 分块）
    FileChunk = 14,
    /// 客户端 -> 服务端：文件数据发送完毕
    FileDone = 15,
    /// 服务端 -> 客户端：文件接收结果
    FileResult = 16,
    /// 客户端 -> 服务端：把本轮已接收的文件写入被控端剪贴板（空负载），用于“复制文件 → 远端粘贴”
    ClipboardFiles = 17,
    /// 双向：多显示器切换请求/当前显示器信息
    Display = 18,
    /// 双向：取消正在进行的文件传输
    FileCancel = 20,
    /// 客户端 -> 服务端：请求下载被控端文件（远端剪贴板文件或指定路径）
    FilePull = 21,
    /// 服务端 -> 客户端：下载开始确认（含大小与断点偏移）
    DownloadStart = 22,
    /// 服务端 -> 客户端：被控端剪贴板中出现了文件列表（可用于拉取）
    ClipboardRemoteFiles = 23,
    /// 客户端 -> 服务端：独立文件管理器的目录/文件操作请求
    DirRequest = 25,
    /// 服务端 -> 客户端：目录/文件操作结果
    DirResponse = 26,
    /// 双向：会话文字聊天消息（参照 RustDesk 文字聊天）
    Chat = 27,
    // 原 28/29/30/31 为已移除的旧端口转发帧，统一使用 52 PortForwardChannel（参照 RustDesk PortForwardChannel）。
    /// 双向：远程系统快捷动作（Ctrl+Alt+Del / 锁定 / 重启）及其执行结果
    SystemAction = 32,
    /// 服务端 -> 客户端：远程音频格式（Opus 采样率与声道数）
    AudioFormat = 33,
    /// 服务端 -> 客户端：Opus 音频帧（二进制负载）
    AudioFrame = 34,
    /// 客户端 -> 服务端：远程音频开关（对应 RustDesk 的 disable-audio 选项）
    AudioControl = 35,
    /// 客户端 -> 服务端：切换控制端请求（携带一次性切换 UUID 与本机控制端口）
    SwitchSides = 36,
    /// 服务端（新控制端）-> 客户端（原控制端）：请求切回控制端（空负载）
    SwitchBack = 37,
    /// 双向：延迟探针（被控端发送，主控端原样回显，用于视频 QoS 测量队列延迟）
    TestDelay = 38,
    /// 客户端 -> 服务端：会话选项更新（可随会话中途切换）
    SessionOption = 39,
    /// 双向：语音通话请求/关闭（参照 RustDesk VoiceCallRequest）
    VoiceCallRequest = 40,
    /// 双向：语音通话应答（参照 RustDesk VoiceCallResponse）
    VoiceCallResponse = 41,
    /// 服务端 -> 客户端：远端鼠标光标位置与可见性（虚拟桌面坐标）
    CursorPosition = 42,
    /// 服务端 -> 客户端：远端鼠标光标形状（按 id 缓存，参照 RustDesk CursorData）
    CursorData = 43,
    /// 双向：大剪贴板 MultiClipboards 分块（二进制：`id(4,BE)+seq(4,BE)+total(4,BE)+数据块`）
    ClipboardChunk = 44,
    /// 服务端 -> 客户端：显示器/摄像头列表变化推送（热插拔自动刷新）
    DisplayList = 45,
    /// 服务端 -> 客户端：会话权限实时变更推送（参照 RustDesk 的 PermissionInfo）
    PermissionInfo = 46,
    /// 双向：一次同步剪贴板中同时存在的全部格式（参照 RustDesk 的 MultiClipboards）
    MultiClipboards = 47,
    /// 客户端 -> 服务端：请求后续视频帧回退到 JPEG（主控端非 JPEG 解码失败时发送，空负载）
    VideoCodecRequest = 48,
    /// 客户端 -> 服务端：会话内更新视频编解码器候选顺序（参照 RustDesk 的 `codec-preference`
    /// 会话内切换，被控端立即重建编码器并继续推流）
    VideoCodecUpdate = 49,
    /// 客户端 -> 服务端：远程终端操作（打开/输入/调整尺寸/关闭，参照 RustDesk TerminalAction）
    TerminalAction = 50,
    /// 服务端 -> 客户端：远程终端响应（已打开/输出数据/已关闭/错误，参照 RustDesk TerminalResponse）
    TerminalResponse = 51,
    /// 双向：端口转发多路复用通道帧（参照 RustDesk PortForwardChannel，单帧 oneof）
    PortForwardChannel = 52,
    /// 服务端 -> 客户端：后台操作结果通知（参照 RustDesk BackNotification，当前用于阻止用户输入回执）
    BackNotification = 53,
    /// 双向：切换虚拟显示器（参照 RustDesk ToggleVirtualDisplay；`display=-1` 表示拔出全部）
    VirtualDisplay = 54,
    /// 客户端 -> 服务端：选择要共享的 Windows 登录会话（参照 RustDesk `Misc.selected_sid`）
    SelectedSid = 55,
    /// 服务端 -> 客户端：跟随远端显示器切换提示（参照 RustDesk `Misc.follow_current_display`，
    /// 用于“跟随远端光标/跟随远端窗口焦点”）
    FollowCurrentDisplay = 56,
}

impl FrameKind {
    /// 从线上字节还原帧类型，未知值返回 `None`。
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Challenge),
            2 => Some(Self::Auth),
            3 => Some(Self::AuthResult),
            4 => Some(Self::VideoFrame),
            5 => Some(Self::Input),
            7 => Some(Self::Ping),
            8 => Some(Self::Pong),
            9 => Some(Self::Bye),
            10 => Some(Self::Quality),
            11 => Some(Self::Privacy),
            12 => Some(Self::FileOffer),
            13 => Some(Self::FileAccept),
            14 => Some(Self::FileChunk),
            15 => Some(Self::FileDone),
            16 => Some(Self::FileResult),
            17 => Some(Self::ClipboardFiles),
            18 => Some(Self::Display),
            20 => Some(Self::FileCancel),
            21 => Some(Self::FilePull),
            22 => Some(Self::DownloadStart),
            23 => Some(Self::ClipboardRemoteFiles),
            25 => Some(Self::DirRequest),
            26 => Some(Self::DirResponse),
            27 => Some(Self::Chat),
            32 => Some(Self::SystemAction),
            33 => Some(Self::AudioFormat),
            34 => Some(Self::AudioFrame),
            35 => Some(Self::AudioControl),
            36 => Some(Self::SwitchSides),
            37 => Some(Self::SwitchBack),
            38 => Some(Self::TestDelay),
            39 => Some(Self::SessionOption),
            40 => Some(Self::VoiceCallRequest),
            41 => Some(Self::VoiceCallResponse),
            42 => Some(Self::CursorPosition),
            43 => Some(Self::CursorData),
            44 => Some(Self::ClipboardChunk),
            45 => Some(Self::DisplayList),
            46 => Some(Self::PermissionInfo),
            47 => Some(Self::MultiClipboards),
            48 => Some(Self::VideoCodecRequest),
            49 => Some(Self::VideoCodecUpdate),
            50 => Some(Self::TerminalAction),
            51 => Some(Self::TerminalResponse),
            52 => Some(Self::PortForwardChannel),
            53 => Some(Self::BackNotification),
            54 => Some(Self::VirtualDisplay),
            55 => Some(Self::SelectedSid),
            56 => Some(Self::FollowCurrentDisplay),
            _ => None,
        }
    }

    /// 转为线上字节。
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// 协议层错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// 未知的帧类型字节
    UnknownFrameKind(u8),
    /// 帧长度超过上限
    FrameTooLarge(usize),
    /// 帧长度为 0（非法）
    EmptyFrame,
    /// 数据不完整
    Truncated,
    /// protobuf 编解码失败
    Protobuf(String),
    /// 十六进制字符串非法
    InvalidHex,
    /// 视频帧负载格式不正确
    InvalidVideoPayload,
    /// 文件块负载不完整或格式错误
    InvalidFileChunk,
    /// 设备码格式不正确
    InvalidDeviceId(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownFrameKind(v) => write!(f, "未知的帧类型: {v}"),
            Self::FrameTooLarge(n) => write!(f, "帧长度超出上限: {n} 字节"),
            Self::EmptyFrame => write!(f, "帧长度为 0"),
            Self::Truncated => write!(f, "帧数据不完整"),
            Self::Protobuf(msg) => write!(f, "protobuf 编解码失败: {msg}"),
            Self::InvalidHex => write!(f, "非法的小写十六进制字符串"),
            Self::InvalidVideoPayload => write!(f, "视频帧负载不完整或格式错误"),
            Self::InvalidFileChunk => write!(f, "文件块负载不完整或格式错误"),
            Self::InvalidDeviceId(s) => write!(f, "设备码格式不正确: {s}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// 将一帧编码为线上字节（长度前缀 + 类型 + 负载）。
pub fn encode_frame(kind: FrameKind, payload: &[u8]) -> Vec<u8> {
    let total = payload.len() + 1;
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.extend_from_slice(&(total as u32).to_be_bytes());
    out.push(kind.as_u8());
    out.extend_from_slice(payload);
    out
}

/// 解析一段“恰好是一帧”的完整字节，返回 `(帧类型, 负载)`。
pub fn decode_frame(bytes: &[u8]) -> Result<(FrameKind, Vec<u8>), ProtocolError> {
    let mut decoder = FrameDecoder::new();
    decoder.feed(bytes);
    match decoder.next_frame()? {
        Some(frame) => Ok(frame),
        None => Err(ProtocolError::Truncated),
    }
}

/// 增量帧解码器：可把任意切分的字节流喂入，逐帧取出。
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    max_len: usize,
}

impl FrameDecoder {
    /// 使用默认最大帧长度创建解码器。
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            max_len: MAX_FRAME_LEN,
        }
    }

    /// 使用自定义最大帧长度创建解码器（便于测试超长帧拒绝逻辑）。
    pub fn with_max_len(max_len: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_len,
        }
    }

    /// 追加新到达的字节。
    pub fn feed(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// 当前缓冲区中尚未消费的字节数。
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// 尝试取出一帧。
    ///
    /// - 数据不足时返回 `Ok(None)`，等待更多字节；
    /// - 遇到非法帧类型或超长帧时返回错误（调用方应断开连接）。
    pub fn next_frame(&mut self) -> Result<Option<(FrameKind, Vec<u8>)>, ProtocolError> {
        if self.buf.len() < 4 {
            return Ok(None);
        }
        let total =
            u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
        if total == 0 {
            return Err(ProtocolError::EmptyFrame);
        }
        if total > self.max_len {
            return Err(ProtocolError::FrameTooLarge(total));
        }
        if self.buf.len() < 4 + total {
            return Ok(None);
        }
        let kind =
            FrameKind::from_u8(self.buf[4]).ok_or(ProtocolError::UnknownFrameKind(self.buf[4]))?;
        let payload = self.buf[5..4 + total].to_vec();
        self.buf.drain(..4 + total);
        Ok(Some((kind, payload)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 帧类型字节往返转换() {
        for kind in [
            FrameKind::Challenge,
            FrameKind::Auth,
            FrameKind::AuthResult,
            FrameKind::VideoFrame,
            FrameKind::Input,
            FrameKind::Ping,
            FrameKind::Pong,
            FrameKind::Bye,
            FrameKind::Quality,
            FrameKind::Privacy,
            FrameKind::FileOffer,
            FrameKind::FileAccept,
            FrameKind::FileChunk,
            FrameKind::FileDone,
            FrameKind::FileResult,
            FrameKind::ClipboardFiles,
            FrameKind::Display,
            FrameKind::FileCancel,
            FrameKind::FilePull,
            FrameKind::DownloadStart,
            FrameKind::ClipboardRemoteFiles,
            FrameKind::DirRequest,
            FrameKind::DirResponse,
            FrameKind::Chat,
            FrameKind::SystemAction,
            FrameKind::AudioFormat,
            FrameKind::AudioFrame,
            FrameKind::AudioControl,
            FrameKind::SwitchSides,
            FrameKind::SwitchBack,
            FrameKind::TestDelay,
            FrameKind::SessionOption,
            FrameKind::VoiceCallRequest,
            FrameKind::VoiceCallResponse,
            FrameKind::CursorPosition,
            FrameKind::CursorData,
            FrameKind::ClipboardChunk,
            FrameKind::DisplayList,
            FrameKind::PermissionInfo,
            FrameKind::MultiClipboards,
            FrameKind::VideoCodecRequest,
            FrameKind::VideoCodecUpdate,
            FrameKind::TerminalAction,
            FrameKind::TerminalResponse,
            FrameKind::PortForwardChannel,
            FrameKind::BackNotification,
            FrameKind::VirtualDisplay,
            FrameKind::SelectedSid,
            FrameKind::FollowCurrentDisplay,
        ] {
            assert_eq!(FrameKind::from_u8(kind.as_u8()), Some(kind));
        }
        assert_eq!(FrameKind::from_u8(0), None);
        // 已删除的旧单格式剪贴板帧类型必须被拒绝
        assert_eq!(FrameKind::from_u8(6), None);
        assert_eq!(FrameKind::from_u8(19), None);
        assert_eq!(FrameKind::from_u8(24), None);
        // 已删除的旧端口转发帧类型必须被拒绝
        assert_eq!(FrameKind::from_u8(28), None);
        assert_eq!(FrameKind::from_u8(29), None);
        assert_eq!(FrameKind::from_u8(30), None);
        assert_eq!(FrameKind::from_u8(31), None);
        assert_eq!(FrameKind::from_u8(255), None);
    }

    #[test]
    fn 编码后的线上布局符合约定() {
        let bytes = encode_frame(FrameKind::Ping, b"abc");
        // 长度字段 = 1(类型) + 3(负载) = 4
        assert_eq!(&bytes[..4], &[0, 0, 0, 4]);
        assert_eq!(bytes[4], FrameKind::Ping.as_u8());
        assert_eq!(&bytes[5..], b"abc");
        assert_eq!(bytes.len(), FRAME_HEADER_LEN + 3);
    }

    #[test]
    fn 空负载帧往返() {
        let bytes = encode_frame(FrameKind::Bye, b"");
        assert_eq!(&bytes[..4], &[0, 0, 0, 1]);
        let (kind, payload) = decode_frame(&bytes).unwrap();
        assert_eq!(kind, FrameKind::Bye);
        assert!(payload.is_empty());
    }

    #[test]
    fn 二进制负载完整保留() {
        let payload: Vec<u8> = (0..=255u8).collect();
        let bytes = encode_frame(FrameKind::VideoFrame, &payload);
        let (kind, decoded) = decode_frame(&bytes).unwrap();
        assert_eq!(kind, FrameKind::VideoFrame);
        assert_eq!(decoded, payload);
    }

    #[test]
    fn 增量解码一字节一字节喂入() {
        let bytes = encode_frame(FrameKind::Input, b"{\"x\":1}");
        let mut decoder = FrameDecoder::new();
        let mut got = None;
        for b in &bytes {
            decoder.feed(std::slice::from_ref(b));
            if let Some(frame) = decoder.next_frame().unwrap() {
                got = Some(frame);
            }
        }
        assert_eq!(got, Some((FrameKind::Input, b"{\"x\":1}".to_vec())));
        assert_eq!(decoder.buffered_len(), 0);
    }

    #[test]
    fn 粘包时逐帧取出() {
        let mut stream = Vec::new();
        stream.extend_from_slice(&encode_frame(FrameKind::Ping, b"1"));
        stream.extend_from_slice(&encode_frame(FrameKind::Pong, b"22"));
        stream.extend_from_slice(&encode_frame(FrameKind::Bye, b""));
        let mut decoder = FrameDecoder::new();
        decoder.feed(&stream);
        assert_eq!(
            decoder.next_frame().unwrap(),
            Some((FrameKind::Ping, b"1".to_vec()))
        );
        assert_eq!(
            decoder.next_frame().unwrap(),
            Some((FrameKind::Pong, b"22".to_vec()))
        );
        assert_eq!(
            decoder.next_frame().unwrap(),
            Some((FrameKind::Bye, Vec::new()))
        );
        assert_eq!(decoder.next_frame().unwrap(), None);
        assert_eq!(decoder.buffered_len(), 0);
    }

    #[test]
    fn 数据不足时返回未就绪() {
        let bytes = encode_frame(FrameKind::Ping, b"hello");
        let mut decoder = FrameDecoder::new();
        decoder.feed(&bytes[..4]);
        assert_eq!(decoder.next_frame().unwrap(), None);
        decoder.feed(&bytes[4..7]);
        assert_eq!(decoder.next_frame().unwrap(), None);
        decoder.feed(&bytes[7..]);
        assert_eq!(
            decoder.next_frame().unwrap(),
            Some((FrameKind::Ping, b"hello".to_vec()))
        );
    }

    #[test]
    fn 未知帧类型被拒绝() {
        let mut bytes = encode_frame(FrameKind::Ping, b"");
        bytes[4] = 99;
        assert_eq!(
            decode_frame(&bytes),
            Err(ProtocolError::UnknownFrameKind(99))
        );
    }

    #[test]
    fn 超长帧被拒绝() {
        let mut decoder = FrameDecoder::with_max_len(16);
        // 声明长度 17，超过 max_len=16
        decoder.feed(&17u32.to_be_bytes());
        assert_eq!(decoder.next_frame(), Err(ProtocolError::FrameTooLarge(17)));
    }

    #[test]
    fn 零长度帧被拒绝() {
        let mut decoder = FrameDecoder::new();
        decoder.feed(&0u32.to_be_bytes());
        assert_eq!(decoder.next_frame(), Err(ProtocolError::EmptyFrame));
    }

    #[test]
    fn 恰好等于上限的帧被接受() {
        let payload = vec![7u8; 15];
        let bytes = encode_frame(FrameKind::Ping, &payload); // total = 16
        let mut decoder = FrameDecoder::with_max_len(16);
        decoder.feed(&bytes);
        assert_eq!(
            decoder.next_frame().unwrap(),
            Some((FrameKind::Ping, payload))
        );
    }

    #[test]
    fn 错误类型显示文本非空() {
        let errs = [
            ProtocolError::UnknownFrameKind(9),
            ProtocolError::FrameTooLarge(10),
            ProtocolError::EmptyFrame,
            ProtocolError::Truncated,
            ProtocolError::Protobuf("x".into()),
            ProtocolError::InvalidHex,
            ProtocolError::InvalidVideoPayload,
            ProtocolError::InvalidFileChunk,
            ProtocolError::InvalidDeviceId("x".into()),
        ];
        for e in errs {
            assert!(!e.to_string().is_empty());
            // 验证实现了 std::error::Error
            let _: &dyn std::error::Error = &e;
        }
    }
}
