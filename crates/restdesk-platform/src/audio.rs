//! 远程音频公共能力：格式协商、流式重采样、声道转换，以及音频采集/输出抽象。
//!
//! 参照 RustDesk 的音频链路：
//! - Windows 默认采集默认输出设备的 WASAPI 系统声音环回；
//! - 可选音频输入设备（麦克风等）时按名称切换为对应输入设备，空名称保持系统声音环回；
//! - 编码采样率映射到 Opus 支持的 8/12/16/24/48 kHz，声道固定为单声道或立体声；
//! - 每 10ms 一帧（`AUDIO_PACKETS_PER_SECOND = 100`），保证低延迟。
//!
//! 真实 WASAPI 实现位于 [`crate::windows_audio`]；其它平台返回“不支持”，
//! 测试与自检可使用 [`SyntheticAudioCapture`] 与内存输出替身。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::PlatformError;

/// 每秒钟的音频包数（10ms 一帧，与 RustDesk 一致）。
pub const AUDIO_PACKETS_PER_SECOND: u32 = 100;
/// 远程音频最多双声道（与 RustDesk `is_supported_audio_channel_count` 一致）。
pub const MAX_AUDIO_CHANNELS: u16 = 2;

/// 音频流参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormatInfo {
    /// 采样率（Hz）
    pub sample_rate: u32,
    /// 交错声道数
    pub channels: u16,
}

impl AudioFormatInfo {
    /// 创建音频格式。
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        Self {
            sample_rate,
            channels,
        }
    }

    /// 每帧（每声道一个采样）的交错采样数。
    pub fn samples_for_frames(&self, frames: usize) -> usize {
        frames.saturating_mul(self.channels as usize)
    }

    /// 10ms 音频帧包含的每声道采样数。
    pub fn packet_frames(&self) -> usize {
        (self.sample_rate / AUDIO_PACKETS_PER_SECOND) as usize
    }

    /// 10ms 音频帧包含的交错采样数。
    pub fn packet_samples(&self) -> usize {
        self.samples_for_frames(self.packet_frames())
    }
}

/// 将设备采样率映射为 Opus 支持的采样率（与 RustDesk 捕获端规则一致）。
pub fn select_opus_sample_rate(device_rate: u32) -> u32 {
    if device_rate < 12_000 {
        8_000
    } else if device_rate < 16_000 {
        12_000
    } else if device_rate < 24_000 {
        16_000
    } else if device_rate < 48_000 {
        24_000
    } else {
        48_000
    }
}

/// 声道数是否为远程音频支持的单声道/立体声。
pub fn is_supported_audio_channels(channels: u16) -> bool {
    (1..=MAX_AUDIO_CHANNELS).contains(&channels)
}

/// 系统音频采集器：阻塞等待设备回调送来的 PCM 块（交错 `f32`，范围约 -1.0..=1.0）。
///
/// 格式为设备的原生采样率与声道数，由上层负责重采样与声道转换。
pub trait AudioCapture {
    /// 采集流的原生格式。
    fn format(&self) -> AudioFormatInfo;
    /// 等待下一块 PCM，超时返回 `None`。
    fn recv_timeout(&mut self, timeout: Duration) -> Option<Vec<f32>>;
}

/// 音频输出设备抽象：播放端把重采样后的交错 `f32` 写入内部缓冲区。
pub trait AudioSink {
    /// 输出设备的原生格式。
    fn format(&self) -> AudioFormatInfo;
    /// 写入交错 `f32`（设备采样率与声道数）；缓冲过长时丢弃最旧数据。
    fn write(&mut self, samples: &[f32]);
    /// 清空未播放的数据。
    fn clear(&mut self);
    /// 当前缓冲的采样数（交错计数）。
    fn buffered_samples(&self) -> usize;
    /// 取出并报告输出流错误；返回 true 表示输出流已失效，需要重建。
    /// 默认实现永不失败，供测试替身使用。
    fn take_failure(&self) -> bool {
        false
    }
    /// 输出设备回调是否已经开始运行（用于确认新建流没有无声卡死）。
    /// 默认视为已启动，供测试替身使用。
    fn callback_started(&self) -> bool {
        true
    }
}

