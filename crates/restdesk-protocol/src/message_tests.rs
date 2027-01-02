//! 控制消息 protobuf 线格式测试。

use super::*;
use crate::crypto::EncryptionMode;
use crate::frame::{PROTOCOL_VERSION, ProtocolError};
use crate::key::KeyCode;
use crate::port_forward::CHANNEL_WINDOW;

fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

fn field_varint(tag: u8, value: u64) -> Vec<u8> {
    let mut out = vec![tag << 3];
    out.extend(varint(value));
    out
}

fn field_sint32(tag: u8, value: i32) -> Vec<u8> {
    let zigzag = (value.wrapping_shl(1) ^ (value >> 31)) as u32;
    field_varint(tag, u64::from(zigzag))
}

fn field_len(tag: u8, data: &[u8]) -> Vec<u8> {
    let mut out = vec![(tag << 3) | 2];
    out.extend(varint(data.len() as u64));
    out.extend_from_slice(data);
    out
}

fn sample_session_info() -> SessionInfo {
    SessionInfo {
        windows_sessions: Some(crate::WindowsSessions {
            sessions: vec![
                crate::WindowsSession {
                    sid: 1,
                    name: "Console:Administrator".into(),
                },
                crate::WindowsSession {
                    sid: 2,
                    name: "RDP-Tcp:User".into(),
                },
            ],
            current_sid: 1,
        }),
        device_id: "111111111".into(),
        hostname: "h".into(),
        screen_width: 1920,
        screen_height: 1080,
        fps: 15,
        quality: 70,
        display_index: 0,
        displays: vec![DisplayInfo {
            index: 0,
            name: r"\\.\DISPLAY1".into(),
            width: 1920,
            height: 1080,
            origin_x: 0,
            origin_y: 0,
            primary: true,
        }],
        conn_type: ConnType::Desktop,
    }
}

#[test]
fn 挑战消息采用protobuf线格式() {
    let msg = Challenge {
        protocol: 1,
        device_id: "123".into(),
        hostname: "h".into(),
        nonce: "n".into(),
        encryption: EncryptionMode::Preferred,
        approval_mode: ApprovalMode::Password,
        host_ephemeral_pub: String::new(),
        host_identity_pub: String::new(),
    };
    let bytes = encode_msg(&msg).unwrap();
    let mut expected = Vec::new();
    expected.extend(field_varint(1, 1));
    expected.extend(field_len(2, b"123"));
    expected.extend(field_len(3, b"h"));
    expected.extend(field_len(4, b"n"));
    assert_eq!(bytes, expected);
    let back: Challenge = decode_msg(&bytes).unwrap();
    assert_eq!(back, msg);

    // 字段缺省时取协议默认值，且默认枚举在线上编码为 0
    let defaults: Challenge = decode_msg(&[0x08, 0x01]).unwrap();
    assert_eq!(defaults.protocol, 1);
    assert_eq!(defaults.encryption, EncryptionMode::Preferred);
    assert_eq!(defaults.approval_mode, ApprovalMode::Password);
    assert!(!defaults.approval_mode.requires_click());
    assert!(defaults.approval_mode.requires_password());
    assert!(!ApprovalMode::Click.requires_password());
    assert!(ApprovalMode::Click.requires_click());

    // 枚举按整数编号上线：Click=1，Both=2，Required=2
    let click = Challenge {
        approval_mode: ApprovalMode::Click,
        encryption: EncryptionMode::Required,
        ..msg.clone()
    };
    let click_bytes = encode_msg(&click).unwrap();
    assert_eq!(decode_msg::<Challenge>(&click_bytes).unwrap(), click);
    assert!(click_bytes.windows(2).any(|w| w == [0x30, 0x01]));
    assert!(click_bytes.windows(2).any(|w| w == [0x28, 0x02]));
}

