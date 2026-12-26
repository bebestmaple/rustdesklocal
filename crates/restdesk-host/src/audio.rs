//! 被控端远程音频：采集系统声音（Windows 为 WASAPI 环回，也可选择音频输入设备）->
//! 重采样/声道整理 -> Opus 编码（每 10ms 一帧）-> 通过 `AudioFormat` / `AudioFrame` 帧发给主控端。
//!
//! 权限与开关：
//! - 被控端权限 [`PermissionKind::Audio`] 未开启时不启动采集；
//! - 主控端可发送 [`AudioControlMsg`] 临时关闭/恢复声音，恢复时会重新下发音频格式；
//! - 被控端音频输入设备变化时（参照 RustDesk 重启音频服务）释放旧采集器并按新设备重建；
//! - 音频采集失败只记录日志并定期重试，不影响屏幕与输入会话。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use opus_pure::{Application, OpusEncoder};
use restdesk_platform::audio::{
    AudioCapture, AudioFormatInfo, LinearResampler, is_supported_audio_channels, rechannel,
    select_opus_sample_rate,
};
use restdesk_protocol::FrameKind;
use restdesk_protocol::message::{
    AudioControlMsg, AudioFormatMsg, MAX_AUDIO_FRAME_DATA, PermissionKind, Permissions,
    decode_json, encode_json,
};
use restdesk_transport::Conn;

use crate::service::{HostBackend, HostState};
use crate::session::permission_enabled;

/// 与 RustDesk 一致的静音门限：连续约 8 秒全零音频后暂停编码，检测到非零音频立即恢复。
const MAX_AUDIO_ZERO_COUNT: u32 = 800;
/// 采集连续失败后的重试间隔。
const CAPTURE_RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// 音频采集阻塞等待单块数据的超时时间（用于尽快响应停止/关闭信号）。
const CAPTURE_POLL_TIMEOUT: Duration = Duration::from_millis(50);

/// 把设备原生 PCM 整理为 10ms Opus 帧并编码。
pub struct AudioEncoder {
    encoder: OpusEncoder,
    input_channels: u16,
    #[allow(dead_code)]
    input_rate: u32,
    output_channels: u16,
    output_rate: u32,
    packet_frames: usize,
    packet_samples: usize,
    resampler: Option<LinearResampler>,
    pending: Vec<f32>,
    zero_count: u32,
}

impl AudioEncoder {
    /// 根据采集设备的原生格式创建编码器。
    ///
    /// 采样率按 RustDesk 规则映射到 Opus 支持的档位；声道数超过 2 时下混为立体声。
    pub fn new(input: AudioFormatInfo) -> Result<Self, String> {
        if input.sample_rate == 0 || input.channels == 0 {
            return Err("音频采集设备返回了无效格式".to_string());
        }
        let output_rate = select_opus_sample_rate(input.sample_rate);
        let output_channels = if input.channels > 1 { 2 } else { 1 };
        if !is_supported_audio_channels(output_channels) {
            return Err(format!("不支持的音频编码声道数: {output_channels}"));
        }
        if output_rate < 100 {
            return Err(format!("不支持的音频编码采样率: {output_rate}"));
        }
        let encoder = OpusEncoder::new(
            output_rate as i32,
            output_channels as usize,
            Application::RestrictedLowDelay,
        )
        .map_err(|e| format!("创建 Opus 编码器失败: {e}"))?;
        let packet_frames = output_rate as usize / 100;
        let packet_samples = packet_frames * output_channels as usize;
        let resampler = if input.sample_rate != output_rate {
            Some(LinearResampler::new(
                input.sample_rate,
                output_rate,
                output_channels,
            ))
        } else {
            None
        };
        Ok(Self {
            encoder,
            input_channels: input.channels,
            input_rate: input.sample_rate,
            output_channels,
            output_rate,
            packet_frames,
            packet_samples,
            resampler,
            pending: Vec::new(),
            zero_count: 0,
        })
    }

    /// 下发给主控端的音频格式。
    pub fn format(&self) -> AudioFormatMsg {
        AudioFormatMsg {
            sample_rate: self.output_rate,
            channels: self.output_channels,
        }
    }

    /// 静音门限判定（与 RustDesk `AudioEncoder::should_encode` 一致）。
    fn should_encode(&mut self, frame: &[f32]) -> bool {
        if frame.iter().any(|&x| x != 0.0) {
            self.zero_count = 0;
        } else if self.zero_count > MAX_AUDIO_ZERO_COUNT {
            if self.zero_count == MAX_AUDIO_ZERO_COUNT + 1 {
                log::debug!("音频连续静音达到门限，暂停编码");
                self.zero_count += 1;
            }
            return false;
        } else {
            self.zero_count += 1;
        }
        true
    }