/// 把输入声道转换为目标声道（交错 `f32`）。
///
/// - 单声道转立体声：左右声道复制；
/// - 立体声转单声道：左右取平均；
/// - 多于两个声道转立体声：偶/奇声道分别求和后按声道数归一（近似下混）；
/// - 其它组合：能平均时平均，无法映射时原样返回。
pub fn rechannel(input: &[f32], in_channels: u16, out_channels: u16) -> Vec<f32> {
    if in_channels == out_channels || in_channels == 0 || out_channels == 0 {
        return input.to_vec();
    }
    let in_ch = in_channels as usize;
    let out_ch = out_channels as usize;
    let frames = input.len() / in_ch;
    let mut out = Vec::with_capacity(frames * out_ch);
    if out_ch == 1 {
        for frame in input.chunks_exact(in_ch) {
            let sum: f32 = frame.iter().sum();
            out.push(sum / in_ch as f32);
        }
        return out;
    }
    if out_ch == 2 {
        if in_ch == 1 {
            for &s in &input[..frames] {
                out.push(s);
                out.push(s);
            }
        } else {
            // 多声道近似下混：偶声道进左、奇声道进右，保留常见立体声布局
            let mut left_sum = 0.0f32;
            let mut left_count = 0usize;
            let mut right_sum = 0.0f32;
            let mut right_count = 0usize;
            for frame in input.chunks_exact(in_ch) {
                for (i, &s) in frame.iter().enumerate() {
                    if i % 2 == 0 {
                        left_sum += s;
                        left_count += 1;
                    } else {
                        right_sum += s;
                        right_count += 1;
                    }
                }
                out.push(if left_count > 0 {
                    left_sum / left_count as f32
                } else {
                    0.0
                });
                out.push(if right_count > 0 {
                    right_sum / right_count as f32
                } else {
                    0.0
                });
                left_sum = 0.0;
                right_sum = 0.0;
                left_count = 0;
                right_count = 0;
            }
        }
        return out;
    }
    input.to_vec()
}

/// 流式线性插值重采样器（带跨回调状态）。
///
/// 对每个声道独立做线性插值，支持任意输入块大小；首次输出位于第一个输入帧，
/// 末尾会保留一帧等待下一块输入，避免块边界处出现相位跳变。
pub struct LinearResampler {
    in_rate: u32,
    out_rate: u32,
    channels: u16,
    /// 已输出的下一采样在输入帧坐标中的位置（跨输入块累加）
    out_pos: f64,
    /// 已处理的输入帧总数（作为下一块的坐标起点）
    frames_seen: u64,
    /// 上一输入帧（交错）
    prev: Vec<f32>,
    have_prev: bool,
}

impl LinearResampler {
    /// 创建重采样器；采样率为 0 时按 1 处理，声道数为 0 时按 1 处理。
    pub fn new(in_rate: u32, out_rate: u32, channels: u16) -> Self {
        Self {
            in_rate: in_rate.max(1),
            out_rate: out_rate.max(1),
            channels: channels.max(1),
            out_pos: 0.0,
            frames_seen: 0,
            prev: vec![0.0; channels.max(1) as usize],
            have_prev: false,
        }
    }

    /// 清空内部状态（重新开始一段音频流时调用）。
    pub fn reset(&mut self) {
        self.out_pos = 0.0;
        self.frames_seen = 0;
        self.have_prev = false;
        self.prev.fill(0.0);
    }

