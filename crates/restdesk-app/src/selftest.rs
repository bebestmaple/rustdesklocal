//! 程序自检：真实屏幕采集 + 本机回环 TCP 会话，验证“采集 → 编码 → 认证 → 传输 → 解码”整条链路。
//!
//! 自检使用真实的 [`SystemBackend`] 采集本机屏幕，但：
//! - 不注入任何键鼠事件；
//! - 不主动发送剪贴板内容，因此不会改写系统剪贴板；
//! - 被控端监听系统分配的临时端口（0），不占用正式的控制端口。

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use restdesk_client::{ClientEvent, ClientSession, ConnectOptions};
use restdesk_host::{HostBackend, HostConfig, HostService, SystemBackend};
use restdesk_protocol::OwnedVideoFrame;

use crate::session::manager::decode_frame;

/// 自检使用的被控端设备码。
pub const SELFTEST_DEVICE_ID: &str = "900000001";

/// 自检报告。
#[derive(Debug, Clone)]
pub struct SelfTestReport {
    /// 被控端报告的主屏宽高
    pub screen_width: u32,
    pub screen_height: u32,
    /// 握手协商后是否启用了传输加密
    pub encrypted: bool,
    /// 被控端上报的显示器数量
    pub display_count: usize,
    /// 握手协商后的视频编码（JPEG / H.264 / H.265）
    pub negotiated_codec: String,
    /// 自检期间收到的画面帧数
    pub frames_received: usize,
    /// 其中经硬件解码得到 RGB 的帧数
    pub hardware_frames: usize,
    /// 已保存为证据文件的帧数
    pub frames_saved: usize,
    /// 收到的压缩视频负载总字节数
    pub total_bytes: u64,
    /// 解码成功 / 失败的帧数
    pub decoded_ok: usize,
    pub decode_failed: usize,
    /// 从发起到收到首帧（或超时）的总耗时
    pub elapsed: Duration,
    /// 证据帧所在目录
    pub out_dir: PathBuf,
}

