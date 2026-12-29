//! 流式音频重采样器。
//!
//! 本模块照搬 RustDesk `src/audio_resampler.rs` 的流式线性插值实现（MIT）：
//! - `StreamingLinearAudioResampler` 保留跨输入块的一帧插值余量，块边界连续；
//! - `AudioResampler` 对外提供 `process` 接口；
//! - `FixedFrameAudioResampler` 将输出按固定帧长切分为连续数据包。
//!
//! 未启用 RustDesk 的 `use_samplerate` 可选 sinc 后端，保持与默认线性路径一致。

use std::fmt;

const INTERPOLATION_MARGIN_FRAMES: usize = 2;
const PENDING_PACKET_CAPACITY: usize = 2;

/// 重采样器配置（对应 RustDesk `AudioResamplerConfig`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioResamplerConfig {
    pub input_rate: u32,
    pub output_rate: u32,
    pub channels: u16,
}

/// 重采样错误（对应 RustDesk `AudioResamplerError`）。
#[derive(Debug, PartialEq, Eq)]
pub enum AudioResamplerError {
    InvalidConfig(AudioResamplerConfig),
    InvalidOutputFrameSize { output_frames: usize },
    IncompleteFrame { samples: usize, channels: usize },
    CapacityOverflow,
}

impl fmt::Display for AudioResamplerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(config) => write!(
                f,
                "非法的音频重采样配置: input_rate={}, output_rate={}, channels={}",
                config.input_rate, config.output_rate, config.channels
            ),
            Self::InvalidOutputFrameSize { output_frames } => {
                write!(f, "非法的重采样输出帧长: {output_frames}")
            }
            Self::IncompleteFrame { samples, channels } => write!(
                f,
                "重采样输入采样数 {samples} 不是声道数 {channels} 的整数倍"
            ),
            Self::CapacityOverflow => write!(f, "音频重采样容量计算溢出"),
        }
    }
}

impl std::error::Error for AudioResamplerError {}

/// 固定帧长输出重采样器（对应 RustDesk `FixedFrameAudioResampler`）。
pub struct FixedFrameAudioResampler {
    resampler: AudioResampler,
    output_samples: usize,
    pending_samples: Vec<f32>,
}

impl FixedFrameAudioResampler {
    pub fn new(
        config: AudioResamplerConfig,
        output_frames: usize,
    ) -> Result<Self, AudioResamplerError> {
        if output_frames == 0 {
            return Err(AudioResamplerError::InvalidOutputFrameSize { output_frames });
        }
        let channels = validate_config(config)?;
        let output_samples = output_frames
            .checked_mul(channels)
            .ok_or(AudioResamplerError::CapacityOverflow)?;
        let input_frames = output_frames
            .checked_mul(config.input_rate as usize)
            .ok_or(AudioResamplerError::CapacityOverflow)?
            .div_ceil(config.output_rate as usize);
        let capacity = output_samples
            .checked_mul(PENDING_PACKET_CAPACITY)
            .and_then(|samples| samples.checked_add(channels * INTERPOLATION_MARGIN_FRAMES))
            .ok_or(AudioResamplerError::CapacityOverflow)?;
        let mut resampler = AudioResampler::new(config)?;
        resampler.reserve_input(input_frames)?;
        Ok(Self {
            resampler,
            output_samples,
            pending_samples: Vec::with_capacity(capacity),
        })
    }

    pub fn process_with(
        &mut self,
        input: &[f32],
        mut on_packet: impl FnMut(&[f32]),
    ) -> Result<(), AudioResamplerError> {
        self.resampler
            .process_into(input, &mut self.pending_samples)?;
        let complete_samples =
            self.pending_samples.len() / self.output_samples * self.output_samples;
        for packet in self.pending_samples[..complete_samples].chunks_exact(self.output_samples) {
            on_packet(packet);
        }
        self.pending_samples.drain(..complete_samples);
        Ok(())
    }

    #[cfg(test)]
    pub fn process(&mut self, input: &[f32]) -> Result<Vec<Vec<f32>>, AudioResamplerError> {
        let mut packets = Vec::new();
        self.process_with(input, |packet| packets.push(packet.to_owned()))?;
        Ok(packets)
    }
}

/// 流式重采样器（对应 RustDesk `AudioResampler`，当前仅线性后端）。
pub struct AudioResampler {
    backend: StreamingLinearAudioResampler,
}

impl AudioResampler {
    pub fn new(config: AudioResamplerConfig) -> Result<Self, AudioResamplerError> {
        Ok(Self {
            backend: StreamingLinearAudioResampler::new(config)?,
        })
    }

    pub fn process(&mut self, input: &[f32]) -> Result<Vec<f32>, AudioResamplerError> {
        let mut output = Vec::new();
        self.process_into(input, &mut output)?;
        Ok(output)
    }

    fn process_into(
        &mut self,
        input: &[f32],
        output: &mut Vec<f32>,
    ) -> Result<(), AudioResamplerError> {
        self.backend.process_into(input, output)
    }