    /// 重采样一段交错 `f32` 数据。
    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if self.in_rate == self.out_rate || input.is_empty() {
            return input.to_vec();
        }
        let ch = self.channels as usize;
        let frames = input.len() / ch;
        if frames == 0 {
            return Vec::new();
        }
        let step = self.in_rate as f64 / self.out_rate as f64;
        let mut out =
            Vec::with_capacity(((frames as f64 / step).ceil() as usize + 1).saturating_mul(ch));
        let base = self.frames_seen as f64;
        let mut i = 0usize;
        if !self.have_prev {
            // 首帧直接输出
            let first = &input[..ch];
            out.extend_from_slice(first);
            self.prev.copy_from_slice(first);
            self.have_prev = true;
            self.out_pos = base + step;
            i = 1;
        }
        while i < frames {
            let cur = &input[i * ch..(i + 1) * ch];
            let current_index = base + i as f64;
            while self.out_pos < current_index {
                let frac = (self.out_pos - (current_index - 1.0)).clamp(0.0, 1.0) as f32;
                for c in 0..ch {
                    let a = self.prev[c];
                    let b = cur[c];
                    out.push(a + (b - a) * frac);
                }
                self.out_pos += step;
            }
            self.prev.copy_from_slice(cur);
            i += 1;
        }
        self.frames_seen = self.frames_seen.saturating_add(frames as u64);
        out
    }
}

/// 合成音频采集源（测试/自检用）：按 10ms 节拍生成 440Hz 正弦波。
///
/// 既不访问声卡也不依赖真实系统声音，格式默认为 48kHz 双声道。
pub struct SyntheticAudioCapture {
    format: AudioFormatInfo,
    phase: f64,
    chunk_frames: usize,
    next_emit: Instant,
}

impl SyntheticAudioCapture {
    /// 使用指定格式创建合成采集源（建议采样率 48kHz、声道 1 或 2）。
    pub fn new(format: AudioFormatInfo) -> Self {
        let frames = format.packet_frames().max(1);
        Self {
            format,
            phase: 0.0,
            chunk_frames: frames,
            next_emit: Instant::now(),
        }
    }

    /// 默认 48kHz 双声道合成采集源。
    pub fn stereo_48k() -> Self {
        Self::new(AudioFormatInfo::new(48_000, 2))
    }
}

impl AudioCapture for SyntheticAudioCapture {
    fn format(&self) -> AudioFormatInfo {
        self.format
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Option<Vec<f32>> {
        let now = Instant::now();
        if now < self.next_emit {
            let wait = (self.next_emit - now).min(timeout.min(Duration::from_millis(10)));
            std::thread::sleep(wait);
        }
        self.next_emit = Instant::now() + Duration::from_millis(10);
        let ch = self.format.channels.max(1) as usize;
        let mut out = Vec::with_capacity(self.chunk_frames * ch);
        let step = std::f64::consts::TAU * 440.0 / self.format.sample_rate.max(1) as f64;
        for _ in 0..self.chunk_frames {
            let sample = (self.phase.sin() * 0.25) as f32;
            self.phase += step;
            if self.phase >= std::f64::consts::TAU {
                self.phase -= std::f64::consts::TAU;
            }
            for _ in 0..ch {
                out.push(sample);
            }
        }
        Some(out)
    }
}

/// 内存音频输出替身（测试用）：记录写入的采样并模拟缓冲上限。
pub struct MemoryAudioSink {
    format: AudioFormatInfo,
    buffer: VecDeque<f32>,
    max_samples: usize,
    total_written: usize,
}

impl MemoryAudioSink {
    /// 按输出格式与最大缓冲长度（毫秒）创建。
    pub fn new(format: AudioFormatInfo, max_buffer_ms: u32) -> Self {
        let max_samples =
            (format.sample_rate as usize * format.channels as usize * max_buffer_ms as usize
                / 1000)
                .max(1);
        Self {
            format,
            buffer: VecDeque::with_capacity(max_samples),
            max_samples,
            total_written: 0,
        }
    }

    /// 取出当前缓冲内容（测试可 inspect 后清空）。
    pub fn take_buffer(&mut self) -> Vec<f32> {
        self.buffer.drain(..).collect()
    }

    /// 累计写入的采样数（含被覆盖丢弃的部分）。
    pub fn total_written(&self) -> usize {
        self.total_written
    }
}

impl AudioSink for MemoryAudioSink {
    fn format(&self) -> AudioFormatInfo {
        self.format
    }