/// 运行自检，返回报告；任何关键步骤失败时返回中文错误说明。
pub fn run_selftest(out_dir: &Path) -> Result<SelfTestReport, String> {
    fs::create_dir_all(out_dir)
        .map_err(|e| format!("创建输出目录 {} 失败: {e}", out_dir.display()))?;

    let mut cfg = HostConfig::new(SELFTEST_DEVICE_ID, "RUSTDESKLOCAL-SELFTEST", 0);
    // 被控端在配置密码为空时会随机生成一次性密码；自检必须显式设置已知口令后再拷贝给主控端
    cfg.password = "RUSTDESKLOCAL-SELFTEST-PASSWORD".to_string();
    cfg.fps = 10;
    cfg.quality = 80;
    let password = cfg.password.clone();

    let backend: Arc<dyn HostBackend> = Arc::new(SystemBackend);
    let mut host = HostService::start(cfg, backend).map_err(|e| format!("启动被控端失败: {e}"))?;
    let port = host.local_addr().port();
    // Windows 上不能连接 0.0.0.0，使用回环地址连接
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let mut session = ClientSession::connect(
        ConnectOptions::new(addr, password, "RustDeskLocal 自检主控端").with_video_codecs(true),
    )
    .map_err(|e| format!("连接本机被控端失败: {e}"))?;

    let info = session.info().clone();
    let encrypted = session.is_encrypted();
    let display_count = info.displays.len();
    let negotiated_codec = match session.video_codec() {
        restdesk_protocol::VideoCodecKind::Jpeg => "JPEG",
        restdesk_protocol::VideoCodecKind::H264 => "H.264 硬件",
        restdesk_protocol::VideoCodecKind::Hevc => "H.265 硬件",
        restdesk_protocol::VideoCodecKind::Vp8 => "VP8 软件",
        restdesk_protocol::VideoCodecKind::Vp9 => "VP9 软件",
        restdesk_protocol::VideoCodecKind::Av1 => "AV1 软件",
    }
    .to_string();
    let started = Instant::now();

    // 等待屏幕帧：画面静止时被控端不会重新推送，因此“收到若干帧”或“等待超时”都视为正常结束
    let mut frames: Vec<OwnedVideoFrame> = Vec::new();
    let mut disconnected: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(6);
    while frames.len() < 5 && Instant::now() < deadline {
        match session.events().try_recv() {
            Ok(ClientEvent::Frame(f)) => frames.push(f),
            Ok(ClientEvent::Latency(_))
            | Ok(ClientEvent::QualityStatus { .. })
            | Ok(ClientEvent::Clipboards(_))
            | Ok(ClientEvent::RemoteClipboardFiles { .. })
            | Ok(ClientEvent::Privacy(_))
            | Ok(ClientEvent::PrivacyState { .. })
            | Ok(ClientEvent::Display(_))
            | Ok(ClientEvent::FollowCurrentDisplay(_))
            | Ok(ClientEvent::DisplayList(_))
            | Ok(ClientEvent::PermissionsChanged(_))
            | Ok(ClientEvent::Chat(_))
            | Ok(ClientEvent::BlockInputState { .. })
            | Ok(ClientEvent::VirtualDisplay { .. })
            | Ok(ClientEvent::SystemAction { .. })
            | Ok(ClientEvent::AudioFormat { .. })
            | Ok(ClientEvent::AudioFrame(_))
            | Ok(ClientEvent::VoiceCallResponse { .. })
            | Ok(ClientEvent::VoiceCallEnded)
            | Ok(ClientEvent::SwitchBack)
            | Ok(ClientEvent::FileTransfer(_))
            | Ok(ClientEvent::CursorPosition { .. })
            | Ok(ClientEvent::CursorData(_))
            | Ok(ClientEvent::VideoCodecChanged(_))
            | Ok(ClientEvent::Terminal(_)) => {}
            Ok(ClientEvent::Disconnected(reason)) => {
                disconnected = Some(reason);
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    let elapsed = started.elapsed();

    // 诊断信息：被控端推流线程已发送的帧数与字节数（收不到帧时便于区分“未采集/未发送/未送达”）
    let host_sent_frames = host
        .state()
        .active()
        .map(|a| a.frames.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(0);

    session.close();
    host.stop();

    if frames.is_empty() {
        return Err(match disconnected {
            Some(reason) => format!("未收到屏幕帧，连接已断开: {reason}"),
            None => format!("6 秒内未收到任何屏幕帧（被控端已发出 {host_sent_frames} 帧）"),
        });
    }

    // 解码校验 + 保存前几帧作为证据
    let mut total_bytes = 0u64;
    let mut hardware_frames = 0usize;
    let mut decoded_ok = 0usize;
    let mut decode_failed = 0usize;
    let mut frames_saved = 0usize;
    for (i, frame) in frames.iter().enumerate() {
        total_bytes += frame.payload_len() as u64;
        if frame.rgb.is_some() {
            hardware_frames += 1;
        }
        match decode_frame(frame) {
            Ok(decoded) => {
                decoded_ok += 1;
                if decoded.width != frame.width as u32 || decoded.height != frame.height as u32 {
                    log::warn!(
                        "帧 {} 尺寸不一致：头部 {}x{}，实际 {}x{}",
                        frame.seq,
                        frame.width,
                        frame.height,
                        decoded.width,
                        decoded.height
                    );
                }
            }
            Err(e) => {
                decode_failed += 1;
                log::warn!("帧 {} 解码失败: {e}", frame.seq);
            }
        }
        if i < 3 {
            let path = out_dir.join(format!("selftest-frame-{:02}.jpg", i + 1));
            let jpeg = if let Some(jpeg) = frame.jpeg() {
                jpeg.to_vec()
            } else if let Some(rgb) = &frame.rgb {
                crate::session::manager::encode_rgb_as_jpeg(rgb, frame.width, frame.height)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            match fs::write(&path, &jpeg) {
                Ok(()) => frames_saved += 1,
                Err(e) => log::warn!("保存证据帧 {} 失败: {e}", path.display()),
            }
        }
    }

    log::info!(
        "自检完成：屏幕 {}x{}，收到 {} 帧共 {} 字节，解码成功 {} 帧，耗时 {:.2}s",
        info.screen_width,
        info.screen_height,
        frames.len(),
        total_bytes,
        decoded_ok,
        elapsed.as_secs_f32()
    );

    Ok(SelfTestReport {
        screen_width: info.screen_width,
        screen_height: info.screen_height,
        encrypted,
        display_count,
        negotiated_codec,
        frames_received: frames.len(),
        hardware_frames,
        frames_saved,
        total_bytes,
        decoded_ok,
        decode_failed,
        elapsed,
        out_dir: out_dir.to_path_buf(),
    })
}