#[test]
fn 权限默认值与验证方式属性() {
    let perms = Permissions {
        keyboard_mouse: true,
        clipboard: false,
        file_transfer: true,
        privacy_mode: false,
        audio: true,
        recording: false,
        camera: true,
        terminal: true,
        tunnel: false,
        block_input: false,
    };
    let back: AuthResult = decode_msg(
        &encode_msg(&AuthResult::success_with(
            sample_session_info(),
            false,
            perms.clone(),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(back.permissions, perms);
    // 结果里没有 permissions 子消息时按全部允许处理
    let defaults: AuthResult = decode_msg(&[0x08, 0x01]).unwrap();
    assert_eq!(defaults.permissions, Permissions::all());

    let mut p = Permissions::all();
    for kind in PermissionKind::ALL {
        assert!(p.get(kind));
        p.set(kind, false);
        assert!(!p.get(kind));
    }
    assert!(
        !p.keyboard_mouse
            && !p.clipboard
            && !p.file_transfer
            && !p.privacy_mode
            && !p.audio
            && !p.recording
            && !p.camera
            && !p.block_input
    );

    // 验证方式属性保持不变；JSON 序列化由桌面端本地配置测试覆盖
    assert!(VerificationMethod::Both.allows_one_time());
    assert!(VerificationMethod::Both.allows_permanent());
    assert!(VerificationMethod::OneTime.allows_one_time());
    assert!(!VerificationMethod::OneTime.allows_permanent());
    assert!(VerificationMethod::Permanent.allows_permanent());
    assert!(!VerificationMethod::Permanent.allows_one_time());
    for v in [
        VerificationMethod::OneTime,
        VerificationMethod::Permanent,
        VerificationMethod::Both,
    ] {
        assert!(!v.zh_name().is_empty());
    }
    for m in [
        ApprovalMode::Password,
        ApprovalMode::Click,
        ApprovalMode::Both,
    ] {
        assert!(!m.zh_name().is_empty());
    }
}

#[test]
fn 认证请求采用protobuf且缺省字段符合协议默认值() {
    let req = AuthRequest {
        client_name: "pc".into(),
        hmac: "abcd".into(),
        want_control: true,
        client_nonce: "0f1e".into(),
        encryption: EncryptionMode::Required,
        totp_code: "123456".into(),
        client_device_id: "dev-1".into(),
        trust_token: "tok".into(),
        remember_device: true,
        switch_uuid: "0123456789abcdef0123456789abcdef".into(),
        conn_type: ConnType::Desktop,
        client_ephemeral_pub: "ab".repeat(32),
        video_codecs: vec![
            VideoCodecKind::H264,
            VideoCodecKind::Hevc,
            VideoCodecKind::Vp8,
            VideoCodecKind::Vp9,
            VideoCodecKind::Av1,
        ],
        terminal_service_id: "ts_abc".into(),
        terminal_persistent: true,
        port_forward_host: "localhost".into(),
        port_forward_port: 3389,
        video_i444: true,
    };
    let bytes = encode_msg(&req).unwrap();
    assert_eq!(bytes[0], 0x0a, "首字段 client_name 使用标签 1");
    assert!(!bytes.windows(11).any(|w| w == b"switch_uuid"));
    assert!(!bytes.windows(9).any(|w| w == b"conn_type"));
    assert_eq!(decode_msg::<AuthRequest>(&bytes).unwrap(), req);

    // 空报文等价于所有字段取默认值
    let back: AuthRequest = decode_msg(&[]).unwrap();
    assert!(!back.want_control);
    assert_eq!(back.client_name, "");
    assert_eq!(back.client_nonce, "");
    assert_eq!(back.switch_uuid, "");
    assert_eq!(back.encryption, EncryptionMode::Preferred);
    assert_eq!(back.client_device_id, "");
    assert_eq!(back.trust_token, "");
    assert!(!back.remember_device);
    assert_eq!(back.conn_type, ConnType::Desktop);
    assert!(back.video_codecs.is_empty());
    assert_eq!(back.terminal_service_id, "");
    assert!(!back.terminal_persistent);
    assert_eq!(back.port_forward_host, "");
    assert_eq!(back.port_forward_port, 0);
    assert_eq!(
        decode_msg::<AuthRequest>(&encode_msg(&req).unwrap())
            .unwrap()
            .video_codecs,
        vec![
            VideoCodecKind::H264,
            VideoCodecKind::Hevc,
            VideoCodecKind::Vp8,
            VideoCodecKind::Vp9,
            VideoCodecKind::Av1
        ]
    );

    // 递归包含控制端 UUID 与消息校验
    let uuid = generate_switch_uuid();
    assert!(is_valid_switch_uuid(&uuid));
    assert_eq!(uuid.len(), SWITCH_UUID_LEN);
    assert!(!is_valid_switch_uuid("ABCDEF0123456789abcdef0123456789"));
    assert!(!is_valid_switch_uuid("short"));
    assert!(!is_valid_switch_uuid("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"));
    let msg = SwitchSidesMsg {
        uuid: uuid.clone(),
        control_port: 21118,
    };
    assert!(msg.is_valid());
    let decoded: SwitchSidesMsg = decode_msg(&encode_msg(&msg).unwrap()).unwrap();
    assert_eq!(decoded, msg);
    assert!(
        !SwitchSidesMsg {
            uuid,
            control_port: 0
        }
        .is_valid()
    );
    // 端口超出 u16 时拒绝
    let too_large_port = field_varint(2, 70_000);
    assert!(matches!(
        decode_msg::<SwitchSidesMsg>(&too_large_port),
        Err(ProtocolError::Protobuf(_))
    ));
    assert_eq!(
        AuthFail::SwitchRejected.zh_message(),
        "切换控制端授权无效、已使用或已过期"
    );

    // 摄像头、文件传输、终端与端口转发连接类型可往返
    for conn_type in [
        ConnType::ViewCamera,
        ConnType::FileTransfer,
        ConnType::Terminal,
        ConnType::PortForward,
        ConnType::Rdp,
    ] {
        let m = AuthRequest {
            conn_type,
            ..req.clone()
        };
        let back: AuthRequest = decode_msg(&encode_msg(&m).unwrap()).unwrap();
        assert_eq!(back.conn_type, conn_type);
    }
    assert_eq!(ConnType::PortForward.code(), 4);
    assert_eq!(i32::from(ConnType::PortForward), 4);
    assert_eq!(ConnType::Rdp.code(), 5);
    assert_eq!(i32::from(ConnType::Rdp), 5);
    // 参照 RustDesk normalize_port_forward_target：RDP:0 元目标规范化到本机 3389
    assert_eq!(
        crate::normalize_target("RDP", 0).unwrap(),
        ("localhost".to_string(), 3389, "localhost:3389".to_string())
    );
    assert_eq!(
        AuthFail::TunnelNotAllowed.zh_message(),
        "被控端未允许端口转发"
    );
    assert_eq!(
        AuthFail::InvalidPortForwardTarget.zh_message(),
        "端口转发目标地址无效"
    );
    // 端口转发目标规范化：空主机默认 localhost，IPv6 加方括号，端口必须 1-65535
    assert_eq!(
        crate::normalize_target("", 3389).unwrap(),
        ("localhost".to_string(), 3389, "localhost:3389".to_string())
    );
    assert_eq!(
        crate::normalize_target("[::1]", 22).unwrap(),
        ("::1".to_string(), 22, "[::1]:22".to_string())
    );
    assert!(crate::normalize_target("localhost", 0).is_err());
    assert!(crate::normalize_target("localhost", 70_000).is_err());
    assert!(crate::normalize_target("a b", 80).is_err());
    assert_eq!(
        AuthFail::FileTransferNotAllowed.zh_message(),
        "被控端未允许文件传输"
    );
}

#[test]
fn 摄像头权限与失败原因() {
    let mut p = Permissions::default();
    assert!(p.camera);
    assert!(p.get(PermissionKind::Camera));
    p.set(PermissionKind::Camera, false);
    assert!(!p.camera);
    assert!(!p.get(PermissionKind::Camera));
    assert_eq!(PermissionKind::Camera.zh_name(), "查看摄像头");
    assert_eq!(
        AuthFail::CameraNotAllowed.zh_message(),
        "被控端未允许查看摄像头"
    );
    assert_eq!(
        AuthFail::CameraUnavailable.zh_message(),
        "被控端没有可用的摄像头"
    );
}

#[test]
fn 认证结果携带受信任设备授权与缺省值() {
    let r = AuthResult::success_with(sample_session_info(), false, Permissions::default())
        .with_trust_grant(Some(TrustGrant {
            token: "abc".into(),
            expires_at: 123,
        }));
    let back: AuthResult = decode_msg(&encode_msg(&r).unwrap()).unwrap();
    assert_eq!(back.video_codec, VideoCodecKind::Jpeg);
    let g = back.trust_grant.clone().unwrap();
    assert_eq!(g.token, "abc");
    assert_eq!(g.expires_at, 123);
    let r_hw = r.clone().with_video_codec(VideoCodecKind::Hevc);
    let back_hw: AuthResult = decode_msg(&encode_msg(&r_hw).unwrap()).unwrap();
    assert_eq!(back_hw.video_codec, VideoCodecKind::Hevc);
    let r_vd = r.clone().with_virtual_display(true, 2);
    let back_vd: AuthResult = decode_msg(&encode_msg(&r_vd).unwrap()).unwrap();
    assert!(back_vd.virtual_display_supported);
    assert_eq!(back_vd.virtual_display_count, 2);
    // 缺省字段可解析且未授权时为 None
    let old: AuthResult = decode_msg(&[0x08, 0x01]).unwrap();
    assert!(old.trust_grant.is_none());
    assert!(old.reason.is_none());
    assert!(!old.virtual_display_supported);
    assert_eq!(old.virtual_display_count, 0);
    assert_eq!(old.permissions, Permissions::all());
}

#[test]
fn 认证结果成功与失败结构正确且枚举编号稳定() {
    let info = sample_session_info();
    let ok = AuthResult::success(info.clone());
    assert!(ok.ok && ok.reason.is_none() && ok.info.as_ref() == Some(&info));
    assert!(!ok.encryption);
    let enc = AuthResult::success_with_encryption(info.clone(), true);
    assert!(enc.encryption);
    assert_eq!(
        decode_msg::<AuthResult>(&encode_msg(&ok).unwrap()).unwrap(),
        ok
    );
    // 显示器列表、连接类型与字节字段在嵌套消息中完整往返
    assert_eq!(
        decode_msg::<AuthResult>(&encode_msg(&enc).unwrap()).unwrap(),
        enc
    );

    // fps 超出 u8 范围时解码报错
    let bad_fps = field_len(3, &field_varint(5, 300));
    assert!(matches!(
        decode_msg::<AuthResult>(&bad_fps),
        Err(ProtocolError::Protobuf(_))
    ));

    let fail = AuthResult::failure(AuthFail::BadPassword);
    assert!(!fail.ok && fail.info.is_none());
    let back: AuthResult = decode_msg(&encode_msg(&fail).unwrap()).unwrap();
    assert_eq!(back.reason, Some(AuthFail::BadPassword));
    // 未知枚举编号被拒绝
    let unknown_reason = field_varint(2, 99);
    assert!(matches!(
        decode_msg::<AuthResult>(&unknown_reason),
        Err(ProtocolError::Protobuf(_))
    ));
}

#[test]
fn 认证失败原因中文说明齐全且枚举往返一致() {
    let all = [
        AuthFail::BadPassword,
        AuthFail::Busy,
        AuthFail::Paused,
        AuthFail::NotLan,
        AuthFail::ProtocolMismatch,
        AuthFail::EncryptionMismatch,
        AuthFail::Internal,
        AuthFail::NotAllowed,
        AuthFail::IdNotAllowed,
        AuthFail::TooManyAttempts,
        AuthFail::ApprovalDenied,
        AuthFail::ApprovalTimeout,
        AuthFail::TotpRequired,
        AuthFail::BadTotp,
        AuthFail::SwitchRejected,
        AuthFail::CameraNotAllowed,
        AuthFail::CameraUnavailable,
        AuthFail::FileTransferNotAllowed,
    ];
    for r in all {
        assert!(!r.zh_message().is_empty());
        let msg = AuthResult::failure(r);
        let back: AuthResult = decode_msg(&encode_msg(&msg).unwrap()).unwrap();
        assert_eq!(back.reason, Some(r));
    }
    let all = [
        EncryptionMode::Preferred,
        EncryptionMode::Off,
        EncryptionMode::Required,
    ];
    for mode in all {
        let m = Challenge {
            protocol: PROTOCOL_VERSION,
            device_id: "1".into(),
            hostname: "h".into(),
            nonce: "n".into(),
            encryption: mode,
            approval_mode: ApprovalMode::Both,
            host_ephemeral_pub: format!("{:02x}", 1).repeat(32),
            host_identity_pub: format!("{:02x}", 2).repeat(32),
        };
        let back: Challenge = decode_msg(&encode_msg(&m).unwrap()).unwrap();
        assert_eq!(back.encryption, mode);
        assert_eq!(back.approval_mode, ApprovalMode::Both);
    }
    for kind in [
        ConnType::Desktop,
        ConnType::ViewCamera,
        ConnType::FileTransfer,
        ConnType::Rdp,
    ] {
        let info = SessionInfo {
            conn_type: kind,
            ..sample_session_info()
        };
        let back: AuthResult = decode_msg(
            &encode_msg(&AuthResult::success_with(info, false, Permissions::all())).unwrap(),
        )
        .unwrap();
        assert_eq!(back.info.unwrap().conn_type, kind);
    }
}

#[test]
fn 视频负载往返且头部为大端() {
    let jpeg = vec![0xFF, 0xD8, 1, 2, 3, 0xFF, 0xD9];
    let payload = encode_video_payload(VideoCodecKind::Jpeg, 42, 1234, 1920, 1080, &jpeg);
    assert_eq!(payload.len(), VIDEO_HEADER_LEN + jpeg.len());
    assert_eq!(&payload[0..4], &42u32.to_be_bytes());
    assert_eq!(&payload[4..8], &1234u32.to_be_bytes());
    assert_eq!(&payload[8..10], &1920u16.to_be_bytes());
    assert_eq!(&payload[10..12], &1080u16.to_be_bytes());
    assert_eq!(payload[12], VideoCodecKind::Jpeg.code());

    let data = decode_video_payload(&payload).unwrap();
    assert_eq!(data.seq, 42);
    assert_eq!(data.ts_ms, 1234);
    assert_eq!(data.width, 1920);
    assert_eq!(data.height, 1080);
    assert_eq!(data.codec, VideoCodecKind::Jpeg);
    assert_eq!(data.data, &jpeg[..]);

    let owned = data.to_owned_frame();
    assert_eq!(owned.data, jpeg);
    assert_eq!(owned.jpeg(), Some(jpeg.as_slice()));
    assert_eq!(owned.codec, VideoCodecKind::Jpeg);
    assert_eq!(owned.seq, 42);
    assert!(owned.rgb.is_none());

    // 硬件编码帧：协议头携带 codec 字节，负载为 Annex B 码流
    let annex_b = vec![0, 0, 0, 1, 0x27, 0x64];
    let hw_payload = encode_video_payload(VideoCodecKind::H264, 7, 88, 640, 480, &annex_b);
    let hw = decode_video_payload(&hw_payload).unwrap();
    assert_eq!(hw.codec, VideoCodecKind::H264);
    assert_eq!(hw.data, &annex_b[..]);
    assert!(hw.to_owned_frame().jpeg().is_none());

    // 未知编码字节被拒绝
    let mut bad = payload.clone();
    bad[12] = 99;
    assert_eq!(
        decode_video_payload(&bad),
        Err(ProtocolError::InvalidVideoPayload)
    );
}

#[test]
fn 软件视频编码编号与名称保持稳定() {
    for (codec, code, name) in [
        (VideoCodecKind::Jpeg, 0u8, "JPEG"),
        (VideoCodecKind::H264, 1, "H.264"),
        (VideoCodecKind::Hevc, 2, "H.265"),
        (VideoCodecKind::Vp8, 3, "VP8"),
        (VideoCodecKind::Vp9, 4, "VP9"),
        (VideoCodecKind::Av1, 5, "AV1"),
    ] {
        assert_eq!(codec.code(), code);
        assert_eq!(VideoCodecKind::from_code(code).unwrap(), codec);
        assert_eq!(VideoCodecKind::from_code_opt(code), Some(codec));
        assert_eq!(codec.name(), name);
        let payload = encode_video_payload(codec, 9, 99, 320, 240, &[1, 2, 3]);
        let decoded = decode_video_payload(&payload).unwrap();
        assert_eq!(decoded.codec, codec);
        assert_eq!(decoded.data, &[1, 2, 3]);
    }
    assert_eq!(
        VideoCodecKind::from_code(6),
        Err(ProtocolError::InvalidVideoPayload)
    );
    assert_eq!(VideoCodecKind::from_code_opt(6), None);
}

#[test]
fn 视频负载非法输入被拒绝() {
    assert_eq!(
        decode_video_payload(&[0u8; 5]),
        Err(ProtocolError::InvalidVideoPayload)
    );
    let mut p = encode_video_payload(VideoCodecKind::Jpeg, 1, 1, 10, 10, &[]);
    assert_eq!(
        decode_video_payload(&p),
        Err(ProtocolError::InvalidVideoPayload)
    );
    p = encode_video_payload(VideoCodecKind::Jpeg, 1, 1, 0, 10, &[1]);
    assert_eq!(
        decode_video_payload(&p),
        Err(ProtocolError::InvalidVideoPayload)
    );
    p = encode_video_payload(VideoCodecKind::Jpeg, 1, 1, 10, 0, &[1]);
    assert_eq!(
        decode_video_payload(&p),
        Err(ProtocolError::InvalidVideoPayload)
    );
}

#[test]
fn 输入事件采用protobuf且oneof字段完整往返() {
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
        InputEvent::MouseWheel {
            delta: 120,
            x: 7,
            y: 8,
        },
        InputEvent::Key {
            code: KeyCode::A,
            pressed: true,
            mode: KeyboardMode::Map,
        },
        InputEvent::Key {
            code: KeyCode::F11,
            pressed: false,
            mode: KeyboardMode::Translate,
        },
        InputEvent::Key {
            code: KeyCode::ArrowLeft,
            pressed: true,
            mode: KeyboardMode::Legacy,
        },
        InputEvent::Text {
            text: "你好，RustDeskLocal 😀".into(),
        },
        InputEvent::Modifiers {
            ctrl: false,
            shift: true,
            alt: false,
            meta: true,
            alt_right: false,
        },
    ];
    for ev in events {
        let bytes = encode_msg(&ev).unwrap();
        let back: InputEvent = decode_msg(&bytes).unwrap();
        assert_eq!(back, ev);
    }
    // 鼠标移动：sint32 负坐标使用 zigzag 编码，零值字段省略
    let move_bytes = encode_msg(&InputEvent::MouseMove { x: -1, y: 0 }).unwrap();
    assert_eq!(move_bytes, vec![0x0a, 0x02, 0x08, 0x01]);
    // 按键事件缺少 mode 字段时按翻译模式解析
    let key = field_len(4, &[0x10, 0x01]);
    let defaults: InputEvent = decode_msg(&key).unwrap();
    assert_eq!(
        defaults,
        InputEvent::Key {
            code: KeyCode::A,
            pressed: true,
            mode: KeyboardMode::Translate,
        }
    );
    // 缺少 oneof 类型或枚举非法时报错
    assert!(matches!(
        decode_msg::<InputEvent>(&[]),
        Err(ProtocolError::Protobuf(_))
    ));
    let bad_button = field_len(
        2,
        &[
            field_varint(1, 9),
            field_varint(2, 1),
            field_varint(3, 2),
            field_varint(4, 4),
        ]
        .concat(),
    );
    assert!(matches!(
        decode_msg::<InputEvent>(&bad_button),
        Err(ProtocolError::Protobuf(_))
    ));
    // 所有键码均能映射到稳定的 protobuf 编号并还原
    for code in KeyCode::ALL {
        let ev = InputEvent::Key {
            code: *code,
            pressed: true,
            mode: KeyboardMode::Map,
        };
        let back: InputEvent = decode_msg(&encode_msg(&ev).unwrap()).unwrap();
        assert_eq!(back, ev);
    }
}

#[test]
fn 其他控制消息采用protobuf且缺省值正确() {
    let chat = ChatMsg {
        text: "你好，局域网".into(),
    };
    assert_eq!(
        decode_msg::<ChatMsg>(&encode_msg(&chat).unwrap()).unwrap(),
        chat
    );

    let ping = PingMsg {
        ts_ms: 1_700_000_000_123,
    };
    assert_eq!(
        decode_msg::<PingMsg>(&encode_msg(&ping).unwrap()).unwrap(),
        ping
    );

    let pong = PongMsg {
        ts_ms: 1,
        host_ts_ms: 2,
    };
    assert_eq!(
        decode_msg::<PongMsg>(&encode_msg(&pong).unwrap()).unwrap(),
        pong
    );

    let bye = ByeMsg {
        reason: "用户主动断开".into(),
    };
    assert_eq!(
        decode_msg::<ByeMsg>(&encode_msg(&bye).unwrap()).unwrap(),
        bye
    );
    let empty: ByeMsg = decode_msg(&[]).unwrap();
    assert_eq!(empty.reason, "");

    let q = QualityMsg::new(20, 80, 75);
    let back: QualityMsg = decode_msg(&encode_msg(&q).unwrap()).unwrap();
    assert_eq!(back, q);
    assert_eq!(q.sanitized(), q);
    // 缺少 scale 字段时取默认 100
    let defaults: QualityMsg = decode_msg(&[0x08, 10, 0x10, 60]).unwrap();
    assert_eq!(
        (defaults.fps, defaults.quality, defaults.scale),
        (10, 60, 100)
    );
    // 超出 u8 范围的画质参数被拒绝
    let mut bad_scale = vec![0x08, 0x0a, 0x10, 0x3c];
    bad_scale.extend(field_varint(3, 300));
    assert!(matches!(
        decode_msg::<QualityMsg>(&bad_scale),
        Err(ProtocolError::Protobuf(_))
    ));
    let bad = QualityMsg::new(0, 200, 5).sanitized();
    assert_eq!((bad.fps, bad.quality, bad.scale), (1, 95, 25));
    assert_eq!(
        QualityMsg::new(200, 0, 0).sanitized(),
        QualityMsg::new(60, 10, 100)
    );
}

#[test]
fn 非法protobuf返回协议错误() {
    let r: Result<Challenge, _> = decode_msg(b"\xff\xff");
    assert!(matches!(r, Err(ProtocolError::Protobuf(_))));
    assert!(r.unwrap_err().to_string().contains("protobuf"));
    // 截断的字符串字段
    let r: Result<ChatMsg, _> = decode_msg(&[0x0a, 0x05, b'a']);
    assert!(matches!(r, Err(ProtocolError::Protobuf(_))));
}

#[test]
fn 隐私屏与文件传输消息采用protobuf往返() {
    let p = PrivacyMsg::request(true, true, PrivacyMode::ExcludeFromCapture);
    let back: PrivacyMsg = decode_msg(&encode_msg(&p).unwrap()).unwrap();
    assert_eq!(back, p);
    assert!(back.lock_input);
    let defaults: PrivacyMsg = decode_msg(&[]).unwrap();
    assert!(!defaults.lock_input);
    assert_eq!(defaults.mode, PrivacyMode::Auto);
    let st = PrivacyMsg::state(true, true, "已开启");
    assert!(st.enabled && st.input_locked && st.message == "已开启");

    let mag = PrivacyMsg::request(true, false, PrivacyMode::Magnifier);
    let mag_bytes = encode_msg(&mag).unwrap();
    assert_eq!(decode_msg::<PrivacyMsg>(&mag_bytes).unwrap(), mag);
    assert!(mag_bytes.windows(2).any(|w| w == [0x18, 0x02]));
    let vd = PrivacyMsg::request(true, true, PrivacyMode::VirtualDisplay);
    let vd_bytes = encode_msg(&vd).unwrap();
    assert_eq!(decode_msg::<PrivacyMsg>(&vd_bytes).unwrap(), vd);
    assert!(vd_bytes.windows(2).any(|w| w == [0x18, 0x03]));

    let offer = FileOffer {
        id: 7,
        name: "年度报告.docx".into(),
        size: 1_234_567_890,
        to_clipboard: true,
        relative_path: "报告/年度报告.docx".into(),
        is_dir: false,
        fingerprint: "abc123".into(),
        dest_dir: r"D:\接收".into(),
    };
    let bytes = encode_msg(&offer).unwrap();
    assert_eq!(decode_msg::<FileOffer>(&bytes).unwrap(), offer);
    // 仅编码 id、name、size 的精简报文，其余字段取默认值
    let mut minimal_offer = field_varint(1, 1);
    minimal_offer.extend(field_len(2, b"a.txt"));
    minimal_offer.extend(field_varint(3, 3));
    let back: FileOffer = decode_msg(&minimal_offer).unwrap();
    assert_eq!((back.id, back.name.as_str(), back.size), (1, "a.txt", 3));
    assert!(!back.to_clipboard);
    assert!(!back.is_dir);
    assert!(back.relative_path.is_empty());
    assert!(back.fingerprint.is_empty());
    assert_eq!(back.effective_relative_path(), "a.txt");
    assert_eq!(
        FileOffer::new(1, "x.bin", 9, false).effective_relative_path(),
        "x.bin"
    );

    let accept = FileAccept {
        id: 7,
        accepted: true,
        reason: None,
        offset: 4096,
    };
    let back: FileAccept = decode_msg(&encode_msg(&accept).unwrap()).unwrap();
    assert_eq!(back, accept);
    let defaults: FileAccept =
        decode_msg(&[field_varint(1, 1), field_varint(2, 1)].concat()).unwrap();
    assert!(defaults.accepted);
    assert_eq!(defaults.offset, 0);

    let reject = FileAccept {
        id: 7,
        accepted: false,
        reason: Some("已有文件正在传输".into()),
        offset: 0,
    };
    assert_eq!(
        decode_msg::<FileAccept>(&encode_msg(&reject).unwrap()).unwrap(),
        reject
    );

    let done = FileDone { id: 7 };
    assert_eq!(
        decode_msg::<FileDone>(&encode_msg(&done).unwrap()).unwrap(),
        done
    );

    let ok = FileResult {
        id: 7,
        ok: true,
        path: Some(r"C:\Users\me\Downloads\RustDeskLocal\年度报告.docx".into()),
        reason: None,
    };
    let ok_back: FileResult = decode_msg(&encode_msg(&ok).unwrap()).unwrap();
    assert_eq!(ok_back, ok);
    assert!(ok_back.reason.is_none());
    assert!(ok_back.path.is_some());

    let fail = FileResult {
        id: 7,
        ok: false,
        path: None,
        reason: Some("文件大小不匹配".into()),
    };
    let fail_back: FileResult = decode_msg(&encode_msg(&fail).unwrap()).unwrap();
    assert_eq!(fail_back, fail);
    assert!(fail_back.path.is_none());
}

#[test]
fn 文件块负载编解码() {
    let payload = encode_file_chunk(0x0102_0304, b"hello");
    assert_eq!(&payload[..4], &[1, 2, 3, 4]);
    assert_eq!(payload[4], 0, "短数据不值得压缩，应保持原样");
    assert_eq!(payload.len(), FILE_CHUNK_HEADER_LEN + 5);
    assert_eq!(
        decode_file_chunk(&payload).unwrap(),
        (0x0102_0304, b"hello".to_vec())
    );

    assert_eq!(
        decode_file_chunk(&[0, 0, 0, 9, 0]).unwrap(),
        (9, Vec::new())
    );
    assert_eq!(decode_file_chunk(&[]), Err(ProtocolError::InvalidFileChunk));
    assert_eq!(
        decode_file_chunk(&[0, 0, 0]),
        Err(ProtocolError::InvalidFileChunk)
    );
    // 非法标记位直接拒绝
    assert_eq!(
        decode_file_chunk(&[0, 0, 0, 1, 0x80]),
        Err(ProtocolError::InvalidFileChunk)
    );
    // 超过最大块大小的未压缩数据拒绝
    let mut big = vec![0u8; FILE_CHUNK_HEADER_LEN];
    big.extend_from_slice(&vec![0u8; MAX_FILE_CHUNK_DATA + 1]);
    assert_eq!(
        decode_file_chunk(&big),
        Err(ProtocolError::InvalidFileChunk)
    );

    // 可压缩数据自动压缩，解压后恢复原样；全零 128 KiB 压缩后体积应显著变小
    let zeros = vec![0u8; MAX_FILE_CHUNK_DATA];
    let packed = encode_file_chunk(7, &zeros);
    assert_eq!(packed[4], FILE_CHUNK_FLAG_COMPRESSED);
    assert!(packed.len() < zeros.len() / 10);
    let (id, decoded) = decode_file_chunk(&packed).unwrap();
    assert_eq!(id, 7);
    assert_eq!(decoded, zeros);

    // 压缩数据超长（解压后超过 128 KiB）必须拒绝（解压炸弹防护）
    use std::io::Write;
    let over = vec![0u8; MAX_FILE_CHUNK_DATA + 1];
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(&over).unwrap();
    let compressed = encoder.finish().unwrap();
    let mut bomb = vec![0, 0, 0, 1, FILE_CHUNK_FLAG_COMPRESSED];
    bomb.extend_from_slice(&compressed);
    assert_eq!(
        decode_file_chunk(&bomb),
        Err(ProtocolError::InvalidFileChunk)
    );
    // 损坏的压缩块同样拒绝
    let mut bad = vec![0, 0, 0, 1, FILE_CHUNK_FLAG_COMPRESSED];
    bad.extend_from_slice(b"not-zlib");
    assert_eq!(
        decode_file_chunk(&bad),
        Err(ProtocolError::InvalidFileChunk)
    );
}

#[test]
fn 多显示器与列表消息报文编解码() {
    let info = DisplayInfo {
        index: 1,
        name: r"\\.\DISPLAY2".into(),
        width: 2560,
        height: 1440,
        origin_x: -1920,
        origin_y: 0,
        primary: false,
    };
    let msg = DisplayMsg::from_info(&info);
    assert_eq!(msg.to_info(), info);
    let back: DisplayMsg = decode_msg(&encode_msg(&msg).unwrap()).unwrap();
    assert_eq!(back, msg);
    let req = DisplayMsg::request(2);
    assert_eq!(req.width, 0);
    let back: DisplayMsg = decode_msg(&encode_msg(&req).unwrap()).unwrap();
    assert_eq!(back, req);
    let list = DisplayListMsg {
        displays: vec![info.clone()],
    };
    let back: DisplayListMsg = decode_msg(&encode_msg(&list).unwrap()).unwrap();
    assert_eq!(back, list);
    let empty: DisplayListMsg = decode_msg(&[]).unwrap();
    assert!(empty.displays.is_empty());
}

#[test]
fn 双向文件与远端剪贴板消息采用protobuf往返() {
    let cancel = FileCancel {
        id: 5,
        reason: "用户取消".into(),
    };
    assert_eq!(
        decode_msg::<FileCancel>(&encode_msg(&cancel).unwrap()).unwrap(),
        cancel
    );
    let defaults: FileCancel = decode_msg(&field_varint(1, 9)).unwrap();
    assert_eq!(defaults.id, 9);
    assert!(defaults.reason.is_empty());

    let remote = RemoteClipboardFiles {
        batch: 3,
        files: vec![
            RemoteFileEntry {
                name: "a.txt".into(),
                size: 10,
                is_dir: false,
            },
            RemoteFileEntry {
                name: "dir".into(),
                size: 0,
                is_dir: true,
            },
            RemoteFileEntry {
                name: "dir/b.bin".into(),
                size: 20,
                is_dir: false,
            },
        ],
    };
    assert_eq!(
        decode_msg::<RemoteClipboardFiles>(&encode_msg(&remote).unwrap()).unwrap(),
        remote
    );
    let defaults: RemoteClipboardFiles = decode_msg(&[]).unwrap();
    assert_eq!(defaults.batch, 0);
    // 精简条目缺少 is_dir 字段时默认为普通文件
    let mut minimal_remote = field_varint(1, 1);
    let mut entry = field_len(1, b"a.txt");
    entry.extend(field_varint(2, 1));
    minimal_remote.extend(field_len(2, &entry));
    let defaults: RemoteClipboardFiles = decode_msg(&minimal_remote).unwrap();
    assert_eq!(defaults.files.len(), 1);
    assert!(!defaults.files[0].is_dir, "缺少 is_dir 字段时默认不是目录");

    let pull = FilePullRequest {
        id: 11,
        batch: 3,
        index: 1,
        path: None,
        offset: 512,
        to_clipboard: true,
    };
    assert_eq!(
        decode_msg::<FilePullRequest>(&encode_msg(&pull).unwrap()).unwrap(),
        pull
    );
    let mut by_path_raw = field_varint(1, 2);
    by_path_raw.extend(field_len(4, b"C:/a.txt"));
    let by_path: FilePullRequest = decode_msg(&by_path_raw).unwrap();
    assert_eq!(by_path.path.as_deref(), Some("C:/a.txt"));
    assert_eq!(by_path.batch, 0);
    assert!(!by_path.to_clipboard);

    let start = DownloadStart {
        id: 11,
        ok: true,
        name: "dir/b.bin".into(),
        size: 2048,
        offset: 512,
        relative_path: "folder/dir/b.bin".into(),
        is_dir: false,
        reason: None,
    };
    let start_back: DownloadStart = decode_msg(&encode_msg(&start).unwrap()).unwrap();
    assert_eq!(start_back, start);
    assert!(start_back.reason.is_none());
    let dir_start = DownloadStart {
        id: 12,
        ok: true,
        name: "empty".into(),
        size: 0,
        offset: 0,
        relative_path: "folder/empty".into(),
        is_dir: true,
        reason: None,
    };
    assert_eq!(
        decode_msg::<DownloadStart>(&encode_msg(&dir_start).unwrap()).unwrap(),
        dir_start
    );
    let defaults_start: DownloadStart = decode_msg(&[]).unwrap();
    assert!(defaults_start.relative_path.is_empty());
    assert!(!defaults_start.is_dir);
    let failed = DownloadStart {
        id: 11,
        ok: false,
        name: String::new(),
        size: 0,
        offset: 0,
        relative_path: String::new(),
        is_dir: false,
        reason: Some("文件不存在".into()),
    };
    let failed_back: DownloadStart = decode_msg(&encode_msg(&failed).unwrap()).unwrap();
    assert_eq!(failed_back, failed);
    assert!(failed_back.relative_path.is_empty());
}

#[test]
fn 合并显示器边界支持负坐标与并排布局() {
    let mk = |i, x, y, w, h| DisplayInfo {
        index: i,
        name: format!("D{i}"),
        width: w,
        height: h,
        origin_x: x,
        origin_y: y,
        primary: i == 1,
    };
    let displays = vec![mk(0, -1920, -200, 1920, 1080), mk(1, 0, 0, 2560, 1440)];
    let merged = merged_display_info(&displays).unwrap();
    assert_eq!(merged.index, ALL_DISPLAYS_INDEX);
    assert_eq!(merged.name, "全部显示器");
    assert!(!merged.primary);
    assert_eq!(merged.origin_x, -1920);
    assert_eq!(merged.origin_y, -200);
    assert_eq!(merged.width, 4480);
    assert_eq!(merged.height, 1640);

    assert!(merged_display_info(&[]).is_none());
    assert!(merged_display_info(&[mk(0, 0, 0, 0, 10)]).is_none());
    let single = merged_display_info(&[mk(0, 0, 0, 800, 600)]).unwrap();
    assert_eq!((single.width, single.height), (800, 600));
}

#[test]
fn 文件管理器请求响应报文采用protobuf往返() {
    let req = DirRequest::new(7, DirOp::List, r"C:\Users\Public");
    assert_eq!(
        decode_msg::<DirRequest>(&encode_msg(&req).unwrap()).unwrap(),
        req
    );
    for (op, wire_value) in [
        (DirOp::Home, 0u64),
        (DirOp::List, 1),
        (DirOp::CreateDir, 2),
        (DirOp::Delete, 3),
        (DirOp::Rename, 4),
    ] {
        let r = DirRequest::new(1, op, "");
        let bytes = encode_msg(&r).unwrap();
        if wire_value > 0 {
            assert!(
                bytes.windows(2).any(|w| w == [0x10, wire_value as u8]),
                "{op:?}"
            );
        }
        assert_eq!(decode_msg::<DirRequest>(&bytes).unwrap().op, op);
    }
    let bad_op = [field_varint(2, 9)].concat();
    assert!(matches!(
        decode_msg::<DirRequest>(&bad_op),
        Err(ProtocolError::Protobuf(_))
    ));

    let resp = DirResponse {
        id: 7,
        ok: true,
        path: r"C:\Users\Public".into(),
        home: r"C:\Users\test".into(),
        parent: Some(r"C:\Users".into()),
        entries: vec![DirEntryInfo {
            name: "a.txt".into(),
            path: r"C:\Users\Public\a.txt".into(),
            is_dir: false,
            size: 12,
            modified_ms: 1_700_000_000_000,
            hidden: false,
        }],
        error: None,
    };
    let back: DirResponse = decode_msg(&encode_msg(&resp).unwrap()).unwrap();
    assert_eq!(back, resp);
    let err = DirResponse::failure(9, "没有权限");
    assert!(!err.ok);
    assert!(err.entries.is_empty());
    let err_back: DirResponse = decode_msg(&encode_msg(&err).unwrap()).unwrap();
    assert!(err_back.parent.is_none());
    assert_eq!(err_back.error.as_deref(), Some("没有权限"));
}

#[test]
fn 聊天消息报文与文本校验() {
    let msg = ChatMsg {
        text: "你好，远端".into(),
    };
    let back: ChatMsg = decode_msg(&encode_msg(&msg).unwrap()).unwrap();
    assert_eq!(back, msg);
    assert_eq!(ChatMsg::sanitize("  hi  ").unwrap(), "hi");
    assert!(ChatMsg::sanitize("   ").is_err());
    assert!(ChatMsg::sanitize(&"字".repeat(ChatMsg::MAX_CHARS)).is_ok());
    assert!(ChatMsg::sanitize(&"字".repeat(ChatMsg::MAX_CHARS + 1)).is_err());
}

#[test]
fn 系统动作报文与结果回传编解码() {
    assert_eq!(
        crate::frame::FrameKind::from_u8(32),
        Some(crate::frame::FrameKind::SystemAction)
    );
    for action in [
        SystemActionKind::CtrlAltDel,
        SystemActionKind::Lock,
        SystemActionKind::Restart,
    ] {
        let req = SystemActionMsg::request(action);
        let back: SystemActionMsg = decode_msg(&encode_msg(&req).unwrap()).unwrap();
        assert_eq!(back, req);
    }
    let ok = SystemActionMsg::result(SystemActionKind::Lock, Ok(()));
    assert!(ok.ok && ok.error.is_none());
    let err = SystemActionMsg::result(SystemActionKind::CtrlAltDel, Err("需要后台服务".into()));
    let back: SystemActionMsg = decode_msg(&encode_msg(&err).unwrap()).unwrap();
    assert_eq!(back.error.as_deref(), Some("需要后台服务"));
    assert_eq!(SystemActionKind::CtrlAltDel.label(), "Ctrl+Alt+Del");
    assert!(matches!(
        decode_msg::<SystemActionMsg>(&[0x08, 9]),
        Err(ProtocolError::Protobuf(_))
    ));
}

#[test]
fn 端口转发通道报文按RustDesk字段编号编解码() {
    let open = PortForwardChannel::Open(PortForwardOpen {
        channel_id: 7,
        host: "127.0.0.1".into(),
        port: 3389,
        window: CHANNEL_WINDOW,
    });
    let bytes = encode_msg(&open).unwrap();
    // oneof 第一个字段（open = 1，length-delimited）的顶层键为 0x0a
    assert_eq!(bytes[0], 0x0a);
    assert_eq!(decode_msg::<PortForwardChannel>(&bytes).unwrap(), open);

    let opened = PortForwardChannel::Opened(PortForwardOpened {
        channel_id: 7,
        success: false,
        message: "目标不可达".into(),
        window: CHANNEL_WINDOW,
    });
    let bytes = encode_msg(&opened).unwrap();
    assert_eq!(bytes[0], 0x12);
    assert_eq!(decode_msg::<PortForwardChannel>(&bytes).unwrap(), opened);

    let data = PortForwardChannel::Data(PortForwardData {
        channel_id: 7,
        data: b"hello".to_vec(),
    });
    let bytes = encode_msg(&data).unwrap();
    assert_eq!(bytes[0], 0x1a);
    assert_eq!(decode_msg::<PortForwardChannel>(&bytes).unwrap(), data);

    let close = PortForwardChannel::Close(PortForwardClose { channel_id: 7 });
    let bytes = encode_msg(&close).unwrap();
    assert_eq!(bytes[0], 0x22);
    assert_eq!(decode_msg::<PortForwardChannel>(&bytes).unwrap(), close);

    let update = PortForwardChannel::WindowUpdate(PortForwardWindowUpdate {
        channel_id: 7,
        add: 131072,
    });
    let bytes = encode_msg(&update).unwrap();
    assert_eq!(bytes[0], 0x2a);
    assert_eq!(decode_msg::<PortForwardChannel>(&bytes).unwrap(), update);

    assert!(decode_msg::<PortForwardChannel>(&[]).is_err());
}

#[test]
fn 音频格式与音频开关报文编解码() {
    for rate in SUPPORTED_AUDIO_SAMPLE_RATES {
        for channels in 1..=2 {
            let fmt = AudioFormatMsg {
                sample_rate: rate,
                channels,
            };
            assert!(fmt.is_supported());
            let back: AudioFormatMsg = decode_msg(&encode_msg(&fmt).unwrap()).unwrap();
            assert_eq!(back, fmt);
        }
    }
    assert!(
        !AudioFormatMsg {
            sample_rate: 44100,
            channels: 2
        }
        .is_supported()
    );
    assert!(
        !AudioFormatMsg {
            sample_rate: 48000,
            channels: 6
        }
        .is_supported()
    );
    for enabled in [true, false] {
        let msg = AudioControlMsg { enabled };
        let back: AudioControlMsg = decode_msg(&encode_msg(&msg).unwrap()).unwrap();
        assert_eq!(back, msg);
    }
    assert_eq!(PermissionKind::Audio.zh_name(), "远程音频");
    assert_eq!(PermissionKind::Recording.zh_name(), "会话录制");
    assert_eq!(PermissionKind::BlockInput.zh_name(), "阻止用户输入");
    assert!(Permissions::all().recording);
    assert!(Permissions::all().block_input);
    assert_eq!(Permissions::default(), Permissions::all());
}

#[test]
fn 会话选项报文保留未设置语义() {
    let msg = SessionOptionMsg {
        lock_after_session_end: Some(true),
        show_my_cursor: Some(true),
        block_input: Some(true),
        follow_remote_cursor: Some(true),
        follow_remote_window: Some(false),
    };
    assert_eq!(
        decode_msg::<SessionOptionMsg>(&encode_msg(&msg).unwrap()).unwrap(),
        msg
    );
    let empty = SessionOptionMsg::default();
    assert_eq!(
        decode_msg::<SessionOptionMsg>(&encode_msg(&empty).unwrap()).unwrap(),
        empty
    );
    // 未携带字段表示未设置（None），显式 false 与未设置可区分
    let unset: SessionOptionMsg = decode_msg(&[]).unwrap();
    assert_eq!(unset.lock_after_session_end, None);
    assert_eq!(unset.show_my_cursor, None);
    assert_eq!(unset.block_input, None);
    assert_eq!(unset.follow_remote_cursor, None);
    assert_eq!(unset.follow_remote_window, None);
    let explicit_false: SessionOptionMsg = decode_msg(&[0x08, 0x00]).unwrap();
    assert_eq!(explicit_false.lock_after_session_end, Some(false));
    let explicit_true: SessionOptionMsg = decode_msg(&[0x08, 0x01]).unwrap();
    assert_eq!(explicit_true.lock_after_session_end, Some(true));
    let cursor_false: SessionOptionMsg = decode_msg(&[0x10, 0x00]).unwrap();
    assert_eq!(cursor_false.show_my_cursor, Some(false));
    assert_eq!(cursor_false.lock_after_session_end, None);
    let cursor_true: SessionOptionMsg = decode_msg(&[0x10, 0x01]).unwrap();
    assert_eq!(cursor_true.show_my_cursor, Some(true));
    let block_false: SessionOptionMsg = decode_msg(&[0x18, 0x00]).unwrap();
    assert_eq!(block_false.block_input, Some(false));
    assert_eq!(block_false.lock_after_session_end, None);
    let block_true: SessionOptionMsg = decode_msg(&[0x18, 0x01]).unwrap();
    assert_eq!(block_true.block_input, Some(true));
    let follow_cursor: SessionOptionMsg = decode_msg(&[0x20, 0x01]).unwrap();
    assert_eq!(follow_cursor.follow_remote_cursor, Some(true));
    assert_eq!(follow_cursor.follow_remote_window, None);
    let follow_window: SessionOptionMsg = decode_msg(&[0x28, 0x01]).unwrap();
    assert_eq!(follow_window.follow_remote_window, Some(true));
    assert_eq!(follow_window.follow_remote_cursor, None);
}

#[test]
fn 跟随远端显示器切换报文_protobuf_往返() {
    use crate::message::FollowCurrentDisplayMsg;
    let msg = FollowCurrentDisplayMsg { display: 2 };
    // 线上格式对齐 RustDesk Misc.follow_current_display：字段 1 为目标显示器序号
    assert_eq!(encode_msg(&msg).unwrap(), vec![0x08, 0x02]);
    assert_eq!(
        decode_msg::<FollowCurrentDisplayMsg>(&[0x08, 0x02]).unwrap(),
        msg
    );
    assert_eq!(
        decode_msg::<FollowCurrentDisplayMsg>(&[]).unwrap(),
        FollowCurrentDisplayMsg { display: 0 }
    );
}

#[test]
fn 阻止用户输入回执_protobuf_往返与状态映射() {
    use crate::message::{BackNotificationMsg, BlockInputState};

    for state in [
        BlockInputState::OnSucceeded,
        BlockInputState::OnFailed,
        BlockInputState::OffSucceeded,
        BlockInputState::OffFailed,
    ] {
        let msg = BackNotificationMsg {
            block_input_state: state,
            details: if state == BlockInputState::OnFailed {
                "无权限".to_string()
            } else {
                String::new()
            },
        };
        let encoded = encode_msg(&msg).unwrap();
        assert_eq!(decode_msg::<BackNotificationMsg>(&encoded).unwrap(), msg);
        // 线上枚举值对应 RustDesk BlockInputState（OnSucceeded=2 ... OffFailed=5）
        assert!(
            encoded
                .windows(2)
                .any(|w| w[0] == 0x10 && w[1] == state.as_u32() as u8)
        );
    }
    assert_eq!(BlockInputState::default(), BlockInputState::Unknown);
    assert_eq!(BlockInputState::from_u32(0), Some(BlockInputState::Unknown));
    assert_eq!(BlockInputState::from_u32(1), None);
    assert_eq!(BlockInputState::from_u32(6), None);
    assert!(decode_msg::<BackNotificationMsg>(&[0x10, 0x01]).is_err());
    assert_eq!(
        crate::FrameKind::from_u8(53),
        Some(crate::FrameKind::BackNotification)
    );
    assert_eq!(crate::FrameKind::BackNotification.as_u8(), 53);
}

#[test]
fn 虚拟显示器开关请求与回执_protobuf_往返() {
    use crate::message::VirtualDisplayMsg;

    // 请求：线上字段对齐 RustDesk ToggleVirtualDisplay（display=1, on=2）
    let req = VirtualDisplayMsg {
        display: -1,
        on: false,
        ok: false,
        count: 0,
        error: String::new(),
    };
    let encoded = encode_msg(&req).unwrap();
    assert_eq!(decode_msg::<VirtualDisplayMsg>(&encoded).unwrap(), req);

    let resp = VirtualDisplayMsg {
        display: 0,
        on: true,
        ok: true,
        count: 3,
        error: String::new(),
    };
    assert_eq!(
        decode_msg::<VirtualDisplayMsg>(&encode_msg(&resp).unwrap()).unwrap(),
        resp
    );
    let fail = VirtualDisplayMsg {
        display: 0,
        on: true,
        ok: false,
        count: 2,
        error: "最多只能同时插入 4 块虚拟显示器".to_string(),
    };
    assert_eq!(
        decode_msg::<VirtualDisplayMsg>(&encode_msg(&fail).unwrap()).unwrap(),
        fail
    );
    assert_eq!(
        crate::FrameKind::from_u8(54),
        Some(crate::FrameKind::VirtualDisplay)
    );
    assert_eq!(crate::FrameKind::VirtualDisplay.as_u8(), 54);
}

#[test]
fn 语音通话请求与应答报文编解码() {
    let req = VoiceCallRequestMsg {
        is_connect: true,
        req_timestamp: 1_700_000_000_000,
    };
    assert_eq!(
        decode_msg::<VoiceCallRequestMsg>(&encode_msg(&req).unwrap()).unwrap(),
        req
    );
    let close = VoiceCallRequestMsg {
        is_connect: false,
        req_timestamp: 0,
    };
    assert_eq!(
        decode_msg::<VoiceCallRequestMsg>(&encode_msg(&close).unwrap()).unwrap(),
        close
    );
    let resp = VoiceCallResponseMsg {
        accepted: true,
        req_timestamp: req.req_timestamp,
        ack_timestamp: req.req_timestamp + 25,
    };
    assert_eq!(
        decode_msg::<VoiceCallResponseMsg>(&encode_msg(&resp).unwrap()).unwrap(),
        resp
    );
    let defaults: VoiceCallRequestMsg = decode_msg(&[0x08, 0x01]).unwrap();
    assert!(defaults.is_connect);
    assert_eq!(defaults.req_timestamp, 0);
}

#[test]
fn 延迟探针报文编解码且缺省字段取默认值() {
    let msg = TestDelayMsg {
        time: 0,
        from_client: false,
        last_delay: 35,
        target_bitrate: 1200,
    };
    assert_eq!(
        decode_msg::<TestDelayMsg>(&encode_msg(&msg).unwrap()).unwrap(),
        msg
    );
    let defaults: TestDelayMsg = decode_msg(&[]).unwrap();
    assert!(!defaults.from_client);
    assert_eq!(defaults.last_delay, 0);
    assert_eq!(defaults.target_bitrate, 0);
}

#[test]
fn 远端光标位置与形状报文采用protobuf并校验合法性() {
    let pos = CursorPositionMsg {
        x: -120,
        y: 640,
        visible: true,
    };
    assert_eq!(
        decode_msg::<CursorPositionMsg>(&encode_msg(&pos).unwrap()).unwrap(),
        pos
    );
    // 缺省 visible 字段按可见处理；sint32 坐标按 zigzag 编码
    let raw_pos = [field_sint32(1, 10), field_sint32(2, 20)].concat();
    let defaults: CursorPositionMsg = decode_msg(&raw_pos).unwrap();
    assert_eq!((defaults.x, defaults.y), (10, 20));
    assert!(defaults.visible);
    // 显式 false 与缺省可见可区分
    let mut hidden_raw = raw_pos.clone();
    hidden_raw.extend(field_varint(3, 0));
    let hidden: CursorPositionMsg = decode_msg(&hidden_raw).unwrap();
    assert!(!hidden.visible);

    let shape = CursorDataMsg {
        id: 0x1234_5678_9abc_def0,
        width: 2,
        height: 2,
        hot_x: 1,
        hot_y: 0,
        rgba: vec![255; 16],
    };
    assert!(shape.is_valid());
    assert_eq!(
        decode_msg::<CursorDataMsg>(&encode_msg(&shape).unwrap()).unwrap(),
        shape
    );
    let mut bad = shape.clone();
    bad.width = 0;
    assert!(!bad.is_valid());
    let mut bad = shape.clone();
    bad.width = MAX_CURSOR_DIMENSION + 1;
    bad.rgba = vec![0; (bad.width as usize) * 4];
    assert!(!bad.is_valid());
    let mut bad = shape.clone();
    bad.hot_x = bad.width + 1;
    assert!(!bad.is_valid());
    let mut bad = shape;
    bad.rgba.pop();
    assert!(!bad.is_valid());

    assert_eq!(
        crate::FrameKind::from_u8(42),
        Some(crate::FrameKind::CursorPosition)
    );
    assert_eq!(
        crate::FrameKind::from_u8(43),
        Some(crate::FrameKind::CursorData)
    );
    assert_eq!(crate::FrameKind::CursorPosition.as_u8(), 42);
    assert_eq!(crate::FrameKind::CursorData.as_u8(), 43);
}

#[test]
fn 权限实时推送消息_protobuf_往返与缺省语义() {
    use crate::message::{PermissionInfoMsg, Permissions};

    let mut permissions = Permissions::all();
    permissions.recording = false;
    permissions.audio = false;
    permissions.clipboard = false;
    let msg = PermissionInfoMsg { permissions };
    let encoded = encode_msg(&msg).unwrap();
    let decoded: PermissionInfoMsg = decode_msg(&encoded).unwrap();
    assert_eq!(decoded, msg);
    assert!(!decoded.permissions.recording);
    assert!(!decoded.permissions.audio);
    assert!(!decoded.permissions.clipboard);
    assert!(decoded.permissions.keyboard_mouse);

    // 异常端省略 permissions 字段时按全部允许处理，与 Permissions 默认语义一致
    let decoded: PermissionInfoMsg = decode_msg(&[]).unwrap();
    assert_eq!(decoded.permissions, Permissions::all());
    assert_eq!(
        crate::FrameKind::from_u8(46),
        Some(crate::FrameKind::PermissionInfo)
    );
    assert_eq!(crate::FrameKind::PermissionInfo.as_u8(), 46);
}

#[test]
fn 多格式剪贴板_protobuf_往返与压缩解压() {
    use crate::message::{
        CLIPBOARD_FORMAT_EXCEL_XML, ClipboardEntry, ClipboardFormat, MAX_MULTI_CLIPBOARD_ENTRIES,
        MultiClipboardsMsg,
    };

    let long_text = "多格式剪贴板同步测试 ".repeat(200);
    let png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
    let msg = MultiClipboardsMsg {
        clipboards: vec![
            ClipboardEntry::text(ClipboardFormat::Text, &long_text),
            ClipboardEntry::text(ClipboardFormat::Html, "<b>你好</b>"),
            ClipboardEntry::text(ClipboardFormat::Rtf, r"{\rtf1\ansi 你好}"),
            ClipboardEntry::text(ClipboardFormat::ImageSvg, "<svg/>"),
            ClipboardEntry::bytes(
                ClipboardFormat::Special,
                br#"<?mso-application progid="Excel.Sheet"?>"#.to_vec(),
                CLIPBOARD_FORMAT_EXCEL_XML,
            ),
            ClipboardEntry::png(png.clone(), 4, 3),
        ],
    };
    assert!(msg.is_valid());
    // 重复文本压缩后严格更小，应启用压缩；PNG 不再二次压缩
    assert!(msg.clipboards[0].compress);
    assert!(!msg.clipboards[5].compress);

    let encoded = encode_msg(&msg).unwrap();
    let decoded: MultiClipboardsMsg = decode_msg(&encoded).unwrap();
    assert_eq!(decoded, msg);
    let plain = decoded.decoded().unwrap();
    assert_eq!(plain[0].content, long_text.as_bytes());
    assert_eq!(plain[1].content, "<b>你好</b>".as_bytes());
    assert_eq!(plain[4].special_name, CLIPBOARD_FORMAT_EXCEL_XML);
    assert_eq!(plain[5].content, png);
    assert!(plain.iter().all(|entry| !entry.compress));

    // 空条目、无效专有格式名、超过条目上限均被拒绝
    let empty = MultiClipboardsMsg { clipboards: vec![] };
    assert!(!empty.is_valid());
    assert!(encode_msg(&empty).is_err());
    let bad_special = MultiClipboardsMsg {
        clipboards: vec![ClipboardEntry {
            format: ClipboardFormat::Special,
            content: b"x".to_vec(),
            ..Default::default()
        }],
    };
    assert!(!bad_special.is_valid());
    assert!(encode_msg(&bad_special).is_err());
    let too_many = MultiClipboardsMsg {
        clipboards: vec![
            ClipboardEntry::text(ClipboardFormat::Text, "x");
            MAX_MULTI_CLIPBOARD_ENTRIES + 1
        ],
    };
    assert!(!too_many.is_valid());

    // 损坏的压缩数据必须被拒绝，不能无限解压
    let corrupt = MultiClipboardsMsg {
        clipboards: vec![ClipboardEntry {
            format: ClipboardFormat::Text,
            content: vec![0x78, 0x9c, 0xff, 0xff, 0xff],
            compress: true,
            ..Default::default()
        }],
    };
    assert!(corrupt.decoded().is_err());

    // RGBA 压缩条目解压后长度必须与宽高一致
    let rgba_ok = MultiClipboardsMsg {
        clipboards: vec![ClipboardEntry::rgba(vec![0u8; 4 * 4 * 4], 4, 4)],
    };
    assert!(rgba_ok.is_valid());
    let rgba_plain = rgba_ok.decoded().unwrap();
    assert_eq!(rgba_plain[0].content.len(), 4 * 4 * 4);
    let rgba_bad = MultiClipboardsMsg {
        clipboards: vec![ClipboardEntry {
            format: ClipboardFormat::ImageRgba,
            content: vec![0u8; 4 * 4 * 4],
            compress: false,
            width: 4,
            height: 3,
            special_name: String::new(),
        }],
    };
    assert!(!rgba_bad.is_valid());
    assert_eq!(
        crate::FrameKind::from_u8(47),
        Some(crate::FrameKind::MultiClipboards)
    );
    assert_eq!(crate::FrameKind::MultiClipboards.as_u8(), 47);
}

#[test]
fn 视频编解码器偏好选项顺序与名称保持稳定() {
    let labels: Vec<(&str, VideoCodecPreference)> = VideoCodecPreference::ALL
        .into_iter()
        .map(|p| (p.name(), p))
        .collect();
    assert_eq!(
        labels,
        vec![
            ("自动", VideoCodecPreference::Auto),
            ("H.265", VideoCodecPreference::Hevc),
            ("H.264", VideoCodecPreference::H264),
            ("AV1", VideoCodecPreference::Av1),
            ("VP9", VideoCodecPreference::Vp9),
            ("VP8", VideoCodecPreference::Vp8),
        ]
    );
    assert_eq!(VideoCodecPreference::default(), VideoCodecPreference::Auto);
}

#[test]
fn 会话内视频编码更新报文往返与校验() {
    let msg = VideoCodecUpdateMsg::new(
        vec![
            VideoCodecKind::Hevc,
            VideoCodecKind::H264,
            VideoCodecKind::Av1,
            VideoCodecKind::Vp9,
            VideoCodecKind::Vp8,
        ],
        false,
    );
    assert_eq!(
        msg.codecs,
        vec![
            VideoCodecKind::Hevc,
            VideoCodecKind::H264,
            VideoCodecKind::Av1,
            VideoCodecKind::Vp9,
            VideoCodecKind::Vp8,
        ]
    );
    assert!(!msg.prefer_i444);
    let bytes = msg.encode_protobuf().unwrap();
    // 字段 1 为 packed repeated uint32：tag=0x0a、长度=5、依次为 2/1/5/4/3
    assert_eq!(bytes, vec![0x0a, 5, 2, 1, 5, 4, 3]);
    assert_eq!(VideoCodecUpdateMsg::decode_protobuf(&bytes).unwrap(), msg);

    // 启用 4:4:4 真彩色时附加字段 2（tag=0x10, true=0x01），旧端解码缺省为 false
    let i444 = VideoCodecUpdateMsg::new(vec![VideoCodecKind::Vp9, VideoCodecKind::Av1], true);
    let bytes = i444.encode_protobuf().unwrap();
    assert_eq!(bytes, vec![0x0a, 2, 4, 5, 0x10, 0x01]);
    assert_eq!(VideoCodecUpdateMsg::decode_protobuf(&bytes).unwrap(), i444);

    // 空候选列表合法，表示请求回退 JPEG
    let empty = VideoCodecUpdateMsg::new(vec![], false);
    assert!(empty.is_valid());
    let bytes = empty.encode_protobuf().unwrap();
    assert_eq!(VideoCodecUpdateMsg::decode_protobuf(&bytes).unwrap(), empty);

    // 构造时会过滤 JPEG 与重复项
    assert_eq!(
        VideoCodecUpdateMsg::new(
            vec![
                VideoCodecKind::Jpeg,
                VideoCodecKind::Vp8,
                VideoCodecKind::Vp8,
                VideoCodecKind::Av1,
            ],
            false,
        )
        .codecs,
        vec![VideoCodecKind::Vp8, VideoCodecKind::Av1]
    );

    // 编码拒绝包含 JPEG、重复项或超长的列表
    for bad in [
        VideoCodecUpdateMsg {
            codecs: vec![VideoCodecKind::Jpeg],
            prefer_i444: false,
        },
        VideoCodecUpdateMsg {
            codecs: vec![VideoCodecKind::H264, VideoCodecKind::H264],
            prefer_i444: false,
        },
        VideoCodecUpdateMsg {
            codecs: vec![
                VideoCodecKind::H264,
                VideoCodecKind::Hevc,
                VideoCodecKind::Vp8,
                VideoCodecKind::Vp9,
                VideoCodecKind::Av1,
                VideoCodecKind::H264,
                VideoCodecKind::Hevc,
            ],
            prefer_i444: true,
        },
    ] {
        assert!(!bad.is_valid());
        assert!(bad.encode_protobuf().is_err());
    }

    // 解码拒绝非法编码编号（字段 1 为 packed 载荷 [0, 1]，0 即 JPEG）
    let bad_wire = field_len(1, &[0, 1]);
    assert!(VideoCodecUpdateMsg::decode_protobuf(&bad_wire).is_err());
    // 解码拒绝超长列表与重复项
    let too_long = field_len(1, &[1, 2, 3, 4, 5, 1, 2]);
    assert!(VideoCodecUpdateMsg::decode_protobuf(&too_long).is_err());
    let duplicate = field_len(1, &[1, 1]);
    assert!(VideoCodecUpdateMsg::decode_protobuf(&duplicate).is_err());
}

#[test]
fn 终端动作与响应消息编解码往返() {
    let actions = vec![
        TerminalActionMsg::Open(OpenTerminal {
            terminal_id: 0,
            rows: 30,
            cols: 120,
        }),
        TerminalActionMsg::Data(TerminalData {
            terminal_id: 3,
            data: b"dir\r\n".to_vec(),
            compressed: false,
        }),
        TerminalActionMsg::Resize(ResizeTerminal {
            terminal_id: 3,
            rows: 40,
            cols: 132,
        }),
        TerminalActionMsg::Close(CloseTerminal { terminal_id: 3 }),
    ];
    for action in actions {
        let bytes = encode_msg(&action).unwrap();
        assert_eq!(decode_msg::<TerminalActionMsg>(&bytes).unwrap(), action);
    }

    let responses = vec![
        TerminalResponseMsg::Opened(TerminalOpened {
            terminal_id: 1,
            success: true,
            message: "ok".into(),
            pid: 4321,
            service_id: "svc-1".into(),
            persistent_sessions: vec![1, 2],
            replay_terminal_output: true,
        }),
        TerminalResponseMsg::Data(TerminalData {
            terminal_id: 1,
            data: vec![0x1b, b'[', b'H'],
            compressed: false,
        }),
        TerminalResponseMsg::Closed(TerminalClosed {
            terminal_id: 1,
            exit_code: 0,
        }),
        TerminalResponseMsg::Error(TerminalError {
            terminal_id: 1,
            message: "spawn failed".into(),
        }),
    ];
    for response in responses {
        let bytes = encode_msg(&response).unwrap();
        assert_eq!(decode_msg::<TerminalResponseMsg>(&bytes).unwrap(), response);
    }
    // 空 union 非法
    assert!(TerminalActionMsg::decode_protobuf(&[]).is_err());
    assert!(TerminalResponseMsg::decode_protobuf(&[]).is_err());
}

#[test]
fn 终端连接类型与权限编码接入() {
    assert_eq!(ConnType::Terminal.code(), 3);
    assert_eq!(i32::from(ConnType::Terminal), 3);
    let mut perms = Permissions::all();
    assert!(perms.get(PermissionKind::Terminal));
    perms.set(PermissionKind::Terminal, false);
    assert!(!perms.terminal);
    let encoded = encode_msg(&AuthResult::success_with(
        sample_session_info(),
        false,
        perms.clone(),
    ))
    .unwrap();
    let decoded: AuthResult = decode_msg(&encoded).unwrap();
    assert_eq!(decoded.permissions, perms);
    assert_eq!(
        AuthFail::TerminalNotAllowed.zh_message(),
        "被控端未允许远程终端"
    );
}

#[test]
fn 终端数据压缩阈值与解压上限() {
    // 未超过 512 字节不压缩
    let small = b"hello".to_vec();
    let (out, compressed) = compress_terminal_data(&small);
    assert!(!compressed);
    assert_eq!(out, small);

    // 大量重复文本压缩后更小
    let large = "终端输出测试 ".repeat(200).into_bytes();
    let (packed, compressed) = compress_terminal_data(&large);
    assert!(compressed);
    assert!(packed.len() < large.len());
    assert_eq!(decompress_terminal_data(&packed).unwrap(), large);

    // 解压炸弹超过上限被拒绝
    let bomb = vec![b'a'; MAX_TERMINAL_DATA + 1024];
    let (packed, compressed) = compress_terminal_data(&bomb);
    assert!(compressed);
    assert!(decompress_terminal_data(&packed).is_err());
}

#[test]
fn 选择_windows_登录会话消息_protobuf_往返() {
    let msg = crate::SelectedSidMsg { sid: 3 };
    let bytes = encode_msg(&msg).unwrap();
    assert_eq!(decode_msg::<crate::SelectedSidMsg>(&bytes).unwrap(), msg);
    assert_eq!(crate::FrameKind::SelectedSid.as_u8(), 55);
    assert_eq!(
        crate::FrameKind::from_u8(55),
        Some(crate::FrameKind::SelectedSid)
    );
}
