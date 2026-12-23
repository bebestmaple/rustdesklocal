//! 控制消息结构（除视频帧外均以 JSON 承载）以及视频帧二进制负载的编解码。

use serde::{Deserialize, Serialize};

use crate::frame::ProtocolError;
use crate::key::KeyCode;

/// 将消息结构序列化为 JSON 字节。
pub fn encode_json<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtocolError> {
    serde_json::to_vec(value).map_err(ProtocolError::from)
}

/// 从 JSON 字节反序列化消息结构。
pub fn decode_json<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, ProtocolError> {
    serde_json::from_slice(bytes).map_err(ProtocolError::from)
}

/// 服务端 -> 客户端：认证挑战。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Challenge {
    /// 协议版本号
    pub protocol: u32,
    /// 被控端设备码
    pub device_id: String,
    /// 被控端主机名
    pub hostname: String,
    /// 随机数（十六进制字符串），用于挑战响应，防止重放与明文密码传输
    pub nonce: String,
}

/// 客户端 -> 服务端：认证请求。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthRequest {
    /// 主控端设备名（用于被控端界面展示）
    pub client_name: String,
    /// HMAC-SHA256(password, nonce) 的小写十六进制
    pub hmac: String,
    /// 是否请求控制权（本期全部连接均为控制会话，字段预留）
    #[serde(default)]
    pub want_control: bool,
}

/// 认证失败原因。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuthFail {
    /// 访问密码错误
    BadPassword,
    /// 已有其他主控端正在控制
    Busy,
    /// 被控端已暂停接受连接
    Paused,
    /// 来源地址不是局域网私有地址
    NotLan,
    /// 协议版本不一致
    ProtocolMismatch,
    /// 被控端内部错误（例如无法创建屏幕采集源）
    Internal,
}

impl AuthFail {
    /// 面向用户的中文说明。
    pub fn zh_message(&self) -> &'static str {
        match self {
            Self::BadPassword => "访问密码错误",
            Self::Busy => "该设备正在被其他主控端控制",
            Self::Paused => "该设备已暂停接受远程控制",
            Self::NotLan => "仅允许局域网内设备连接",
            Self::ProtocolMismatch => "协议版本不一致，请使用相同版本的 RestDesk",
            Self::Internal => "被控端内部错误（例如无法采集屏幕）",
        }
    }
}

/// 认证通过后下发的会话信息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInfo {
    pub device_id: String,
    pub hostname: String,
    pub screen_width: u32,
    pub screen_height: u32,
    /// 当前目标帧率
    pub fps: u8,
    /// 当前 JPEG 质量（1-100）
    pub quality: u8,
}

/// 服务端 -> 客户端：认证结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<AuthFail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<SessionInfo>,
}

impl AuthResult {
    /// 构造成功结果。
    pub fn success(info: SessionInfo) -> Self {
        Self {
            ok: true,
            reason: None,
            info: Some(info),
        }
    }

    /// 构造失败结果。
    pub fn failure(reason: AuthFail) -> Self {
        Self {
            ok: false,
            reason: Some(reason),
            info: None,
        }
    }
}

/// 视频帧二进制负载头长度：
/// `seq(4) + ts_ms(4) + width(2) + height(2)`。
pub const VIDEO_HEADER_LEN: usize = 12;

/// 视频帧负载的只读视图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameData<'a> {
    /// 帧序号（从 1 开始递增）
    pub seq: u32,
    /// 被控端时间戳（毫秒，相对会话开始）
    pub ts_ms: u32,
    pub width: u16,
    pub height: u16,
    /// JPEG 压缩数据
    pub jpeg: &'a [u8],
}

impl<'a> VideoFrameData<'a> {
    /// 复制为拥有所有权的帧（用于跨线程传递）。
    pub fn to_owned_frame(&self) -> OwnedVideoFrame {
        OwnedVideoFrame {
            seq: self.seq,
            ts_ms: self.ts_ms,
            width: self.width,
            height: self.height,
            jpeg: self.jpeg.to_vec(),
        }
    }
}

