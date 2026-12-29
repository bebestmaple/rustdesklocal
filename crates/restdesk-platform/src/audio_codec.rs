//! 远程音频与语音通话共用的 Opus 编解码、重采样与后台播放线程。
//!
//! 主控端播放远端音频、被控端/主控端语音通话相互收发麦克风音频均复用本模块，
//! 避免在各 crate 中重复实现 Opus 编码、解码与输出设备播放逻辑。

use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use opus_pure::{Application, MAX_PACKET_SAMPLES, OpusDecoder, OpusEncoder};
use restdesk_protocol::message::{AudioFormatMsg, MAX_AUDIO_FRAME_DATA, encode_msg};

use crate::PlatformError;
use crate::audio::{
    AudioFormatInfo, AudioSink, create_default_audio_sink, is_supported_audio_channels, rechannel,
    select_opus_sample_rate,
};
use crate::audio_resampler::{AudioResampler, AudioResamplerConfig};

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
    resampler: Option<AudioResampler>,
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
            Some(
                AudioResampler::new(AudioResamplerConfig {
                    input_rate: input.sample_rate,
                    output_rate,
                    channels: output_channels,
                })
                .map_err(|e| format!("创建音频重采样器失败: {e}"))?,
            )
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
            match rs.process(&converted) {
                Ok(output) => output,
                Err(e) => {
                    log::warn!("音频编码重采样失败: {e}");
                    Vec::new()
                }
            }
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
    resampler: Option<AudioResampler>,
    /// 写入输出设备的声道数
    sink_channels: u16,
    /// 解码输出暂存（最长 Opus 包 120ms）
    scratch: Vec<f32>,
}

/// 音频输出欠载/跳变去点击时长（毫秒），照搬 RustDesk `src/client/audio_playback.rs`。
pub(crate) const UNDERRUN_DECLICK_MS: usize = 5;
const MILLISECONDS_PER_SECOND: usize = 1_000;
/// 输出流失败后重试间隔，照搬 RustDesk `audio_playback_recovery.rs`。
const RECOVERY_INTERVAL: Duration = Duration::from_secs(1);
/// 新建输出流后等待设备回调启动的确认超时，照搬 RustDesk `STARTUP_CONFIRMATION_TIMEOUT`。
const STARTUP_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(5);
/// WASAPI 后端会报告该非致命线程优先级警告但继续运行，照搬 RustDesk 的过滤规则。
pub(crate) const PRIORITY_WARNING_PREFIX: &str = "SetThreadPriority failed: ";

/// 输出设备配置（去点击恢复所需）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AudioPlaybackConfig {
    pub sample_rate: u32,
    pub channels: usize,
}

/// 去点击恢复错误，对应 RustDesk `audio_playback.rs` 的 `AudioPlaybackError`。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AudioPlaybackError {
    InvalidConfig(AudioPlaybackConfig),
    IncompleteFrame { samples: usize, channels: usize },
    FrameCountOverflow,
}

impl fmt::Display for AudioPlaybackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(config) => write!(
                f,
                "非法的音频输出配置: sample_rate={}, channels={}",
                config.sample_rate, config.channels
            ),
            Self::IncompleteFrame { samples, channels } => {
                write!(f, "音频帧采样数 {samples} 不是声道数 {channels} 的整数倍")
            }
            Self::FrameCountOverflow => write!(f, "音频输出过渡帧数溢出"),
        }
    }
}

/// 欠载与显式清空造成的波形跳变平滑器。
///
/// 以下结构与方法照搬 RustDesk `src/client/audio_playback.rs` 的
/// `AudioPlaybackRecovery`（MIT）：在“有输入”与“静音”之间切换时，
/// 用 `UNDERRUN_DECLICK_MS`（5ms）线性淡入/淡出，避免波形突变产生爆音；
/// `clear()` 触发的不连续通过 `begin_discontinuity()` 重新从当前输出值开始淡变。
pub(crate) struct AudioPlaybackRecovery {
    channels: usize,
    transition_frames: usize,
    transition_frame: usize,
    had_input: bool,
    transition_start: Vec<f32>,
    output_frame: Vec<f32>,
}