    fn write(&mut self, samples: &[f32]) {
        self.total_written = self.total_written.saturating_add(samples.len());
        for &s in samples {
            if self.buffer.len() >= self.max_samples {
                self.buffer.pop_front();
            }
            self.buffer.push_back(s);
        }
    }

    fn clear(&mut self) {
        self.buffer.clear();
    }

    fn buffered_samples(&self) -> usize {
        self.buffer.len()
    }
}

/// 创建默认输出设备的音频播放器（Windows 使用 WASAPI）。
pub fn create_default_audio_sink() -> Result<Box<dyn AudioSink>, PlatformError> {
    #[cfg(windows)]
    {
        crate::windows_audio::create_system_audio_sink()
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported("音频输出"))
    }
}

/// 创建系统声音采集器（Windows 使用 WASAPI 环回）。
pub fn create_system_audio_capture() -> Result<Box<dyn AudioCapture>, PlatformError> {
    create_audio_capture_for("")
}

/// 创建默认音频输入设备（麦克风）的采集器，供语音通话使用。
pub fn create_default_audio_input_capture() -> Result<Box<dyn AudioCapture>, PlatformError> {
    #[cfg(windows)]
    {
        crate::windows_audio::create_default_audio_input_capture()
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported("音频输入采集"))
    }
}

