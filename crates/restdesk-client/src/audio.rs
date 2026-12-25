//! 主控端远程音频播放：接收被控端下发的 `AudioFormat` / `AudioFrame`，用 Opus 解码，
//! 必要时重采样并转换声道，再写入本机默认音频输出设备。
//!
//! 参照 RustDesk 的客户端播放链路：
//! - 收到音频格式后创建对应采样率/声道的解码器；
//! - 对端采样率或声道与本机输出设备不一致时重采样/声道转换；
//! - 解码失败只记录日志，不中断会话；
//! - 本机没有音频输出设备时静默降级，不影响屏幕与输入。

use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use opus_pure::{MAX_PACKET_SAMPLES, OpusDecoder};
use restdesk_platform::PlatformError;
use restdesk_platform::audio::{
    AudioFormatInfo, AudioSink, LinearResampler, create_default_audio_sink, rechannel,
};
use restdesk_protocol::message::{AudioFormatMsg, MAX_AUDIO_FRAME_DATA};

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

    /// 应用被控端下发的音频格式（采样率与声道数）。
    ///
    /// 相同的格式重复下发时不会重建解码器；格式变化或首次配置时重建解码器并清空输出缓冲。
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
                        "远程音频输出已就绪: {} Hz / {} 声道",
                        info.sample_rate,
                        info.channels
                    );
                    self.sink = Some(sink);
                }
                Err(e) => {
                    log::warn!("打开本机音频输出设备失败，远程声音将静音播放: {e}");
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
        log::debug!(
            "远程音频解码器已配置: {} Hz / {} 声道",
            sample_rate,
            channels
        );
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
                    log::debug!("解码远程音频帧失败（累计 {} 次）: {e}", self.decode_errors);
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

/// 独立线程音频播放器：界面线程只投递命令，解码与播放不阻塞事件循环。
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
            .name("restdesk-client-audio".to_string())
            .spawn(move || {
                playback_thread_loop(rx, factory);
            }) {
            Ok(handle) => Some(handle),
            Err(e) => {
                log::warn!("创建远程音频播放线程失败: {e}");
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

    /// 投递一个远端 Opus 音频包。
    pub fn push_frame(&self, packet: Vec<u8>) {
        let _ = self.tx.send(AudioCommand::Frame(packet));
    }

    /// 清空本机缓冲的待播放声音（关闭声音开关时调用）。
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
    log::debug!("主控端音频播放线程已退出");
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus_pure::{Application, OpusEncoder};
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
        // 远端 24kHz 单声道，本机输出 48kHz 立体声
        let (written, factory) = shared_sink_factory(AudioFormatInfo::new(48_000, 2));
        let mut playback = AudioPlayback::with_sink_factory(factory);
        playback.set_format(24_000, 1);
        let packet = encode_packet(24_000, 1, 240, 440.0);
        playback.handle_frame(&packet);
        let buf = written.lock().unwrap();
        assert!(!buf.is_empty());
        // 立体声交错：左右声道都存在有效波形
        assert!(buf.iter().step_by(2).any(|&s| s.abs() > 1e-4));
        assert!(buf.iter().skip(1).step_by(2).any(|&s| s.abs() > 1e-4));
        // 输出采样数应接近 2 倍（10ms 48kHz 立体声≈960 个采样），允许流式重采样首帧延迟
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
        // 乱码包应被安全忽略
        playback.handle_frame(&[0xFF; 64]);
        assert!(written.lock().unwrap().is_empty());
        // 后续合法包仍可正常解码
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
}