impl AudioPlaybackRecovery {
    pub(crate) fn new(config: AudioPlaybackConfig) -> Result<Self, AudioPlaybackError> {
        if config.sample_rate == 0 || config.channels == 0 {
            return Err(AudioPlaybackError::InvalidConfig(config));
        }
        let transition_frames = (config.sample_rate as usize)
            .checked_mul(UNDERRUN_DECLICK_MS)
            .ok_or(AudioPlaybackError::FrameCountOverflow)?
            / MILLISECONDS_PER_SECOND;
        if transition_frames == 0 {
            return Err(AudioPlaybackError::InvalidConfig(config));
        }
        Ok(Self {
            channels: config.channels,
            transition_frames,
            transition_frame: transition_frames,
            had_input: false,
            transition_start: vec![0.0; config.channels],
            output_frame: vec![0.0; config.channels],
        })
    }

    pub(crate) fn process_frame(
        &mut self,
        input: Option<&[f32]>,
    ) -> Result<&[f32], AudioPlaybackError> {
        if input.is_some_and(|frame| frame.len() != self.channels) {
            return Err(AudioPlaybackError::IncompleteFrame {
                samples: input.map_or(0, <[f32]>::len),
                channels: self.channels,
            });
        }
        self.begin_transition(input.is_some());
        let target_weight = self.advance_transition();
        for channel in 0..self.channels {
            let target = input.map_or(0.0, |frame| frame[channel]);
            self.output_frame[channel] =
                self.transition_start[channel] * (1.0 - target_weight) + target * target_weight;
        }
        Ok(&self.output_frame)
    }

    pub(crate) fn begin_discontinuity(&mut self) {
        self.transition_start.copy_from_slice(&self.output_frame);
        self.transition_frame = 0;
    }

    fn begin_transition(&mut self, has_input: bool) {
        if has_input == self.had_input {
            return;
        }
        self.transition_start.copy_from_slice(&self.output_frame);
        self.transition_frame = 0;
        self.had_input = has_input;
    }

    fn advance_transition(&mut self) -> f32 {
        if self.transition_frame >= self.transition_frames {
            return 1.0;
        }
        self.transition_frame += 1;
        self.transition_frame as f32 / self.transition_frames as f32
    }
}

/// 输出流失败恢复状态，对应 RustDesk `audio_playback_recovery.rs` 的 `PlaybackRecovery`。
#[derive(Default)]
struct PlaybackRecovery {
    format: Option<AudioFormatMsg>,
    retry_at: Option<Instant>,
    restart_not_before: Option<Instant>,
    awaiting_callback: bool,
    startup_deadline: Option<Instant>,
}