/// 拥有所有权的视频帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedVideoFrame {
    pub seq: u32,
    pub ts_ms: u32,
    pub width: u16,
    pub height: u16,
    pub jpeg: Vec<u8>,
}

/// 编码视频帧负载：
/// `seq(4,BE) + ts_ms(4,BE) + width(2,BE) + height(2,BE) + jpeg`。
pub fn encode_video_payload(seq: u32, ts_ms: u32, width: u16, height: u16, jpeg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(VIDEO_HEADER_LEN + jpeg.len());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ts_ms.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(jpeg);
    out
}

/// 解析视频帧负载。
pub fn decode_video_payload(payload: &[u8]) -> Result<VideoFrameData<'_>, ProtocolError> {
    if payload.len() < VIDEO_HEADER_LEN {
        return Err(ProtocolError::InvalidVideoPayload);
    }
    let seq = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let ts_ms = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    let width = u16::from_be_bytes([payload[8], payload[9]]);
    let height = u16::from_be_bytes([payload[10], payload[11]]);
    let jpeg = &payload[VIDEO_HEADER_LEN..];
    if width == 0 || height == 0 || jpeg.is_empty() {
        return Err(ProtocolError::InvalidVideoPayload);
    }
    Ok(VideoFrameData {
        seq,
        ts_ms,
        width,
        height,
        jpeg,
    })
}

/// 鼠标按键。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// 主控端 -> 被控端：键鼠输入事件。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputEvent {
    /// 鼠标移动（坐标为目标屏幕像素，基于被控端主屏左上角）
    MouseMove { x: i32, y: i32 },
    /// 鼠标按键按下/抬起
    MouseButton {
        button: MouseButton,
        pressed: bool,
        x: i32,
        y: i32,
    },
    /// 滚轮滚动（delta 为 Windows WHEEL_DELTA 的倍数，通常 ±120）
    MouseWheel { delta: i32, x: i32, y: i32 },
    /// 键盘按键按下/抬起
    Key { code: KeyCode, pressed: bool },
}

/// 双向：剪贴板文本。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardMsg {
    pub text: String,
}

/// 客户端 -> 服务端：心跳探测。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PingMsg {
    /// 客户端发送时刻（毫秒时间戳，由客户端自定义时钟）
    pub ts_ms: u64,
}

/// 服务端 -> 客户端：心跳应答。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PongMsg {
    /// 原样回传 Ping 中的 ts_ms，用于计算往返延迟
    pub ts_ms: u64,
    /// 被控端当前时间（毫秒时间戳）
    pub host_ts_ms: u64,
}

/// 双向：主动断开通知。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ByeMsg {
    #[serde(default)]
    pub reason: String,
}

/// 客户端 -> 服务端：动态调整推流参数。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QualityMsg {
    /// 目标帧率（1-60）
    pub fps: u8,
    /// JPEG 质量（1-100）
    pub quality: u8,
}

/// 双向：隐私屏开关。
///
/// 主控端发送 `enabled` 请求开启/关闭被控端的隐私屏（遮蔽被控端物理屏幕、但不出现在抓屏结果中）；
/// 被控端应用后回发实际生效状态（例如系统不支持抓屏排除时回 `enabled=false`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrivacyMsg {
    pub enabled: bool,
}

/// 文件块负载头长度：`id(4, BE)`。
pub const FILE_CHUNK_HEADER_LEN: usize = 4;

/// 单个文件块的最大数据长度（256 KiB），用于拒绝异常大的块。
pub const MAX_FILE_CHUNK_DATA: usize = 256 * 1024;

/// 编码一个文件块负载：`id(4, BE) + data`。
pub fn encode_file_chunk(id: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FILE_CHUNK_HEADER_LEN + data.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(data);
    out
}

