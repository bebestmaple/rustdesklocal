//! 远程音频与语音通话共用的 Opus 编解码、重采样与后台播放线程。
//!
//! 主控端播放远端音频、被控端/主控端语音通话相互收发麦克风音频均复用本模块，
//! 避免在各 crate 中重复实现 Opus 编码、解码与输出设备播放逻辑。

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use opus_pure::{Application, MAX_PACKET_SAMPLES, OpusDecoder, OpusEncoder};
use restdesk_protocol::message::{AudioFormatMsg, MAX_AUDIO_FRAME_DATA, encode_json};

use crate::PlatformError;
use crate::audio::{
    AudioFormatInfo, AudioSink, LinearResampler, create_default_audio_sink,
    is_supported_audio_channels, rechannel, select_opus_sample_rate,
};

/// 与 RustDesk 一致的静音门限：连续约 8 秒全零音频后暂停编码，检测到非零音频立即恢复。
pub const MAX_AUDIO_ZERO_COUNT: u32 = 800;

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

    /// 下发给对端的音频格式。
    pub fn format(&self) -> AudioFormatMsg {
        AudioFormatMsg {
            sample_rate: self.output_rate,
            channels: self.output_channels,
        }
    }

    /// 静音门限判定（与 RustDesk `AudioEncoder::should_encode` 一致）。
    pub fn should_encode(&mut self, frame: &[f32]) -> bool {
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

/// 音频播放器线程命令。
enum AudioCommand {
    Format(AudioFormatMsg),
    Frame(Vec<u8>),
    Clear,
    Stop,
}

/// 当前音频流的解码与输出状态。
struct DecoderState {
    decoder: OpusDecoder,
    format: AudioFormatMsg,
    /// 远端采样率 -> 本机输出采样率的重采样器（声道数已转换为输出声道）
    resampler: Option<LinearResampler>,
    /// 写入输出设备的声道数
    sink_channels: u16,
    /// 解码输出暂存（最长 Opus 包 120ms）
    scratch: Vec<f32>,
}

/// 同步的音频解码播放器（在独立线程中使用，也可在测试中直接驱动）。
pub struct AudioPlayback {
    sink_factory: Box<dyn FnMut() -> Result<Box<dyn AudioSink>, PlatformError> + Send>,
    sink: Option<Box<dyn AudioSink>>,
    state: Option<DecoderState>,
    decode_errors: u64,
}

impl AudioPlayback {
    /// 创建使用系统默认音频输出设备的播放器。
    pub fn new() -> Self {
        Self::with_sink_factory(create_default_audio_sink)
    }

    /// 创建使用自定义输出设备工厂的播放器（测试时注入内存输出替身）。
    pub fn with_sink_factory<F>(factory: F) -> Self
    where
        F: FnMut() -> Result<Box<dyn AudioSink>, PlatformError> + Send + 'static,
    {
        Self {
            sink_factory: Box::new(factory),
            sink: None,
            state: None,
            decode_errors: 0,
        }
    }

    /// 应用对端下发的音频格式（采样率与声道数）。
    pub fn set_format(&mut self, sample_rate: u32, channels: u16) {
        let format = AudioFormatMsg {
            sample_rate,
            channels,
        };
        if !format.is_supported() {
            log::warn!(
                "忽略不支持的远程音频格式: {} Hz / {} 声道",
                sample_rate,
                channels
            );
            return;
        }
        if self
            .state
            .as_ref()
            .is_some_and(|state| state.format == format)
            && self.sink.is_some()
        {
            return;
        }
        let decoder = match OpusDecoder::new(sample_rate as i32, channels as usize) {
            Ok(d) => d,
            Err(e) => {
                log::warn!("创建 Opus 解码器失败: {e}");
                return;
            }
        };
        if self.sink.is_none() {
            match (self.sink_factory)() {
                Ok(sink) => {
                    let info = sink.format();
                    log::info!(
                        "音频输出已就绪: {} Hz / {} 声道",
                        info.sample_rate,
                        info.channels
                    );
                    self.sink = Some(sink);
                }
                Err(e) => {
                    log::warn!("打开本机音频输出设备失败，声音将静音播放: {e}");
                }
            }
        }
        let sink_info: Option<AudioFormatInfo> = self.sink.as_ref().map(|sink| sink.format());
        let (resampler, sink_channels) = match sink_info {
            Some(info) => {
                let sink_channels = info.channels.max(1);
                let resampler = if info.sample_rate != sample_rate {
                    Some(LinearResampler::new(
                        sample_rate,
                        info.sample_rate,
                        sink_channels,
                    ))
                } else {
                    None
                };
                (resampler, sink_channels)
            }
            None => (None, channels),
        };
        if let Some(sink) = self.sink.as_mut() {
            sink.clear();
        }
        self.decode_errors = 0;
        self.state = Some(DecoderState {
            decoder,
            format,
            resampler,
            sink_channels,
            scratch: vec![0.0; MAX_PACKET_SAMPLES * channels as usize],
        });
        log::debug!("音频解码器已配置: {} Hz / {} 声道", sample_rate, channels);
    }

    /// 解码并播放一个 Opus 数据包（空包、超长包或非法包会被忽略）。
    pub fn handle_frame(&mut self, packet: &[u8]) {
        if packet.is_empty() || packet.len() > MAX_AUDIO_FRAME_DATA {
            return;
        }
        let Some(sink) = self.sink.as_mut() else {
            return;
        };
        let Some(state) = self.state.as_mut() else {
            return;
        };
        let channels = state.format.channels as usize;
        let frames = match state
            .decoder
            .decode(packet, MAX_PACKET_SAMPLES, &mut state.scratch)
        {
            Ok(n) => n,
            Err(e) => {
                self.decode_errors = self.decode_errors.saturating_add(1);
                if self.decode_errors <= 5 || self.decode_errors.is_multiple_of(100) {
                    log::debug!("解码音频帧失败（累计 {} 次）: {e}", self.decode_errors);
                }
                return;
            }
        };
        if frames == 0 {
            return;
        }
        let decoded = &state.scratch[..frames.min(MAX_PACKET_SAMPLES) * channels];
        let converted = if channels == state.sink_channels as usize {
            decoded.to_vec()
        } else {
            rechannel(decoded, channels as u16, state.sink_channels)
        };
        let output = if let Some(resampler) = state.resampler.as_mut() {
            resampler.process(&converted)
        } else {
            converted
        };
        if !output.is_empty() {
            sink.write(&output);
        }
    }

    /// 清空已缓冲但尚未播放的声音。
    pub fn clear(&mut self) {
        if let Some(sink) = self.sink.as_mut() {
            sink.clear();
        }
    }
}

impl Default for AudioPlayback {
    fn default() -> Self {
        Self::new()
    }
}

/// 独立线程音频播放器：调用方只投递命令，解码与播放不阻塞事件循环。
pub struct AudioPlayer {
    tx: Sender<AudioCommand>,
    handle: Option<JoinHandle<()>>,
}

impl AudioPlayer {
    /// 创建使用系统默认输出设备的播放线程。
    pub fn new() -> Self {
        Self::with_sink_factory(create_default_audio_sink)
    }

    /// 创建使用自定义输出设备工厂的播放线程。
    pub fn with_sink_factory<F>(factory: F) -> Self
    where
        F: FnMut() -> Result<Box<dyn AudioSink>, PlatformError> + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let handle = match thread::Builder::new()
            .name("restdesk-audio-playback".to_string())
            .spawn(move || {
                playback_thread_loop(rx, factory);
            }) {
            Ok(handle) => Some(handle),
            Err(e) => {
                log::warn!("创建音频播放线程失败: {e}");
                None
            }
        };
        Self { tx, handle }
    }

    /// 应用远端音频格式。
    pub fn set_format(&self, sample_rate: u32, channels: u16) {
        let _ = self.tx.send(AudioCommand::Format(AudioFormatMsg {
            sample_rate,
            channels,
        }));
    }

    /// 投递一个 Opus 音频包。
    pub fn push_frame(&self, packet: Vec<u8>) {
        let _ = self.tx.send(AudioCommand::Frame(packet));
    }

    /// 清空本机缓冲的待播放声音。
    pub fn clear(&self) {
        let _ = self.tx.send(AudioCommand::Clear);
    }

    /// 停止播放线程并释放音频输出设备。
    pub fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = self.tx.send(AudioCommand::Stop);
            let _ = handle.join();
        }
    }
}