    fn reserve_input(&mut self, _frames: usize) -> Result<(), AudioResamplerError> {
        let capacity = _frames
            .checked_add(INTERPOLATION_MARGIN_FRAMES)
            .and_then(|frames| frames.checked_mul(self.backend.channels))
            .ok_or(AudioResamplerError::CapacityOverflow)?;
        self.backend.buffered_samples.reserve(capacity);
        Ok(())
    }
}

/// 流式线性插值重采样器（照搬 RustDesk `StreamingLinearAudioResampler`）。
struct StreamingLinearAudioResampler {
    config: AudioResamplerConfig,
    channels: usize,
    buffered_samples: Vec<f32>,
    next_position: u64,
}

impl StreamingLinearAudioResampler {
    fn new(config: AudioResamplerConfig) -> Result<Self, AudioResamplerError> {
        Ok(Self {
            config,
            channels: validate_config(config)?,
            buffered_samples: Vec::new(),
            next_position: 0,
        })
    }

    fn process_into(
        &mut self,
        input: &[f32],
        output: &mut Vec<f32>,
    ) -> Result<(), AudioResamplerError> {
        validate_input(input, self.channels)?;
        let capacity = self.output_capacity(input.len())?;
        output.reserve(capacity);
        self.buffered_samples.extend_from_slice(input);
        while self.write_next_frame(output) {
            self.next_position += self.config.input_rate as u64;
        }
        self.discard_consumed_frames();
        Ok(())
    }

    fn output_capacity(&self, input_samples: usize) -> Result<usize, AudioResamplerError> {
        let input_frames = input_samples / self.channels;
        let scaled_frames = input_frames
            .checked_mul(self.config.output_rate as usize)
            .ok_or(AudioResamplerError::CapacityOverflow)?
            / self.config.input_rate as usize;
        scaled_frames
            .checked_add(INTERPOLATION_MARGIN_FRAMES)
            .and_then(|frames| frames.checked_mul(self.channels))
            .ok_or(AudioResamplerError::CapacityOverflow)
    }

    fn write_next_frame(&self, output: &mut Vec<f32>) -> bool {
        let output_rate = self.config.output_rate as u64;
        let frame_count = self.buffered_samples.len() / self.channels;
        let frame = (self.next_position / output_rate) as usize;
        let fraction = self.next_position % output_rate;
        if frame >= frame_count || (fraction != 0 && frame + 1 >= frame_count) {
            return false;
        }
        let weight = fraction as f32 / output_rate as f32;
        for channel in 0..self.channels {
            let current = self.buffered_samples[frame * self.channels + channel];
            let next_frame = frame + usize::from(fraction != 0);
            let next = self.buffered_samples[next_frame * self.channels + channel];
            output.push(current + (next - current) * weight);
        }
        true
    }

    fn discard_consumed_frames(&mut self) {
        let output_rate = self.config.output_rate as u64;
        let available_frames = self.buffered_samples.len() / self.channels;
        let consumed_frames = ((self.next_position / output_rate) as usize).min(available_frames);
        self.buffered_samples
            .drain(0..consumed_frames * self.channels);
        self.next_position -= consumed_frames as u64 * output_rate;
    }
}

fn validate_config(config: AudioResamplerConfig) -> Result<usize, AudioResamplerError> {
    if config.input_rate == 0 || config.output_rate == 0 || config.channels == 0 {
        return Err(AudioResamplerError::InvalidConfig(config));
    }
    Ok(config.channels as usize)
}