/// 解码文件块负载，返回 `(文件 id, 数据切片)`。
pub fn decode_file_chunk(payload: &[u8]) -> Result<(u32, &[u8]), ProtocolError> {
    if payload.len() < FILE_CHUNK_HEADER_LEN {
        return Err(ProtocolError::InvalidFileChunk);
    }
    let id = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let data = &payload[FILE_CHUNK_HEADER_LEN..];
    if data.len() > MAX_FILE_CHUNK_DATA {
        return Err(ProtocolError::InvalidFileChunk);
    }
    Ok((id, data))
}

/// 客户端 -> 服务端：发送文件前的元数据。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileOffer {
    /// 本次文件传输的编号（同一次会话内唯一）
    pub id: u32,
    /// 文件名（不含路径）
    pub name: String,
    /// 文件字节数
    pub size: u64,
    /// 传输完成后是否把该文件放入被控端剪贴板（供被控端 Ctrl+V 粘贴）
    #[serde(default)]
    pub to_clipboard: bool,
}

/// 服务端 -> 客户端：是否接受本次文件传输。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileAccept {
    pub id: u32,
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// 客户端 -> 服务端：文件数据已全部发送完毕。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileDone {
    pub id: u32,
}

/// 服务端 -> 客户端：文件接收结果。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileResult {
    pub id: u32,
    pub ok: bool,
    /// 成功时文件在被控端的保存路径
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 失败原因
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 挑战消息_json_往返() {
        let msg = Challenge {
            protocol: 1,
            device_id: "123456789".into(),
            hostname: "DESKTOP-ABC".into(),
            nonce: "0a0b".into(),
        };
        let bytes = encode_json(&msg).unwrap();
        let back: Challenge = decode_json(&bytes).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn 认证请求_json_字段名固定() {
        let req = AuthRequest {
            client_name: "pc".into(),
            hmac: "abcd".into(),
            want_control: true,
        };
        let json = String::from_utf8(encode_json(&req).unwrap()).unwrap();
        assert!(json.contains("\"client_name\""));
        assert!(json.contains("\"hmac\""));
        assert!(json.contains("\"want_control\":true"));
        // want_control 缺省时可反序列化
        let back: AuthRequest = decode_json(br#"{"client_name":"a","hmac":"b"}"#).unwrap();
        assert!(!back.want_control);
    }

    #[test]
    fn 认证结果成功与失败结构正确() {
        let info = SessionInfo {
            device_id: "111111111".into(),
            hostname: "h".into(),
            screen_width: 1920,
            screen_height: 1080,
            fps: 15,
            quality: 70,
        };
        let ok = AuthResult::success(info.clone());
        assert!(ok.ok && ok.reason.is_none() && ok.info.as_ref() == Some(&info));
        let json = String::from_utf8(encode_json(&ok).unwrap()).unwrap();
        assert!(!json.contains("reason"));

        let fail = AuthResult::failure(AuthFail::BadPassword);
        assert!(!fail.ok && fail.info.is_none());
        let json = String::from_utf8(encode_json(&fail).unwrap()).unwrap();
        assert!(json.contains("\"reason\":\"bad_password\""));
        let back: AuthResult = decode_json(json.as_bytes()).unwrap();
        assert_eq!(back.reason, Some(AuthFail::BadPassword));
    }

    #[test]
    fn 认证失败原因中文说明齐全() {
        for r in [
            AuthFail::BadPassword,
            AuthFail::Busy,
            AuthFail::Paused,
            AuthFail::NotLan,
            AuthFail::ProtocolMismatch,
            AuthFail::Internal,
        ] {
            assert!(!r.zh_message().is_empty());
            // snake_case 序列化往返
            let bytes = encode_json(&r).unwrap();
            let back: AuthFail = decode_json(&bytes).unwrap();
            assert_eq!(back, r);
        }
    }

    #[test]
    fn 视频负载往返且头部为大端() {
        let jpeg = vec![0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9];
        let payload = encode_video_payload(42, 1234, 1920, 1080, &jpeg);
        assert_eq!(payload.len(), VIDEO_HEADER_LEN + jpeg.len());
        assert_eq!(&payload[0..4], &42u32.to_be_bytes());
        assert_eq!(&payload[4..8], &1234u32.to_be_bytes());
        assert_eq!(&payload[8..10], &1920u16.to_be_bytes());
        assert_eq!(&payload[10..12], &1080u16.to_be_bytes());

        let data = decode_video_payload(&payload).unwrap();
        assert_eq!(data.seq, 42);
        assert_eq!(data.ts_ms, 1234);
        assert_eq!(data.width, 1920);
        assert_eq!(data.height, 1080);
        assert_eq!(data.jpeg, &jpeg[..]);

        let owned = data.to_owned_frame();
        assert_eq!(owned.jpeg, jpeg);
        assert_eq!(owned.seq, 42);
    }

    #[test]
    fn 视频负载非法输入被拒绝() {
        assert_eq!(decode_video_payload(&[0u8; 5]), Err(ProtocolError::InvalidVideoPayload));
        // 头部完整但 JPEG 为空
        let mut p = encode_video_payload(1, 1, 10, 10, &[]);
        assert_eq!(decode_video_payload(&p), Err(ProtocolError::InvalidVideoPayload));
        // 宽高为 0
        p = encode_video_payload(1, 1, 0, 10, &[1]);
        assert_eq!(decode_video_payload(&p), Err(ProtocolError::InvalidVideoPayload));
        p = encode_video_payload(1, 1, 10, 0, &[1]);
        assert_eq!(decode_video_payload(&p), Err(ProtocolError::InvalidVideoPayload));
    }

    #[test]
    fn 输入事件_json_往返() {
        let events = vec![
            InputEvent::MouseMove { x: 10, y: -20 },
            InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
                x: 1,
                y: 2,
            },
            InputEvent::MouseButton {
                button: MouseButton::Right,
                pressed: false,
                x: 3,
                y: 4,
            },
            InputEvent::MouseButton {
                button: MouseButton::Middle,
                pressed: true,
                x: 5,
                y: 6,
            },
            InputEvent::MouseWheel { delta: 120, x: 7, y: 8 },
            InputEvent::Key {
                code: KeyCode::A,
                pressed: true,
            },
            InputEvent::Key {
                code: KeyCode::F11,
                pressed: false,
            },
            InputEvent::Key {
                code: KeyCode::ArrowLeft,
                pressed: true,
            },
        ];
        for ev in events {
            let bytes = encode_json(&ev).unwrap();
            let back: InputEvent = decode_json(&bytes).unwrap();
            assert_eq!(back, ev);
        }
        // 校验 kind 标签命名
        let json = String::from_utf8(encode_json(&InputEvent::MouseMove { x: 1, y: 2 }).unwrap()).unwrap();
        assert!(json.contains("\"kind\":\"mouse_move\""));
        let json = String::from_utf8(
            encode_json(&InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: true,
                x: 0,
                y: 0,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(json.contains("\"kind\":\"mouse_button\""));
        assert!(json.contains("\"button\":\"left\""));
    }

    #[test]
    fn 其他控制消息_json_往返() {
        let clip = ClipboardMsg { text: "你好，局域网".into() };
        let back: ClipboardMsg = decode_json(&encode_json(&clip).unwrap()).unwrap();
        assert_eq!(back, clip);

        let ping = PingMsg { ts_ms: 1_700_000_000_123 };
        let back: PingMsg = decode_json(&encode_json(&ping).unwrap()).unwrap();
        assert_eq!(back, ping);

        let pong = PongMsg {
            ts_ms: 1,
            host_ts_ms: 2,
        };
        let back: PongMsg = decode_json(&encode_json(&pong).unwrap()).unwrap();
        assert_eq!(back, pong);

        let bye = ByeMsg { reason: "用户主动断开".into() };
        let back: ByeMsg = decode_json(&encode_json(&bye).unwrap()).unwrap();
        assert_eq!(back, bye);
        // reason 缺省为空串
        let back: ByeMsg = decode_json(b"{}").unwrap();
        assert_eq!(back.reason, "");

        let q = QualityMsg { fps: 20, quality: 80 };
        let back: QualityMsg = decode_json(&encode_json(&q).unwrap()).unwrap();
        assert_eq!(back, q);
    }

    #[test]
    fn 非法_json_返回协议错误() {
        let r: Result<Challenge, _> = decode_json(b"{not json");
        assert!(matches!(r, Err(ProtocolError::Json(_))));
    }

    #[test]
    fn 隐私屏与文件传输消息_json_往返() {
        let p = PrivacyMsg { enabled: true };
        let back: PrivacyMsg = decode_json(&encode_json(&p).unwrap()).unwrap();
        assert_eq!(back, p);

        let offer = FileOffer {
            id: 7,
            name: "年度报告.docx".into(),
            size: 1_234_567_890,
            to_clipboard: true,
        };
        let json = String::from_utf8(encode_json(&offer).unwrap()).unwrap();
        assert!(json.contains("\"to_clipboard\":true"));
        let back: FileOffer = decode_json(json.as_bytes()).unwrap();
        assert_eq!(back, offer);
        // to_clipboard 缺省为 false，兼容旧报文
        let back: FileOffer = decode_json(br#"{"id":1,"name":"a.txt","size":3}"#).unwrap();
        assert!(!back.to_clipboard);

        let accept = FileAccept {
            id: 7,
            accepted: true,
            reason: None,
        };
        let json = String::from_utf8(encode_json(&accept).unwrap()).unwrap();
        assert!(!json.contains("reason"));
        let back: FileAccept = decode_json(json.as_bytes()).unwrap();
        assert_eq!(back, accept);

        let reject = FileAccept {
            id: 7,
            accepted: false,
            reason: Some("已有文件正在传输".into()),
        };
        assert_eq!(decode_json::<FileAccept>(&encode_json(&reject).unwrap()).unwrap(), reject);

        let done = FileDone { id: 7 };
        assert_eq!(decode_json::<FileDone>(&encode_json(&done).unwrap()).unwrap(), done);

        let ok = FileResult {
            id: 7,
            ok: true,
            path: Some(r"C:\Users\me\Downloads\RestDesk\年度报告.docx".into()),
            reason: None,
        };
        let json = String::from_utf8(encode_json(&ok).unwrap()).unwrap();
        assert!(!json.contains("reason"));
        assert_eq!(decode_json::<FileResult>(json.as_bytes()).unwrap(), ok);

        let fail = FileResult {
            id: 7,
            ok: false,
            path: None,
            reason: Some("文件大小不匹配".into()),
        };
        let json = String::from_utf8(encode_json(&fail).unwrap()).unwrap();
        assert!(!json.contains("path"));
        assert_eq!(decode_json::<FileResult>(json.as_bytes()).unwrap(), fail);
    }

    #[test]
    fn 文件块负载编解码() {
        let payload = encode_file_chunk(0x0102_0304, b"hello");
        assert_eq!(payload.len(), FILE_CHUNK_HEADER_LEN + 5);
        assert_eq!(&payload[..4], &[1, 2, 3, 4]);
        assert_eq!(decode_file_chunk(&payload).unwrap(), (0x0102_0304, &b"hello"[..]));

        // 空数据块合法
        assert_eq!(decode_file_chunk(&[0, 0, 0, 9]).unwrap(), (9, &[][..]));

        // 头部不完整
        assert_eq!(decode_file_chunk(&[]), Err(ProtocolError::InvalidFileChunk));
        assert_eq!(decode_file_chunk(&[0, 0, 0]), Err(ProtocolError::InvalidFileChunk));

        // 超过单块上限
        let big = encode_file_chunk(1, &vec![0u8; MAX_FILE_CHUNK_DATA + 1]);
        assert_eq!(decode_file_chunk(&big), Err(ProtocolError::InvalidFileChunk));
        // 恰好等于上限可通过
        let max = encode_file_chunk(1, &vec![0u8; MAX_FILE_CHUNK_DATA]);
        assert_eq!(decode_file_chunk(&max).unwrap().1.len(), MAX_FILE_CHUNK_DATA);
    }
}