impl Default for AudioPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 播放线程主循环。
fn playback_thread_loop<F>(rx: Receiver<AudioCommand>, factory: F)
where
    F: FnMut() -> Result<Box<dyn AudioSink>, PlatformError> + Send + 'static,
{
    let mut playback = AudioPlayback::with_sink_factory(factory);
    while let Ok(command) = rx.recv() {
        match command {
            AudioCommand::Format(msg) => playback.set_format(msg.sample_rate, msg.channels),
            AudioCommand::Frame(packet) => playback.handle_frame(&packet),
            AudioCommand::Clear => playback.clear(),
            AudioCommand::Stop => break,
        }
    }
    drop(playback);
    log::debug!("音频播放线程已退出");
}

/// 被控端/主控端语音通话发送线程：采集默认输入设备并编码发送 Opus 帧。
///
/// 参照 RustDesk 语音通话：语音通话期间把音频输入切换为默认输入设备（麦克风），
/// 并在同一会话上使用 `AudioFormat` / `AudioFrame` 帧双向传输；停止标志置位后退出。
pub struct VoiceCaptureHandle {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl VoiceCaptureHandle {
    /// 启动语音通话采集线程：`send(kind, bytes)` 返回 false 表示连接已断开，线程退出。
    pub fn start<F, S>(capture_factory: F, mut send: S) -> Self
    where
        F: FnOnce() -> Result<Box<dyn crate::AudioCapture>, PlatformError> + Send + 'static,
        S: FnMut(restdesk_protocol::FrameKind, Vec<u8>) -> bool + Send + 'static,
    {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = std::sync::Arc::clone(&stop);
        let spawned = thread::Builder::new()
            .name("restdesk-voice-capture".to_string())
            .spawn(move || {
                let mut capture = match capture_factory() {
                    Ok(c) => c,
                    Err(e) => {
                        log::warn!("语音通话打开麦克风失败: {e}");
                        return;
                    }
                };
                let format = capture.format();
                let mut encoder = match AudioEncoder::new(format) {
                    Ok(e) => e,
                    Err(e) => {
                        log::warn!("语音通话初始化音频编码器失败: {e}");
                        return;
                    }
                };
                let Ok(bytes) = encode_json(&encoder.format()) else {
                    return;
                };
                if !send(restdesk_protocol::FrameKind::AudioFormat, bytes) {
                    return;
                }
                loop {
                    if thread_stop.load(Ordering::Relaxed) {
                        return;
                    }
                    match capture.recv_timeout(std::time::Duration::from_millis(50)) {
                        Some(pcm) => {
                            for packet in encoder.push_pcm(&pcm) {
                                if !send(restdesk_protocol::FrameKind::AudioFrame, packet) {
                                    return;
                                }
                            }
                        }
                        None => {}
                    }
                }
            });
        let handle = match spawned {
            Ok(handle) => Some(handle),
            Err(e) => {
                log::warn!("创建语音通话采集线程失败: {e}");
                None
            }
        };
        Self { stop, handle }
    }