/// 列出可用音频输入设备名称（如麦克风）；Windows 使用 CPAL 枚举，其它平台返回空列表。
///
/// 参照 RustDesk 的音频输入设备设置：界面在列表前追加「系统声音」选项，
/// 选择「系统声音」对应空字符串（默认输出设备的环回采集）。
pub fn list_audio_input_devices() -> Vec<String> {
    #[cfg(windows)]
    {
        crate::windows_audio::list_audio_input_devices()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// 按音频输入设备名称创建采集器。
///
/// - `input` 为空：沿用 RustDesk 的做法，采集默认输出设备的系统声音环回；
/// - `input` 非空：按名称匹配输入设备（麦克风等）并采集其默认输入格式；
///   未找到时回退默认输入设备（与 RustDesk 一致）。
pub fn create_audio_capture_for(input: &str) -> Result<Box<dyn AudioCapture>, PlatformError> {
    #[cfg(windows)]
    {
        crate::windows_audio::create_audio_capture_for(input)
    }
    #[cfg(not(windows))]
    {
        let _ = input;
        Err(PlatformError::Unsupported("音频采集"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 音频输入设备列表无空项且不重复() {
        let devices = list_audio_input_devices();
        for (i, name) in devices.iter().enumerate() {
            assert!(!name.is_empty(), "输入设备名称不应为空");
            assert!(!devices[..i].contains(name), "输入设备名称不应重复: {name}");
        }
    }

    #[test]
    fn 采样率映射遵循_opus_档位() {
        assert_eq!(select_opus_sample_rate(8_000), 8_000);
        assert_eq!(select_opus_sample_rate(11_025), 8_000);
        assert_eq!(select_opus_sample_rate(12_000), 12_000);
        assert_eq!(select_opus_sample_rate(16_000), 16_000);
        assert_eq!(select_opus_sample_rate(22_050), 16_000);
        assert_eq!(select_opus_sample_rate(24_000), 24_000);
        assert_eq!(select_opus_sample_rate(32_000), 24_000);
        // RustDesk 对 44.1kHz 也编码为 24kHz，48kHz 及以上才使用 48kHz
        assert_eq!(select_opus_sample_rate(44_100), 24_000);
        assert_eq!(select_opus_sample_rate(48_000), 48_000);
        assert_eq!(select_opus_sample_rate(96_000), 48_000);
    }

    #[test]
    fn 音频格式帧布局与声道校验() {
        let fmt = AudioFormatInfo::new(48_000, 2);
        assert_eq!(fmt.packet_frames(), 480);
        assert_eq!(fmt.packet_samples(), 960);
        assert_eq!(AudioFormatInfo::new(8_000, 1).packet_frames(), 80);
        assert!(is_supported_audio_channels(1));
        assert!(is_supported_audio_channels(2));
        assert!(!is_supported_audio_channels(0));
        assert!(!is_supported_audio_channels(6));
    }

    #[test]
    fn 声道转换单声道立体声互转() {
        assert_eq!(rechannel(&[0.5, -0.5], 1, 2), vec![0.5, 0.5, -0.5, -0.5]);
        assert_eq!(rechannel(&[0.5, -0.5, 1.0, 0.0], 2, 1), vec![0.0, 0.5]);
        assert_eq!(rechannel(&[0.1, 0.2], 2, 2), vec![0.1, 0.2]);
    }

    #[test]
    fn 多声道下混为立体声() {
        // 4 声道：偶声道（0,2）平均进左，奇声道（1,3）平均进右
        let out = rechannel(&[1.0, 0.0, 0.0, 1.0], 4, 2);
        assert_eq!(out, vec![0.5, 0.5]);
        let out = rechannel(&[0.2, 0.4, 0.6], 3, 1);
        assert!((out[0] - 0.4).abs() < 1e-6);
    }

    #[test]
    fn 重采样直通与零长度安全() {
        let mut rs = LinearResampler::new(48_000, 48_000, 2);
        assert_eq!(rs.process(&[0.1, 0.2, 0.3, 0.4]), vec![0.1, 0.2, 0.3, 0.4]);
        let mut rs = LinearResampler::new(44_100, 48_000, 2);
        assert!(rs.process(&[]).is_empty());
    }

    #[test]
    fn 重采样输出数量与分块无关() {
        let input_frames = 4410usize; // 100ms @ 44.1kHz
        let input: Vec<f32> = (0..input_frames)
            .flat_map(|i| [i as f32, -(i as f32)])
            .collect();
        let mut whole = LinearResampler::new(44_100, 48_000, 2);
        let out_whole = whole.process(&input);
        let mut chunked = LinearResampler::new(44_100, 48_000, 2);
        let mut out_chunked = Vec::new();
        for chunk in input.chunks(2 * 137) {
            out_chunked.extend_from_slice(&chunked.process(chunk));
        }
        // 流式保留一帧，输出数量在 1 帧内一致（48kHz 100ms ≈ 4800 帧）
        assert!(out_whole.len() % 2 == 0 && out_chunked.len() % 2 == 0);
        let whole_frames = out_whole.len() / 2;
        let chunk_frames = out_chunked.len() / 2;
        assert!((whole_frames as i64 - chunk_frames as i64).abs() <= 2);
        assert!((whole_frames as i64 - 4800).abs() <= 2);
        // 前几帧应与线性插值一致（正弦/线性信号无失真）
        assert!((out_whole[2] - 0.91875).abs() < 1e-3);
    }

    #[test]
    fn 重采样降采样与重置() {
        let mut rs = LinearResampler::new(96_000, 48_000, 1);
        let input: Vec<f32> = (0..960).map(|i| i as f32).collect();
        let out = rs.process(&input);
        // 96k -> 48k：100ms 输入应输出约 480 帧，保留一帧
        assert!((out.len() as i64 - 480).abs() <= 2);
        assert_eq!(out[0], 0.0);
        assert!(out[1] >= 1.0 && out[1] <= 4.0);
        rs.reset();
        let out2 = rs.process(&[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(out2[0], 1.0);
    }

    #[test]
    fn 合成采集源与内存输出替身() {
        let mut cap = SyntheticAudioCapture::stereo_48k();
        assert_eq!(cap.format(), AudioFormatInfo::new(48_000, 2));
        let pcm = cap.recv_timeout(Duration::from_millis(20)).unwrap();
        assert_eq!(pcm.len(), 960);
        assert!(pcm.iter().any(|&s| s != 0.0));
        let mut sink = MemoryAudioSink::new(AudioFormatInfo::new(48_000, 2), 10);
        sink.write(&[1.0; 20]);
        assert!(sink.buffered_samples() <= 960);
        assert_eq!(sink.total_written(), 20);
        sink.clear();
        assert_eq!(sink.buffered_samples(), 0);
    }
}
