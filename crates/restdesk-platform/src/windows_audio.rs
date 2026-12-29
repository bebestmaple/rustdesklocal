//! Windows 远程音频实现：CPAL/WASAPI 系统声音环回、音频输入设备采集与默认输出设备播放。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig, SupportedStreamConfig};

use crate::PlatformError;
use crate::audio::{AudioCapture, AudioFormatInfo, AudioSink};
use crate::audio_codec::{AudioPlaybackConfig, AudioPlaybackRecovery, PRIORITY_WARNING_PREFIX};

/// 输出缓冲上限（毫秒，与 RustDesk 的 3000ms 音频缓冲一致）。
const OUTPUT_BUFFER_MS: usize = 3000;
/// 采集队列最多缓存多少块回调数据，防止消费者卡死时内存增长。
const MAX_CAPTURE_CHUNKS: usize = 200;

fn api_err(context: &str, err: impl std::fmt::Display) -> PlatformError {
    PlatformError::Api(format!("{context}: {err}"))
}

struct CaptureQueue {
    chunks: VecDeque<Vec<f32>>,
    dropped: u64,
}

struct WindowsAudioCapture {
    _stream: cpal::Stream,
    format: AudioFormatInfo,
    shared: Arc<(Mutex<CaptureQueue>, Condvar)>,
}

impl AudioCapture for WindowsAudioCapture {
    fn format(&self) -> AudioFormatInfo {
        self.format
    }

    fn recv_timeout(&mut self, timeout: Duration) -> Option<Vec<f32>> {
        let (lock, cv) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
        if queue.chunks.is_empty() {
            let (guard, _) = cv
                .wait_timeout(queue, timeout)
                .unwrap_or_else(|e| e.into_inner());
            queue = guard;
        }
        queue.chunks.pop_front()
    }
}

fn build_capture_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    shared: Arc<(Mutex<CaptureQueue>, Condvar)>,
    label: &str,
) -> Result<cpal::Stream, PlatformError>
where
    T: SizedSample + 'static,
    f32: FromSample<T>,
{
    let shared_data = Arc::clone(&shared);
    let err_label = label.to_string();
    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                if data.is_empty() {
                    return;
                }
                let samples: Vec<f32> = data
                    .iter()
                    .map(|s| <f32 as FromSample<T>>::from_sample_(*s))
                    .collect();
                let (lock, cv) = &*shared_data;
                let mut queue = lock.lock().unwrap_or_else(|e| e.into_inner());
                if queue.chunks.len() >= MAX_CAPTURE_CHUNKS {
                    queue.dropped = queue.dropped.saturating_add(1);
                    return;
                }
                queue.chunks.push_back(samples);
                cv.notify_one();
            },
            move |err| {
                log::warn!("{err_label}错误: {err}");
            },
            None,
        )
        .map_err(|e| api_err(&format!("创建{label}流失败"), e))
}

/// 按已打开设备的默认格式创建采集流（系统声音环回与输入设备共用）。
fn create_capture_from_supported(
    device: cpal::Device,
    supported: SupportedStreamConfig,
    label: &str,
) -> Result<Box<dyn AudioCapture>, PlatformError> {
    let format = AudioFormatInfo::new(supported.sample_rate(), supported.channels());
    if format.sample_rate == 0 || format.channels == 0 {
        return Err(PlatformError::Api(format!("{label}返回了无效格式")));
    }
    let config = supported.config();
    let sample_format = supported.sample_format();
    let shared = Arc::new((
        Mutex::new(CaptureQueue {
            chunks: VecDeque::new(),
            dropped: 0,
        }),
        Condvar::new(),
    ));
    let stream = match sample_format {
        SampleFormat::F32 => {
            build_capture_stream::<f32>(&device, config, Arc::clone(&shared), label)?
        }
        SampleFormat::I16 => {
            build_capture_stream::<i16>(&device, config, Arc::clone(&shared), label)?
        }
        SampleFormat::U16 => {
            build_capture_stream::<u16>(&device, config, Arc::clone(&shared), label)?
        }
        SampleFormat::I32 => {
            build_capture_stream::<i32>(&device, config, Arc::clone(&shared), label)?
        }
        SampleFormat::U32 => {
            build_capture_stream::<u32>(&device, config, Arc::clone(&shared), label)?
        }
        SampleFormat::I8 => {
            build_capture_stream::<i8>(&device, config, Arc::clone(&shared), label)?
        }
        SampleFormat::U8 => {
            build_capture_stream::<u8>(&device, config, Arc::clone(&shared), label)?
        }
        SampleFormat::I64 => {
            build_capture_stream::<i64>(&device, config, Arc::clone(&shared), label)?
        }
        SampleFormat::U64 => {
            build_capture_stream::<u64>(&device, config, Arc::clone(&shared), label)?
        }
        SampleFormat::F64 => {
            build_capture_stream::<f64>(&device, config, Arc::clone(&shared), label)?
        }
        _ => {
            return Err(PlatformError::Unsupported("音频采集采样格式"));
        }
    };
    stream
        .play()
        .map_err(|e| api_err(&format!("启动{label}失败"), e))?;
    log::info!(
        "{label}已启动: {} Hz / {} 声道",
        format.sample_rate,
        format.channels
    );
    Ok(Box::new(WindowsAudioCapture {
        _stream: stream,
        format,
        shared,
    }))
}