    /// 停止语音通话采集并等待线程退出。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for VoiceCaptureHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// 共享的内存输出设备，测试可读取播放内容。
    struct SharedSink {
        format: AudioFormatInfo,
        written: Arc<Mutex<Vec<f32>>>,
        max_samples: usize,
    }

    impl AudioSink for SharedSink {
        fn format(&self) -> AudioFormatInfo {
            self.format
        }

        fn write(&mut self, samples: &[f32]) {
            let mut buf = self.written.lock().unwrap_or_else(|e| e.into_inner());
            buf.extend_from_slice(samples);
            if buf.len() > self.max_samples {
                let excess = buf.len() - self.max_samples;
                buf.drain(..excess);
            }
        }

        fn clear(&mut self) {
            self.written
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }

        fn buffered_samples(&self) -> usize {
            self.written.lock().unwrap_or_else(|e| e.into_inner()).len()
        }
    }

    fn shared_sink_factory(
        format: AudioFormatInfo,
    ) -> (
        Arc<Mutex<Vec<f32>>>,
        impl FnMut() -> Result<Box<dyn AudioSink>, PlatformError> + Send + 'static,
    ) {
        let written = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&written);
        let factory = move || -> Result<Box<dyn AudioSink>, PlatformError> {
            Ok(Box::new(SharedSink {
                format,
                written: Arc::clone(&shared),
                max_samples: format.sample_rate as usize * format.channels as usize * 3,
            }))
        };
        (written, factory)
    }