fn validate_input(input: &[f32], channels: usize) -> Result<(), AudioResamplerError> {
    if input.len() % channels != 0 {
        return Err(AudioResamplerError::IncompleteFrame {
            samples: input.len(),
            channels,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{AudioResampler, AudioResamplerConfig, FixedFrameAudioResampler};

    const INPUT_RATE: u32 = 24_000;
    const OUTPUT_RATE: u32 = 48_000;
    const CHANNELS: u16 = 2;
    const CHUNK_FRAMES: usize = 240;
    const CHUNK_COUNT: usize = 4;
    const TONE_FREQUENCY_HZ: f32 = 997.0;
    const TONE_AMPLITUDE: f32 = 0.5;
    const MAX_BOUNDARY_RESIDUAL: f32 = 0.02;
    const LOOK_AHEAD_OUTPUT_FRAMES: usize = 1;
    const UNEVEN_CHUNK_FRAMES: usize = 73;
    const MONO_CHANNELS: u16 = 1;
    const UNIT_RATE: u32 = 1;
    const DOUBLE_RATE: u32 = 2;
    const FIRST_DOWNSAMPLE_PACKET: [f32; 3] = [0.0, 1.0, 2.0];
    const SECOND_DOWNSAMPLE_PACKET: [f32; 4] = [3.0, 4.0, 5.0, 6.0];
    const EXPECTED_DOWNSAMPLED_OUTPUT: [f32; 4] = [0.0, 2.0, 4.0, 6.0];
    const PACKETS_PER_SECOND: usize = 100;
    const OUTPUT_PACKET_FRAMES: usize = OUTPUT_RATE as usize / PACKETS_PER_SECOND;
    const MIN_CONTINUITY_PACKETS: usize = 2;

    fn stereo_tone_at_rate(frames: usize, sample_rate: u32) -> Vec<f32> {
        (0..frames)
            .flat_map(|frame| {
                let phase =
                    std::f32::consts::TAU * TONE_FREQUENCY_HZ * frame as f32 / sample_rate as f32;
                let sample = TONE_AMPLITUDE * phase.sin();
                [sample, sample]
            })
            .collect()
    }

    fn stereo_tone(frames: usize) -> Vec<f32> {
        stereo_tone_at_rate(frames, INPUT_RATE)
    }

    fn maximum_boundary_residual(chunks: &[Vec<f32>]) -> f32 {
        chunks.windows(2).fold(0.0, |maximum, pair| {
            let previous = &pair[0];
            let current = &pair[1];
            let last = previous.len() - CHANNELS as usize;
            let penultimate = last - CHANNELS as usize;
            (0..CHANNELS as usize).fold(maximum, |maximum, channel| {
                let predicted = previous[last + channel]
                    + (previous[last + channel] - previous[penultimate + channel]);
                maximum.max((current[channel] - predicted).abs())
            })
        })
    }

    fn stereo_config() -> AudioResamplerConfig {
        AudioResamplerConfig {
            input_rate: INPUT_RATE,
            output_rate: OUTPUT_RATE,
            channels: CHANNELS,
        }
    }

    #[test]
    fn 保持解码包连续性与输出采样比例() {
        let input = stereo_tone(CHUNK_FRAMES * CHUNK_COUNT);
        let mut whole_resampler = AudioResampler::new(stereo_config()).unwrap();
        let whole_output = whole_resampler.process(&input).unwrap();
        let expected_frames = CHUNK_FRAMES * CHUNK_COUNT * OUTPUT_RATE as usize
            / INPUT_RATE as usize
            - LOOK_AHEAD_OUTPUT_FRAMES;

        for chunk_frames in [CHUNK_FRAMES, UNEVEN_CHUNK_FRAMES] {
            let mut resampler = AudioResampler::new(stereo_config()).unwrap();
            let output: Vec<_> = input
                .chunks(chunk_frames * CHANNELS as usize)
                .map(|chunk| resampler.process(chunk).unwrap())
                .collect();
            let residual = maximum_boundary_residual(&output);
            assert!(
                residual <= MAX_BOUNDARY_RESIDUAL,
                "边界残差 {residual} 超过 {MAX_BOUNDARY_RESIDUAL}，chunk_frames={chunk_frames}"
            );
            let output_frames = output.iter().map(Vec::len).sum::<usize>() / CHANNELS as usize;
            assert_eq!(output_frames, expected_frames);
            assert_eq!(output.concat(), whole_output, "chunk_frames={chunk_frames}");
        }
    }

    #[test]
    fn 跨包边界降采样() {
        let config = AudioResamplerConfig {
            input_rate: DOUBLE_RATE,
            output_rate: UNIT_RATE,
            channels: MONO_CHANNELS,
        };
        let mut resampler = AudioResampler::new(config).unwrap();
        let mut output = resampler.process(&FIRST_DOWNSAMPLE_PACKET).unwrap();
        output.extend(resampler.process(&SECOND_DOWNSAMPLE_PACKET).unwrap());

        assert_eq!(output, EXPECTED_DOWNSAMPLED_OUTPUT);
    }

    #[test]
    fn 发送端重采样器仅输出完整连续帧() {
        let input = stereo_tone(CHUNK_FRAMES * CHUNK_COUNT);
        let mut resampler =
            FixedFrameAudioResampler::new(stereo_config(), OUTPUT_PACKET_FRAMES).unwrap();
        let output: Vec<_> = input
            .chunks(CHUNK_FRAMES * CHANNELS as usize)
            .flat_map(|chunk| resampler.process(chunk).unwrap())
            .collect();

        assert!(output.len() >= MIN_CONTINUITY_PACKETS);
        assert!(
            output
                .iter()
                .all(|packet| packet.len() == OUTPUT_PACKET_FRAMES * CHANNELS as usize)
        );
        assert!(maximum_boundary_residual(&output) <= MAX_BOUNDARY_RESIDUAL);
    }

    #[test]
    fn 非法配置与未对齐输入被拒绝() {
        let bad = AudioResamplerConfig {
            input_rate: 0,
            output_rate: OUTPUT_RATE,
            channels: CHANNELS,
        };
        assert!(AudioResampler::new(bad).is_err());
        let mut rs = AudioResampler::new(stereo_config()).unwrap();
        assert!(rs.process(&[0.1, 0.2, 0.3]).is_err());
        assert!(FixedFrameAudioResampler::new(stereo_config(), 0).is_err());
    }
}