/// 读取 CPAL 0.18 音频设备的人类可读名称；描述不可用时退回 `Display` 名称。
fn audio_device_name(device: &cpal::Device) -> String {
    device
        .description()
        .map(|desc| desc.name().to_string())
        .unwrap_or_else(|_| device.to_string())
}

/// 列出可用音频输入设备名称（去重、保持枚举顺序）。
pub fn list_audio_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let mut names = Vec::new();
    let Ok(devices) = host.input_devices() else {
        return names;
    };
    for device in devices {
        let name = audio_device_name(&device);
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// 创建默认输出设备的 WASAPI 环回采集器（与 RustDesk 默认采集系统声音一致）。
pub fn create_system_audio_capture() -> Result<Box<dyn AudioCapture>, PlatformError> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| PlatformError::Api("未检测到可用的音频输出设备".to_string()))?;
    let supported = device
        .default_output_config()
        .map_err(|e| api_err("获取默认音频输出格式失败", e))?;
    // 在 Windows 上，对输出设备调用 build_input_stream 会透明启用 WASAPI 环回模式。
    create_capture_from_supported(device, supported, "系统音频环回采集")
}

/// 创建默认音频输入设备（麦克风）的采集器，供语音通话使用。
pub fn create_default_audio_input_capture() -> Result<Box<dyn AudioCapture>, PlatformError> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| PlatformError::Api("未检测到可用的音频输入设备".to_string()))?;
    let supported = device
        .default_input_config()
        .map_err(|e| api_err("获取默认音频输入设备格式失败", e))?;
    create_capture_from_supported(device, supported, "默认音频输入采集")
}

/// 参照 RustDesk 的 `audio-input` 选项创建音频采集器。
///
/// 空名称采集默认输出设备的系统声音环回；非空名称按设备名匹配输入设备
/// （麦克风等），未找到时回退默认输入设备。
pub fn create_audio_capture_for(input: &str) -> Result<Box<dyn AudioCapture>, PlatformError> {
    if input.is_empty() {
        return create_system_audio_capture();
    }
    let host = cpal::default_host();
    let mut matched = None;
    if let Ok(devices) = host.input_devices() {
        for device in devices {
            if audio_device_name(&device) == input {
                matched = Some(device);
                break;
            }
        }
    }
    let device = match matched {
        Some(device) => device,
        None => {
            log::warn!("未找到音频输入设备「{input}」，回退默认输入设备");
            host.default_input_device().ok_or_else(|| {
                PlatformError::Api(format!(
                    "未找到音频输入设备「{input}」，且未检测到可用的音频输入设备"
                ))
            })?
        }
    };
    log::info!("使用音频输入设备: {}", audio_device_name(&device));
    let supported = device
        .default_input_config()
        .map_err(|e| api_err("获取音频输入设备格式失败", e))?;
    create_capture_from_supported(device, supported, "音频输入采集")
}

