//! Windows 远程音频实现：CPAL/WASAPI 系统声音环回采集与默认输出设备播放。

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};

use crate::PlatformError;
use crate::audio::{AudioCapture, AudioFormatInfo, AudioSink};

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
) -> Result<cpal::Stream, PlatformError>
where
    T: SizedSample + 'static,
    f32: FromSample<T>,
{
    let shared_data = Arc::clone(&shared);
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
                log::warn!("系统音频环回采集错误: {err}");
            },
            None,
        )
        .map_err(|e| api_err("创建系统音频环回采集流失败", e))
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
    let format = AudioFormatInfo::new(supported.sample_rate(), supported.channels());
    if format.sample_rate == 0 || format.channels == 0 {
        return Err(PlatformError::Api("音频输出设备返回了无效格式".to_string()));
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
    // 在 Windows 上，对输出设备调用 build_input_stream 会透明启用 WASAPI 环回模式。
    let stream = match sample_format {
        SampleFormat::F32 => build_capture_stream::<f32>(&device, config, Arc::clone(&shared))?,
        SampleFormat::I16 => build_capture_stream::<i16>(&device, config, Arc::clone(&shared))?,
        SampleFormat::U16 => build_capture_stream::<u16>(&device, config, Arc::clone(&shared))?,
        SampleFormat::I32 => build_capture_stream::<i32>(&device, config, Arc::clone(&shared))?,
        SampleFormat::U32 => build_capture_stream::<u32>(&device, config, Arc::clone(&shared))?,
        SampleFormat::I8 => build_capture_stream::<i8>(&device, config, Arc::clone(&shared))?,
        SampleFormat::U8 => build_capture_stream::<u8>(&device, config, Arc::clone(&shared))?,
        SampleFormat::I64 => build_capture_stream::<i64>(&device, config, Arc::clone(&shared))?,
        SampleFormat::U64 => build_capture_stream::<u64>(&device, config, Arc::clone(&shared))?,
        SampleFormat::F64 => build_capture_stream::<f64>(&device, config, Arc::clone(&shared))?,
        _ => {
            return Err(PlatformError::Unsupported("音频采集采样格式"));
        }
    };
    stream
        .play()
        .map_err(|e| api_err("启动系统音频环回采集失败", e))?;
    log::info!(
        "系统音频环回采集已启动: {} Hz / {} 声道",
        format.sample_rate,
        format.channels
    );
    Ok(Box::new(WindowsAudioCapture {
        _stream: stream,
        format,
        shared,
    }))
}

struct OutputQueue {
    samples: VecDeque<f32>,
    max_samples: usize,
}

struct WindowsAudioSink {
    _stream: cpal::Stream,
    format: AudioFormatInfo,
    shared: Arc<Mutex<OutputQueue>>,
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
        for &sample in samples {
            if queue.samples.len() >= queue.max_samples {
                queue.samples.pop_front();
            }
            queue.samples.push_back(sample);
        }
    }

    fn clear(&mut self) {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .samples
            .clear();
    }

    fn buffered_samples(&self) -> usize {
        self.shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .samples
            .len()
    }
}

fn build_output_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    shared: Arc<Mutex<OutputQueue>>,
) -> Result<cpal::Stream, PlatformError>
where
    T: SizedSample + FromSample<f32> + 'static,
{
    device
        .build_output_stream(
            config,
            move |data: &mut [T], _| {
                let mut queue = shared.lock().unwrap_or_else(|e| e.into_inner());
                for slot in data.iter_mut() {
                    let sample = queue.samples.pop_front().unwrap_or(0.0);
                    *slot = <T as FromSample<f32>>::from_sample_(sample);
                }
            },
            move |err| {
                log::warn!("音频输出流错误: {err}");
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
    let max_samples =
        format.sample_rate as usize * format.channels as usize * OUTPUT_BUFFER_MS / 1000;
    let shared = Arc::new(Mutex::new(OutputQueue {
        samples: VecDeque::with_capacity(max_samples.max(1)),
        max_samples: max_samples.max(1),
    }));
    let config = supported.config();
    let sample_format = supported.sample_format();
    let stream = match sample_format {
        SampleFormat::F32 => build_output_stream::<f32>(&device, config, Arc::clone(&shared))?,
        SampleFormat::I16 => build_output_stream::<i16>(&device, config, Arc::clone(&shared))?,
        SampleFormat::U16 => build_output_stream::<u16>(&device, config, Arc::clone(&shared))?,
        SampleFormat::I32 => build_output_stream::<i32>(&device, config, Arc::clone(&shared))?,
        SampleFormat::U32 => build_output_stream::<u32>(&device, config, Arc::clone(&shared))?,
        SampleFormat::I8 => build_output_stream::<i8>(&device, config, Arc::clone(&shared))?,
        SampleFormat::U8 => build_output_stream::<u8>(&device, config, Arc::clone(&shared))?,
        SampleFormat::I64 => build_output_stream::<i64>(&device, config, Arc::clone(&shared))?,
        SampleFormat::U64 => build_output_stream::<u64>(&device, config, Arc::clone(&shared))?,
        SampleFormat::F64 => build_output_stream::<f64>(&device, config, Arc::clone(&shared))?,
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
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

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