    /// 输入一块原生 PCM，返回可发送的 Opus 数据包（可能为空）。
    pub fn push_pcm(&mut self, pcm: &[f32]) -> Vec<Vec<u8>> {
        if pcm.is_empty() {
            return Vec::new();
        }
        let converted = rechannel(pcm, self.input_channels, self.output_channels);
        let resampled = if let Some(rs) = self.resampler.as_mut() {
            rs.process(&converted)
        } else {
            converted
        };
        self.pending.extend_from_slice(&resampled);
        let mut packets = Vec::new();
        while self.pending.len() >= self.packet_samples {
            let frame: Vec<f32> = self.pending.drain(..self.packet_samples).collect();
            if !self.should_encode(&frame) {
                continue;
            }
            let mut out = vec![0u8; MAX_AUDIO_FRAME_DATA];
            match self.encoder.encode(&frame, self.packet_frames, &mut out) {
                Ok(n) if n > 0 => {
                    out.truncate(n.min(MAX_AUDIO_FRAME_DATA));
                    packets.push(out);
                }
                Ok(_) => {}
                Err(e) => log::warn!("Opus 编码音频帧失败: {e}"),
            }
        }
        packets
    }
}

/// 正在采集的音频会话状态（采集器 + 编码器 + 当前输入设备名称）。
struct ActiveAudio {
    capture: Box<dyn AudioCapture>,
    encoder: AudioEncoder,
    input: String,
}

/// 被控端音频线程入口。
///
/// 在独立线程运行，按 `permissions` 与 `controller_audio_on` 动态启停采集；
/// 输入设备变化时重建采集器并重新下发音频格式；发送失败或会话停止时退出。
pub fn audio_loop(
    backend: Arc<dyn HostBackend>,
    writer: Arc<Mutex<Conn>>,
    stop: Arc<AtomicBool>,
    permissions: Arc<RwLock<Permissions>>,
    controller_audio_on: Arc<AtomicBool>,
    state: Arc<HostState>,
) {
    if !backend.supports_audio() {
        return;
    }
    let mut active: Option<ActiveAudio> = None;
    let mut next_retry = Instant::now();
    let mut last_failure_log: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        let input = state.audio_input();
        if active.as_ref().is_some_and(|audio| audio.input != input) {
            log::info!(
                "音频输入设备已切换为{}，重新创建采集",
                if input.is_empty() {
                    "系统声音".to_string()
                } else {
                    format!("「{input}」")
                }
            );
            active.take();
            next_retry = Instant::now();
        }
        let want = permission_enabled(&permissions, PermissionKind::Audio)
            && controller_audio_on.load(Ordering::Relaxed);

        if !want {
            if active.take().is_some() {
                log::info!("远程音频采集已暂停");
            }
            sleep_interruptible(Duration::from_millis(100), &stop);
            continue;
        }

        if active.is_none() {
            if Instant::now() < next_retry {
                sleep_interruptible(Duration::from_millis(100), &stop);
                continue;
            }
            match backend.create_audio_capture_for(&input) {
                Ok(capture) => {
                    let input_format = capture.format();
                    match AudioEncoder::new(input_format) {
                        Ok(encoder) => {
                            let msg = encoder.format();
                            let Ok(bytes) = encode_json(&msg) else {
                                next_retry = Instant::now() + CAPTURE_RETRY_INTERVAL;
                                continue;
                            };
                            if let Err(e) = write_locked(&writer, FrameKind::AudioFormat, &bytes) {
                                log::debug!("发送音频格式失败（连接已断开）: {e}");
                                break;
                            }
                            log::info!(
                                "远程音频已启动：{}（采集 {} Hz / {} 声道 -> Opus {} Hz / {} 声道）",
                                if input.is_empty() {
                                    "系统声音".to_string()
                                } else {
                                    format!("输入设备「{input}」")
                                },
                                input_format.sample_rate,
                                input_format.channels,
                                msg.sample_rate,
                                msg.channels
                            );
                            active = Some(ActiveAudio {
                                capture,
                                encoder,
                                input: input.clone(),
                            });
                        }
                        Err(e) => {
                            log::warn!("初始化远程音频编码器失败: {e}");
                            next_retry = Instant::now() + CAPTURE_RETRY_INTERVAL;
                        }
                    }
                }
                Err(e) => {
                    let now = Instant::now();
                    if last_failure_log
                        .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(30))
                    {
                        log::warn!(
                            "系统音频采集不可用，{} 秒后重试: {e}",
                            CAPTURE_RETRY_INTERVAL.as_secs()
                        );
                        last_failure_log = Some(now);
                    }
                    next_retry = now + CAPTURE_RETRY_INTERVAL;
                }
            }
            continue;
        }

        let Some(current) = active.as_mut() else {
            continue;
        };
        match current.capture.recv_timeout(CAPTURE_POLL_TIMEOUT) {
            Some(pcm) => {
                let packets = current.encoder.push_pcm(&pcm);
                let mut disconnected = false;
                for packet in packets {
                    if let Err(e) = write_locked(&writer, FrameKind::AudioFrame, &packet) {
                        log::debug!("发送音频帧失败（连接已断开）: {e}");
                        disconnected = true;
                        break;
                    }
                }
                if disconnected {
                    break;
                }
            }
            None => {}
        }
    }
    drop(active);
    log::info!("被控端音频线程已退出");
}