struct OutputQueue {
    samples: VecDeque<f32>,
    max_samples: usize,
    channels: usize,
    /// 照搬 RustDesk 的 5ms 欠载/清空去点击平滑器，避免输出回调在静音与有音频之间突变。
    recovery: AudioPlaybackRecovery,
    /// 每次 `clear()` 自增，回调观察到变化时通知平滑器从当前输出值重新淡变。
    discontinuity_generation: usize,
    observed_discontinuity_generation: usize,
}

struct WindowsAudioSink {
    _stream: cpal::Stream,
    format: AudioFormatInfo,
    shared: Arc<Mutex<OutputQueue>>,
    errors: Arc<Mutex<VecDeque<String>>>,
    callback_started: Arc<AtomicBool>,
}

impl AudioSink for WindowsAudioSink {
    fn format(&self) -> AudioFormatInfo {
        self.format
    }

    fn write(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mut queue = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let channels = queue.channels.max(1);
        let max_samples = queue.max_samples;
        for chunk in samples.chunks(channels) {
            if queue.samples.len() + channels > max_samples {
                for _ in 0..channels {
                    if queue.samples.pop_front().is_none() {
                        break;
                    }
                }
            }
            queue.samples.extend(chunk.iter().copied());
        }
    }

    fn clear(&mut self) {
        let mut queue = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        queue.samples.clear();
        queue.discontinuity_generation = queue.discontinuity_generation.wrapping_add(1);
    }

    fn buffered_samples(&self) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .samples
            .len()
    }

    fn take_failure(&self) -> bool {
        // 与 RustDesk `PlaybackRecovery::report_pending` 一致：过滤 WASAPI 线程优先级非致命警告，
        // 其余流错误视为输出设备失效，由 AudioPlayback 定时重建默认输出设备。
        let mut errors = self.errors.lock().unwrap_or_else(|e| e.into_inner());
        report_audio_errors(&mut errors)
    }

    fn callback_started(&self) -> bool {
        self.callback_started.load(Ordering::Acquire)
    }
}

/// 与 RustDesk `PlaybackRecovery::report_pending` 一致：过滤 WASAPI 线程优先级非致命警告，
/// 其余流错误视为输出设备失效需要重建。
fn report_audio_errors(errors: &mut VecDeque<String>) -> bool {
    let mut failed = false;
    while let Some(error) = errors.pop_front() {
        if error.starts_with(PRIORITY_WARNING_PREFIX) {
            log::warn!("音频输出非致命优先级警告: {error}");
        } else {
            log::error!("音频输出流失败: {error}");
            failed = true;
        }
    }
    failed
}

fn build_output_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    shared: Arc<Mutex<OutputQueue>>,
    errors: Arc<Mutex<VecDeque<String>>>,
    callback_started: Arc<AtomicBool>,
) -> Result<cpal::Stream, PlatformError>
where
    T: SizedSample + FromSample<f32> + 'static,
{
    let mut input_frame: Vec<f32> = Vec::new();
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                callback_started.store(true, Ordering::Release);
                let mut queue = shared.lock().unwrap_or_else(|e| e.into_inner());
                let channels = queue.channels.max(1);
                if input_frame.len() != channels {
                    input_frame.resize(channels, 0.0);
                }
                if queue.observed_discontinuity_generation != queue.discontinuity_generation {
                    queue.recovery.begin_discontinuity();
                    queue.observed_discontinuity_generation = queue.discontinuity_generation;
                }
                for output_frame in data.chunks_mut(channels) {
                    let input = if queue.samples.len() >= channels {
                        for slot in &mut input_frame {
                            *slot = queue.samples.pop_front().unwrap_or(0.0);
                        }
                        Some(&input_frame[..])
                    } else {
                        None
                    };
                    match queue.recovery.process_frame(input) {
                        Ok(recovered) => {
                            for (slot, &sample) in output_frame.iter_mut().zip(recovered) {
                                *slot = <T as FromSample<f32>>::from_sample_(sample);
                            }
                        }
                        Err(e) => {
                            log::error!("音频输出欠载平滑失败: {e}");
                            output_frame.fill(<T as FromSample<f32>>::from_sample_(0.0));
                        }
                    }
                }
            },
            move |err| {
                errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(err.to_string());
            },
            None,
        )
        .map_err(|e| api_err("创建音频输出流失败", e))
}