/// 同步的音频解码播放器（在独立线程中使用，也可在测试中直接驱动）。
pub struct AudioPlayback {
    sink_factory: Box<dyn FnMut() -> Result<Box<dyn AudioSink>, PlatformError> + Send>,
    sink: Option<Box<dyn AudioSink>>,
    state: Option<DecoderState>,
    decode_errors: u64,
    recovery: PlaybackRecovery,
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
            recovery: PlaybackRecovery::default(),
        }
    }

    /// 按 RustDesk `clear_playback_stream` 清理旧输出流，但保留重试/缓冲状态。
    fn clear_playback_stream(&mut self) {
        // 丢弃 CPAL 输出流可能等待其音频线程退出，只能在拥有者线程执行，不能在回调中调用。
        if let Some(sink) = self.sink.as_ref() {
            let _ = sink.take_failure();
        }
        self.sink = None;
        let recovery = std::mem::take(&mut self.recovery);
        self.recovery.format = recovery.format;
        self.recovery.retry_at = recovery.retry_at;
        self.recovery.restart_not_before = recovery.restart_not_before;
    }

    /// 打开新的输出设备并按远端格式重建重采样器（对应 RustDesk `restart_playback`）。
    fn open_sink(&mut self) -> Result<(), PlatformError> {
        let mut sink = (self.sink_factory)()?;
        let info = sink.format();
        if info.sample_rate == 0 || info.channels == 0 {
            return Err(PlatformError::Api("音频输出设备返回了无效格式".to_string()));
        }
        sink.clear();
        if let Some(state) = self.state.as_mut() {
            let sink_channels = info.channels.max(1);
            state.sink_channels = sink_channels;
            state.resampler = if info.sample_rate != state.format.sample_rate {
                Some(
                    AudioResampler::new(AudioResamplerConfig {
                        input_rate: state.format.sample_rate,
                        output_rate: info.sample_rate,
                        channels: sink_channels,
                    })
                    .map_err(|e| PlatformError::Api(format!("创建音频重采样器失败: {e}")))?,
                )
            } else {
                None
            };
        }
        log::info!(
            "音频输出已就绪: {} Hz / {} 声道",
            info.sample_rate,
            info.channels
        );
        self.sink = Some(sink);
        Ok(())
    }

    /// 记录一次输出流启动结果；成功时等待最多 5 秒确认设备回调真正开始运行。
    fn finish_playback_start(&mut self, result: Result<(), PlatformError>, now: Instant) {
        let retry_at = now + RECOVERY_INTERVAL;
        self.recovery.restart_not_before = Some(retry_at);
        match result {
            Ok(()) => {
                self.recovery.retry_at = None;
                self.recovery.awaiting_callback = true;
                self.recovery.startup_deadline = Some(now + STARTUP_CONFIRMATION_TIMEOUT);
                log::info!("音频输出流已打开，等待输出回调确认");
            }
            Err(error) => {
                self.clear_playback_stream();
                self.recovery.retry_at = Some(retry_at);
                log::warn!(
                    "打开本机音频输出设备失败，声音将静音播放并在 {:?} 后重试: {error}",
                    RECOVERY_INTERVAL
                );
            }
        }
    }

    /// 新流打开后迟迟没有收到设备回调（无声卡死）时判定启动失败。
    fn playback_start_timed_out(&mut self, now: Instant) -> bool {
        if !self.recovery.awaiting_callback
            || self
                .sink
                .as_ref()
                .is_some_and(|sink| sink.callback_started())
            || !self.recovery.startup_deadline.is_some_and(|due| now >= due)
        {
            return false;
        }
        self.recovery.awaiting_callback = false;
        self.recovery.startup_deadline = None;
        log::error!(
            "等待音频输出回调超时（{} 秒）",
            STARTUP_CONFIRMATION_TIMEOUT.as_secs()
        );
        true
    }

    fn report_pending(&self) -> bool {
        self.sink.as_ref().is_some_and(|sink| sink.take_failure())
    }

    /// 按 RustDesk `recover_playback_with` 检查输出流错误/回调超时并重建默认输出流。
    fn recover_playback_at(&mut self, now: Instant) {
        let mut failed = self.report_pending();
        if self.recovery.awaiting_callback
            && self
                .sink
                .as_ref()
                .is_some_and(|sink| sink.callback_started())
        {
            self.recovery.awaiting_callback = false;
            self.recovery.startup_deadline = None;
            log::info!("音频输出回调已启动");
        }
        if self.playback_start_timed_out(now) {
            failed = true;
        }
        if failed {
            self.clear_playback_stream();
            self.recovery.retry_at = Some(
                self.recovery
                    .restart_not_before
                    .map_or(now, |due| due.max(now)),
            );
        }
        if !self.recovery.retry_at.is_some_and(|due| now >= due) {
            return;
        }
        let Some(_format) = self.recovery.format else {
            return;
        };
        log::info!("正在当前默认音频输出设备上重建音频播放");
        let result = self.open_sink();
        self.finish_playback_start(result, now);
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
        self.clear_playback_stream();
        self.decode_errors = 0;
        self.state = Some(DecoderState {
            decoder,
            format,
            resampler: None,
            sink_channels: channels,
            scratch: vec![0.0; MAX_PACKET_SAMPLES * channels as usize],
        });
        self.recovery = PlaybackRecovery {
            format: Some(format),
            retry_at: None,
            restart_not_before: None,
            awaiting_callback: false,
            startup_deadline: None,
        };
        let now = Instant::now();
        let result = self.open_sink();
        self.finish_playback_start(result, now);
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
            match resampler.process(&converted) {
                Ok(output) => output,
                Err(e) => {
                    log::warn!("音频播放重采样失败: {e}");
                    Vec::new()
                }
            }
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
///
/// 参照 RustDesk `receive_with_recovery`：无音频包时按 `RECOVERY_INTERVAL` 超时唤醒，
/// 收到音频帧前也先检查输出流是否需要重建，格式消息则直接旁路恢复逻辑。
fn playback_thread_loop<F>(rx: Receiver<AudioCommand>, factory: F)
where
    F: FnMut() -> Result<Box<dyn AudioSink>, PlatformError> + Send + 'static,
{
    let mut playback = AudioPlayback::with_sink_factory(factory);
    loop {
        match rx.recv_timeout(RECOVERY_INTERVAL) {
            Ok(AudioCommand::Format(msg)) => {
                playback.set_format(msg.sample_rate, msg.channels);
            }
            Ok(AudioCommand::Frame(packet)) => {
                playback.recover_playback_at(Instant::now());
                playback.handle_frame(&packet);
            }
            Ok(AudioCommand::Clear) => playback.clear(),
            Ok(AudioCommand::Stop) => break,
            Err(RecvTimeoutError::Timeout) => {
                playback.recover_playback_at(Instant::now());
            }
            Err(RecvTimeoutError::Disconnected) => break,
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
                let Ok(bytes) = encode_msg(&encoder.format()) else {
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

    /// 照搬 RustDesk `audio_playback_tests.rs::smooths_underflow_and_explicit_audio_discontinuities`：
    /// 欠载与显式清空都不能产生超过 0.01 的相邻采样跳变，且过渡结束后恢复原始目标波形。
    #[test]
    fn 欠载与清空跳变平滑参照_rustdesk_恢复逻辑() {
        const SAMPLE_RATE: u32 = 48_000;
        const CHANNELS: usize = 2;
        const ACTIVE_FRAME: [f32; CHANNELS] = [0.8, -0.8];
        const OPPOSITE_ACTIVE_FRAME: [f32; CHANNELS] = [-0.8, 0.8];
        const ACTIVE_FRAMES: usize = 300;
        const SILENT_FRAMES: usize = 300;
        const TRANSITION_FRAMES: usize =
            SAMPLE_RATE as usize * UNDERRUN_DECLICK_MS / MILLISECONDS_PER_SECOND;
        const MAX_SAMPLE_STEP: f32 = 0.01;
        fn maximum_sample_step(samples: &[f32]) -> f32 {
            samples
                .windows(CHANNELS + 1)
                .map(|window| (window[CHANNELS] - window[0]).abs())
                .fold(0.0, f32::max)
        }
        for explicit_discontinuity in [false, true] {
            let config = AudioPlaybackConfig {
                sample_rate: SAMPLE_RATE,
                channels: CHANNELS,
            };
            let mut recovery = AudioPlaybackRecovery::new(config).unwrap();
            let mut output = Vec::new();
            for _ in 0..ACTIVE_FRAMES {
                output.extend_from_slice(recovery.process_frame(Some(&ACTIVE_FRAME)).unwrap());
            }
            let transition_end = TRANSITION_FRAMES * CHANNELS;
            assert_eq!(
                &output[transition_end - CHANNELS..transition_end],
                ACTIVE_FRAME.as_slice(),
                "explicit_discontinuity={explicit_discontinuity}"
            );
            let resumed_frame = if explicit_discontinuity {
                recovery.begin_discontinuity();
                &OPPOSITE_ACTIVE_FRAME
            } else {
                for _ in 0..SILENT_FRAMES {
                    output.extend_from_slice(recovery.process_frame(None).unwrap());
                }
                &ACTIVE_FRAME
            };
            for _ in 0..ACTIVE_FRAMES {
                output.extend_from_slice(recovery.process_frame(Some(resumed_frame)).unwrap());
            }
            let maximum = maximum_sample_step(&output);
            assert!(
                maximum <= MAX_SAMPLE_STEP,
                "step {maximum} exceeded {MAX_SAMPLE_STEP}, explicit={explicit_discontinuity}"
            );
            assert_eq!(
                &output[output.len() - CHANNELS..],
                resumed_frame,
                "explicit_discontinuity={explicit_discontinuity}"
            );
        }
    }

    /// 参照 RustDesk `audio_playback_recovery.rs`：输出流报告失效或等待回调超时后，
    /// 按 1 秒重试间隔重建当前默认输出设备，并恢复写入新设备。
    #[test]
    fn 输出流失败或回调超时后自动重建默认输出设备() {
        struct ControlledSink {
            format: AudioFormatInfo,
            written: Arc<Mutex<Vec<f32>>>,
            failed: Arc<std::sync::atomic::AtomicBool>,
            callback: Arc<std::sync::atomic::AtomicBool>,
        }
        impl AudioSink for ControlledSink {
            fn format(&self) -> AudioFormatInfo {
                self.format
            }
            fn write(&mut self, samples: &[f32]) {
                self.written
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(samples);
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
            fn take_failure(&self) -> bool {
                self.failed.swap(false, Ordering::SeqCst)
            }
            fn callback_started(&self) -> bool {
                self.callback.load(Ordering::Acquire)
            }
        }
        let created = Arc::new(Mutex::new(0usize));
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let callback = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let written = Arc::new(Mutex::new(Vec::new()));
        let factory = {
            let created = Arc::clone(&created);
            let failed = Arc::clone(&failed);
            let callback = Arc::clone(&callback);
            let written = Arc::clone(&written);
            move || -> Result<Box<dyn AudioSink>, PlatformError> {
                *created.lock().unwrap() += 1;
                Ok(Box::new(ControlledSink {
                    format: AudioFormatInfo::new(48_000, 2),
                    written: Arc::clone(&written),
                    failed: Arc::clone(&failed),
                    callback: Arc::clone(&callback),
                }))
            }
        };
        let mut playback = AudioPlayback::with_sink_factory(factory);
        playback.set_format(48_000, 2);
        assert_eq!(*created.lock().unwrap(), 1);
        // 回调启动确认成功后不再重复创建
        callback.store(true, Ordering::Release);
        let start = Instant::now();
        playback.recover_playback_at(start);
        assert_eq!(*created.lock().unwrap(), 1);

        // 输出流报告错误：先清理失效流，到重试时间后在新的默认设备上重建
        failed.store(true, Ordering::SeqCst);
        playback.recover_playback_at(start + Duration::from_millis(10));
        assert!(playback.sink.is_none(), "失效输出流应先释放");
        assert_eq!(*created.lock().unwrap(), 1, "未到重试间隔不应重建");
        playback.recover_playback_at(start + RECOVERY_INTERVAL + Duration::from_millis(10));
        assert_eq!(*created.lock().unwrap(), 2, "到重试时间应重建输出流");
        let packet = encode_packet(48_000, 2, 480, 440.0);
        playback.handle_frame(&packet);
        assert!(
            written.lock().unwrap().iter().any(|&s| s.abs() > 1e-4),
            "重建后的输出设备应恢复播放"
        );

        // 新一轮流打开后 5 秒内没有设备回调：判定启动超时并立即重建
        callback.store(false, Ordering::Release);
        let timed_out_at = start + Duration::from_secs(7);
        playback.recover_playback_at(timed_out_at);
        assert_eq!(*created.lock().unwrap(), 3, "启动超时应重建输出流");
        assert!(
            playback.recovery.awaiting_callback,
            "新流应重新等待回调确认"
        );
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