/// 处理主控端下发的音频开关消息，返回是否解析成功。
pub fn apply_audio_control(payload: &[u8], controller_audio_on: &AtomicBool) -> bool {
    match decode_json::<AudioControlMsg>(payload) {
        Ok(msg) => {
            controller_audio_on.store(msg.enabled, Ordering::Relaxed);
            log::info!(
                "主控端{}远程声音",
                if msg.enabled { "开启" } else { "关闭" }
            );
            true
        }
        Err(e) => {
            log::debug!("收到非法的音频开关消息: {e}");
            false
        }
    }
}

/// 写入一帧（与 session 模块的写入方式保持一致：加锁串行化）。
fn write_locked(writer: &Mutex<Conn>, kind: FrameKind, payload: &[u8]) -> std::io::Result<()> {
    let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
    w.write_frame(kind, payload)
}

/// 可被停止信号打断的休眠。
fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(20)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 编码器选择_opus_档位与声道() {
        let enc = AudioEncoder::new(AudioFormatInfo::new(48_000, 2)).unwrap();
        let msg = enc.format();
        assert_eq!(msg.sample_rate, 48_000);
        assert_eq!(msg.channels, 2);
        let enc = AudioEncoder::new(AudioFormatInfo::new(44_100, 1)).unwrap();
        let msg = enc.format();
        assert_eq!(msg.sample_rate, 24_000);
        assert_eq!(msg.channels, 1);
        let enc = AudioEncoder::new(AudioFormatInfo::new(48_000, 6)).unwrap();
        assert_eq!(enc.format().channels, 2);
        assert!(AudioEncoder::new(AudioFormatInfo::new(0, 2)).is_err());
        assert!(AudioEncoder::new(AudioFormatInfo::new(48_000, 0)).is_err());
    }

    #[test]
    fn 编码正弦波产生合法_opus_包() {
        let mut enc = AudioEncoder::new(AudioFormatInfo::new(48_000, 2)).unwrap();
        // 480 帧（10ms）正弦波，立体声交错
        let mut pcm = Vec::with_capacity(960);
        for i in 0..480 {
            let s = (i as f32 * 0.1).sin() * 0.3;
            pcm.push(s);
            pcm.push(s);
        }
        let packets = enc.push_pcm(&pcm);
        assert_eq!(packets.len(), 1);
        assert!(!packets[0].is_empty());
        assert!(packets[0].len() <= MAX_AUDIO_FRAME_DATA);
        // 再喂半帧不应立即出包
        let half = vec![0.1f32; 480];
        assert!(enc.push_pcm(&half).is_empty());
        // 补齐剩余半帧后出包
        assert_eq!(enc.push_pcm(&half).len(), 1);
    }

    #[test]
    fn 静音门限约_8_秒后暂停并可被非零音频唤醒() {
        let mut enc = AudioEncoder::new(AudioFormatInfo::new(48_000, 1)).unwrap();
        let silence = vec![0.0f32; 480];
        for _ in 0..=MAX_AUDIO_ZERO_COUNT {
            assert!(enc.should_encode(&silence));
        }
        // 第 802 个全零帧起不再编码
        assert!(!enc.should_encode(&silence));
        assert!(!enc.should_encode(&silence));
        // 非零音频立即恢复
        assert!(enc.should_encode(&[0.25f32; 480]));
        // 重新进入静音时从头计数
        assert!(enc.should_encode(&silence));
    }

    #[test]
    fn 重采样输入到_10ms_输出帧() {
        // 44.1kHz 立体声 -> 24kHz 立体声
        let mut enc = AudioEncoder::new(AudioFormatInfo::new(44_100, 2)).unwrap();
        assert_eq!(enc.format().sample_rate, 24_000);
        let mut total = 0usize;
        let chunk: Vec<f32> = (0..441 * 2)
            .map(|i| ((i % 31) as f32 - 15.0) / 100.0)
            .collect();
        for _ in 0..12 {
            total += enc.push_pcm(&chunk).len();
        }
        // 12 * 10ms ≈ 120ms 输入，24kHz 下约 12 帧（允许首帧延迟与重采样相位差异）
        assert!(total >= 10 && total <= 14, "实际输出 {total} 帧");
    }

    #[test]
    fn 音频开关消息可往返解析() {
        let flag = AtomicBool::new(true);
        let payload = encode_json(&AudioControlMsg { enabled: false }).unwrap();
        assert!(apply_audio_control(&payload, &flag));
        assert!(!flag.load(Ordering::Relaxed));
        let payload = encode_json(&AudioControlMsg { enabled: true }).unwrap();
        assert!(apply_audio_control(&payload, &flag));
        assert!(flag.load(Ordering::Relaxed));
        assert!(!apply_audio_control(b"not-json", &flag));
        assert!(flag.load(Ordering::Relaxed));
    }
}