/// 创建默认输出设备的音频播放器。
pub fn create_system_audio_sink() -> Result<Box<dyn AudioSink>, PlatformError> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| PlatformError::Api("未检测到可用的音频输出设备".to_string()))?;
    let supported = device
        .default_output_config()
        .map_err(|e| api_err("获取默认音频输出格式失败", e))?;
    let format = AudioFormatInfo::new(supported.sample_rate(), supported.channels());
    if format.sample_rate == 0 || format.channels == 0 {
        return Err(PlatformError::Api("音频输出设备返回了无效格式".to_string()));
    }
    let channels = format.channels as usize;
    let max_samples = format.sample_rate as usize * channels * OUTPUT_BUFFER_MS / 1000;
    let recovery = AudioPlaybackRecovery::new(AudioPlaybackConfig {
        sample_rate: format.sample_rate,
        channels,
    })
    .map_err(|e| PlatformError::Api(format!("初始化音频输出去点击恢复失败: {e}")))?;
    let shared = Arc::new(Mutex::new(OutputQueue {
        samples: VecDeque::with_capacity(max_samples.max(1)),
        max_samples: max_samples.max(1),
        channels,
        recovery,
        discontinuity_generation: 0,
        observed_discontinuity_generation: 0,
    }));
    let errors: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let callback_started = Arc::new(AtomicBool::new(false));
    let config = supported.config();
    let sample_format = supported.sample_format();
    let stream = match sample_format {
        SampleFormat::F32 => build_output_stream::<f32>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        SampleFormat::I16 => build_output_stream::<i16>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        SampleFormat::U16 => build_output_stream::<u16>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        SampleFormat::I32 => build_output_stream::<i32>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        SampleFormat::U32 => build_output_stream::<u32>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        SampleFormat::I8 => build_output_stream::<i8>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        SampleFormat::U8 => build_output_stream::<u8>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        SampleFormat::I64 => build_output_stream::<i64>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        SampleFormat::U64 => build_output_stream::<u64>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        SampleFormat::F64 => build_output_stream::<f64>(
            &device,
            config,
            Arc::clone(&shared),
            Arc::clone(&errors),
            Arc::clone(&callback_started),
        )?,
        _ => {
            return Err(PlatformError::Unsupported("音频输出采样格式"));
        }
    };
    stream
        .play()
        .map_err(|e| api_err("启动音频输出流失败", e))?;
    log::info!(
        "音频输出已启动: {} Hz / {} 声道",
        format.sample_rate,
        format.channels
    );
    Ok(Box::new(WindowsAudioSink {
        _stream: stream,
        format,
        shared,
        errors,
        callback_started,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 输出流错误过滤线程优先级警告并标记其余失败() {
        let mut errors = VecDeque::new();
        errors.push_back("SetThreadPriority failed: 0x80070005".to_string());
        assert!(!report_audio_errors(&mut errors), "优先级警告不应触发重建");
        errors.push_back("设备已移除".to_string());
        assert!(report_audio_errors(&mut errors), "真实流错误应触发重建");
        assert!(errors.is_empty());
    }

    /// 手动冒烟测试：验证真实 Windows 音频环回采集与默认输出设备可打开并收到 PCM。
    /// 运行方式：`cargo test -p restdesk-platform --lib -- --ignored --nocapture 真实音频`
    #[test]
    #[ignore = "需要真实音频设备，手动执行"]
    fn 真实音频环回采集与默认输出可打开() {
        let mut capture = create_system_audio_capture().expect("应能创建系统音频环回采集");
        let capture_format = capture.format();
        println!("环回采集格式: {capture_format:?}");
        let sink = create_system_audio_sink().expect("应能创建默认音频输出");
        println!("默认输出格式: {:?}", sink.format());
        let chunk = capture
            .recv_timeout(Duration::from_secs(2))
            .expect("2 秒内应收到环回 PCM 块");
        assert!(!chunk.is_empty());
        println!("收到 PCM 采样数: {}", chunk.len());
    }
}