    fn encode_packet(rate: i32, channels: usize, frames: usize, freq: f32) -> Vec<u8> {
        let mut encoder =
            OpusEncoder::new(rate, channels, Application::RestrictedLowDelay).unwrap();
        let mut pcm = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            let s = (i as f32 * std::f32::consts::TAU * freq / rate as f32).sin() * 0.4;
            for _ in 0..channels {
                pcm.push(s);
            }
        }
        let mut out = vec![0u8; 4096];
        let n = encoder.encode(&pcm, frames, &mut out).unwrap();
        out.truncate(n);
        out
    }

    #[test]
    fn 解码同格式音频包并写入输出设备() {
        let (written, factory) = shared_sink_factory(AudioFormatInfo::new(48_000, 2));
        let mut playback = AudioPlayback::with_sink_factory(factory);
        playback.set_format(48_000, 2);
        let packet = encode_packet(48_000, 2, 480, 440.0);
        playback.handle_frame(&packet);
        let buf = written.lock().unwrap();
        assert!(!buf.is_empty());
        assert!(
            buf.iter().any(|&s| s.abs() > 1e-4),
            "解码输出应包含有效波形"
        );
    }

    #[test]
    fn 重采样与单声道转立体声输出() {
        let (written, factory) = shared_sink_factory(AudioFormatInfo::new(48_000, 2));
        let mut playback = AudioPlayback::with_sink_factory(factory);
        playback.set_format(24_000, 1);
        let packet = encode_packet(24_000, 1, 240, 440.0);
        playback.handle_frame(&packet);
        let buf = written.lock().unwrap();
        assert!(!buf.is_empty());
        assert!(buf.iter().step_by(2).any(|&s| s.abs() > 1e-4));
        assert!(buf.iter().skip(1).step_by(2).any(|&s| s.abs() > 1e-4));
        assert!(
            buf.len() >= 800 && buf.len() <= 1000,
            "实际输出 {} 采样",
            buf.len()
        );
    }

    #[test]
    fn 非法数据包与不支持的格式不会崩溃() {
        let (written, factory) = shared_sink_factory(AudioFormatInfo::new(48_000, 2));
        let mut playback = AudioPlayback::with_sink_factory(factory);
        playback.handle_frame(b"no-format-yet");
        playback.set_format(12_345, 2);
        playback.set_format(48_000, 3);
        playback.set_format(48_000, 2);
        playback.handle_frame(&[0xFF; 64]);
        assert!(written.lock().unwrap().is_empty());
        let packet = encode_packet(48_000, 2, 480, 660.0);
        playback.handle_frame(&packet);
        assert!(!written.lock().unwrap().is_empty());
    }

    #[test]
    fn 格式变化时重建解码器并清空旧缓冲() {
        let (written, factory) = shared_sink_factory(AudioFormatInfo::new(48_000, 2));
        let mut playback = AudioPlayback::with_sink_factory(factory);
        playback.set_format(48_000, 2);
        let packet = encode_packet(48_000, 2, 480, 440.0);
        playback.handle_frame(&packet);
        assert!(!written.lock().unwrap().is_empty());
        playback.set_format(24_000, 1);
        assert!(written.lock().unwrap().is_empty(), "切换格式后应清空旧缓冲");
        let packet = encode_packet(24_000, 1, 240, 550.0);
        playback.handle_frame(&packet);
        assert!(!written.lock().unwrap().is_empty());
    }

    #[test]
    fn 播放线程异步解码并支持停止() {
        let (written, factory) = shared_sink_factory(AudioFormatInfo::new(48_000, 2));
        let mut player = AudioPlayer::with_sink_factory(factory);
        player.set_format(48_000, 2);
        let packet = encode_packet(48_000, 2, 480, 440.0);
        player.push_frame(packet);
        let deadline = Instant::now() + Duration::from_secs(2);
        while written.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!written.lock().unwrap().is_empty());
        player.stop();
        assert!(!written.lock().unwrap().is_empty());
    }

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
        let half = vec![0.1f32; 480];
        assert!(enc.push_pcm(&half).is_empty());
        assert_eq!(enc.push_pcm(&half).len(), 1);
    }

    #[test]
    fn 静音门限约_8_秒后暂停并可被非零音频唤醒() {
        let mut enc = AudioEncoder::new(AudioFormatInfo::new(48_000, 1)).unwrap();
        let silence = vec![0.0f32; 480];
        for _ in 0..=MAX_AUDIO_ZERO_COUNT {
            assert!(enc.should_encode(&silence));
        }
        assert!(!enc.should_encode(&silence));
        assert!(!enc.should_encode(&silence));
        assert!(enc.should_encode(&[0.25f32; 480]));
        assert!(enc.should_encode(&silence));
    }

    #[test]
    fn 重采样输入到_10ms_输出帧() {
        let mut enc = AudioEncoder::new(AudioFormatInfo::new(44_100, 2)).unwrap();
        assert_eq!(enc.format().sample_rate, 24_000);
        let mut total = 0usize;
        let chunk: Vec<f32> = (0..441 * 2)
            .map(|i| ((i % 31) as f32 - 15.0) / 100.0)
            .collect();
        for _ in 0..12 {
            total += enc.push_pcm(&chunk).len();
        }
        assert!(total >= 10 && total <= 14, "实际输出 {total} 帧");
    }
}
