//! 软件视频编解码：VP8/VP9 使用 libvpx，AV1 使用 libaom。
//!
//! 参照 RustDesk 的软件编码路径：实时模式、CBR、关闭周期性关键帧（首帧和
//! `force_keyframe` 时输出关键帧），按 `base_bitrate × QoS 比例` 计算目标码率，
//! 并按码率比例收窄量化范围；两者均支持运行时调整码率。

use std::num::NonZeroUsize;

use crate::video_codec::{
    DecodedRgb, VideoChroma, VideoCodec, VideoDecoder, VideoEncoder, base_bitrate_kbps,
};

/// 返回当前软件编解码支持的格式（与 RustDesk 自动偏好顺序一致：AV1 > VP9 > VP8）。
pub fn supported_software_codecs() -> Vec<VideoCodec> {
    vec![VideoCodec::Av1, VideoCodec::Vp9, VideoCodec::Vp8]
}

/// 创建指定格式的软件编码器；`prefer_i444` 仅对 VP9/AV1 生效（对应 RustDesk `use_i444`）。
pub fn create_software_encoder(
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    prefer_i444: bool,
) -> Result<Box<dyn VideoEncoder>, String> {
    match codec {
        VideoCodec::Vp8 | VideoCodec::Vp9 => Ok(Box::new(VpxSoftwareEncoder::new(
            codec,
            width,
            height,
            fps,
            bitrate_kbps,
            prefer_i444 && codec == VideoCodec::Vp9,
        )?)),
        VideoCodec::Av1 => Ok(Box::new(AomSoftwareEncoder::new(
            width,
            height,
            fps,
            bitrate_kbps,
            prefer_i444,
        )?)),
        VideoCodec::Jpeg => Err("JPEG 使用专用软件编码路径".to_string()),
        VideoCodec::H264 | VideoCodec::Hevc => {
            Err(format!("{} 使用 Windows 硬件编码器", codec.name()))
        }
    }
}

/// 创建指定格式的软件解码器。
pub fn create_software_decoder(
    codec: VideoCodec,
    width: u16,
    height: u16,
) -> Result<Box<dyn VideoDecoder>, String> {
    match codec {
        VideoCodec::Vp8 | VideoCodec::Vp9 => {
            Ok(Box::new(VpxSoftwareDecoder::new(codec, width, height)?))
        }
        VideoCodec::Av1 => Ok(Box::new(AomSoftwareDecoder::new(width, height)?)),
        VideoCodec::Jpeg => Err("JPEG 使用专用软件解码路径".to_string()),
        VideoCodec::H264 | VideoCodec::Hevc => {
            Err(format!("{} 使用 Windows 硬件解码器", codec.name()))
        }
    }
}

fn normalize_even(dimension: u32) -> usize {
    (dimension & !1).max(2) as usize
}

fn codec_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4)
}

fn ratio_from_bitrate(bitrate_kbps: u32, width: usize, height: usize) -> f32 {
    bitrate_kbps as f32 / base_bitrate_kbps(width as u32, height as u32).max(1) as f32
}

/// RustDesk `VpxEncoder::calc_q_values`：低码率时放宽量化范围，高码率时收紧。
fn vpx_quantizer_range(ratio: f32) -> (usize, usize) {
    let b = ((ratio * 100.0) as u32).min(200);
    let t = b as f32 / 200.0;
    let q_min = (((1.0 - t) * 36.0 + t * 0.0).round() as u32).clamp(0, 36) as usize;
    let q_max = (((1.0 - t) * 56.0 + t * 37.0).round() as u32).clamp(37, 56) as usize;
    (q_min, q_max)
}

/// RustDesk `AomEncoder::calc_q_values`。
fn aom_quantizer_range(ratio: f32) -> (u32, u32) {
    let b = ((ratio * 100.0) as u32).min(200);
    let t = b as f32 / 200.0;
    let q_min = (((1.0 - t) * 24.0 + t * 5.0).round() as u32).clamp(5, 24);
    let q_max = (((1.0 - t) * 45.0 + t * 25.0).round() as u32).clamp(25, 45);
    (q_min, q_max)
}

/// RustDesk `AomEncoder::get_cpu_speed`：实时编码速度按分辨率选择 8/9/10。
fn aom_cpu_speed(width: usize, height: usize) -> i32 {
    let pixels = width * height;
    if pixels <= 320 * 180 {
        8
    } else if pixels <= 640 * 360 {
        9
    } else {
        10
    }
}

fn tile_log2(threads: usize) -> i32 {
    (threads.max(1) as f64).log2().ceil() as i32
}

struct VpxSoftwareEncoder {
    codec: VideoCodec,
    width: usize,
    height: usize,
    /// 是否按 4:4:4 真彩色编码（仅 VP9 Profile 1）
    i444: bool,
    encoder: shiguredo_libvpx::Encoder,
}

impl VpxSoftwareEncoder {
    fn new(
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        i444: bool,
    ) -> Result<Self, String> {
        use shiguredo_libvpx::{
            CodecConfig, EncoderConfig, EncodingDeadline, ImageFormat, RateControlMode, Vp8Config,
            Vp9Config, Vp9Profile,
        };

        let width_px = normalize_even(width);
        let height_px = normalize_even(height);
        let fps = fps.clamp(1, 120) as usize;
        let kbps = bitrate_kbps.clamp(200, 200_000);
        let ratio = ratio_from_bitrate(kbps, width_px, height_px);
        let (q_min, q_max) = vpx_quantizer_range(ratio);
        let threads = codec_threads();
        let vp9_config = Vp9Config {
            // 4:4:4 使用 VP9 Profile 1（8 位 4:4:4），其余保持 Profile 0
            profile: if i444 {
                Vp9Profile::Profile1
            } else {
                Vp9Profile::Profile0
            },
            row_mt: true,
            // VP9 每列分块至少需要约 256 像素宽，低分辨率测试/小窗口下自动收窄列数
            tile_columns: match width_px {
                0..=511 => None,
                512..=1023 => Some(1),
                1024..=2047 => Some(2),
                _ => Some(4),
            },
            ..Default::default()
        };
        let codec_config = match codec {
            VideoCodec::Vp8 => CodecConfig::Vp8(Vp8Config::default()),
            VideoCodec::Vp9 => CodecConfig::Vp9(vp9_config),
            _ => return Err(format!("{} 不是 libvpx 编码格式", codec.name())),
        };
        let mut cfg = EncoderConfig::new(
            width_px,
            height_px,
            if i444 {
                ImageFormat::I444
            } else {
                ImageFormat::I420
            },
            codec_config,
        );
        cfg.fps_numerator = fps;
        cfg.fps_denominator = 1;
        // `target_bitrate` 单位为 bps
        cfg.target_bitrate = kbps as usize * 1000;
        cfg.min_quantizer = q_min;
        cfg.max_quantizer = q_max;
        cfg.cpu_used = Some(if codec == VideoCodec::Vp9 { 7 } else { 12 });
        cfg.deadline = EncodingDeadline::Realtime;
        cfg.rate_control = RateControlMode::Cbr;
        cfg.lag_in_frames = None;
        cfg.threads = Some(NonZeroUsize::new(threads).expect("线程数至少为 1"));
        cfg.error_resilient = true;
        // 与 RustDesk 一致：未显式配置关键帧间隔时关闭周期性关键帧
        cfg.keyframe_interval = None;
        // 当前封装未提供 VPX 编码时间戳输入，开启丢帧会破坏帧间节奏，保持关闭
        cfg.frame_drop_threshold = None;
        let encoder = shiguredo_libvpx::Encoder::new(cfg)
            .map_err(|e| format!("创建 {} 软件编码器失败: {e}", codec.name()))?;
        Ok(Self {
            codec,
            width: width_px,
            height: height_px,
            i444,
            encoder,
        })
    }
}

impl VideoEncoder for VpxSoftwareEncoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn description(&self) -> String {
        format!("libvpx 软件编码器（{}）", self.codec.name())
    }

    fn encode_rgb(
        &mut self,
        rgb: &[u8],
        width: u32,
        height: u32,
        _ts_ms: u32,
        force_keyframe: bool,
    ) -> Result<Vec<u8>, String> {
        let (y, u, v) = if self.i444 {
            rgb_to_i444(
                rgb,
                width as usize,
                height as usize,
                self.width,
                self.height,
            )
        } else {
            rgb_to_i420(
                rgb,
                width as usize,
                height as usize,
                self.width,
                self.height,
            )
        };
        let image = if self.i444 {
            shiguredo_libvpx::ImageData::I444 {
                y: &y,
                u: &u,
                v: &v,
            }
        } else {
            shiguredo_libvpx::ImageData::I420 {
                y: &y,
                u: &u,
                v: &v,
            }
        };
        let options = shiguredo_libvpx::EncodeOptions { force_keyframe };
        self.encoder
            .encode(&image, &options)
            .map_err(|e| format!("{} 编码失败: {e}", self.codec.name()))?;
        let mut out = Vec::new();
        while let Some(frame) = self.encoder.next_frame() {
            out.extend_from_slice(frame.data());
        }
        Ok(out)
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        let kbps = bitrate_kbps.clamp(200, 200_000);
        let ratio = ratio_from_bitrate(kbps, self.width, self.height);
        let (q_min, q_max) = vpx_quantizer_range(ratio);
        self.encoder
            .reconfigure(&shiguredo_libvpx::ReconfigureParams {
                target_bitrate: Some(kbps as usize * 1000),
                min_quantizer: Some(q_min),
                max_quantizer: Some(q_max),
                ..Default::default()
            })
            .map_err(|e| format!("调整 {} 软件编码器码率失败: {e}", self.codec.name()))
    }
}

struct VpxSoftwareDecoder {
    codec: VideoCodec,
    width: u16,
    height: u16,
    decoder: shiguredo_libvpx::Decoder,
}

impl VpxSoftwareDecoder {
    fn new(codec: VideoCodec, width: u16, height: u16) -> Result<Self, String> {
        let id = match codec {
            VideoCodec::Vp8 => shiguredo_libvpx::DecoderCodec::Vp8,
            VideoCodec::Vp9 => shiguredo_libvpx::DecoderCodec::Vp9,
            _ => return Err(format!("{} 不是 libvpx 解码格式", codec.name())),
        };
        let decoder = shiguredo_libvpx::Decoder::new(shiguredo_libvpx::DecoderConfig::new(id))
            .map_err(|e| format!("创建 {} 软件解码器失败: {e}", codec.name()))?;
        Ok(Self {
            codec,
            width,
            height,
            decoder,
        })
    }
}

impl VideoDecoder for VpxSoftwareDecoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn description(&self) -> String {
        format!("libvpx 软件解码器（{}）", self.codec.name())
    }

    fn decode(
        &mut self,
        data: &[u8],
        width: u16,
        height: u16,
    ) -> Result<Option<DecodedRgb>, String> {
        if data.is_empty() {
            return Err("收到空的压缩视频帧".to_string());
        }
        let _ = (width, height);
        self.decoder
            .decode(data)
            .map_err(|e| format!("{} 解码失败: {e}", self.codec.name()))?;
        let mut decoded = None;
        loop {
            match self.decoder.next_frame() {
                Ok(Some(frame)) => {
                    if frame.is_high_depth() {
                        return Err(format!(
                            "{} 解码输出为高色深格式，当前仅支持 8 位 I420/I444",
                            self.codec.name()
                        ));
                    }
                    let w = frame.width();
                    let h = frame.height();
                    if w == 0 || h == 0 {
                        continue;
                    }
                    let i444 = frame.is_i444();
                    let rgb = if i444 {
                        i444_to_rgb(
                            frame.y_plane(),
                            frame.u_plane(),
                            frame.v_plane(),
                            w,
                            h,
                            frame.y_stride(),
                            frame.u_stride(),
                            frame.v_stride(),
                        )
                    } else {
                        i420_to_rgb(
                            frame.y_plane(),
                            frame.u_plane(),
                            frame.v_plane(),
                            w,
                            h,
                            frame.y_stride(),
                            frame.u_stride(),
                            frame.v_stride(),
                        )
                    };
                    decoded = Some(DecodedRgb {
                        width: w as u32,
                        height: h as u32,
                        rgb,
                        chroma: if i444 {
                            VideoChroma::I444
                        } else {
                            VideoChroma::I420
                        },
                    });
                }
                Ok(None) => break,
                Err(e) => {
                    return Err(format!("读取 {} 解码帧失败: {e}", self.codec.name()));
                }
            }
        }
        let _ = (self.width, self.height);
        Ok(decoded)
    }
}

struct AomSoftwareEncoder {
    width: usize,
    height: usize,
    /// 是否按 4:4:4 真彩色编码
    i444: bool,
    encoder: shiguredo_aom::Encoder,
}

impl AomSoftwareEncoder {
    fn new(
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        i444: bool,
    ) -> Result<Self, String> {
        use shiguredo_aom::{
            AomRational, ContentType, EncoderConfig, ImageFormat, KeyframeMode, RateControlMode,
            SuperblockSize, Usage,
        };

        let width_px = normalize_even(width);
        let height_px = normalize_even(height);
        let fps = fps.clamp(1, 120) as i32;
        let kbps = bitrate_kbps.clamp(200, 200_000);
        let ratio = ratio_from_bitrate(kbps, width_px, height_px);
        let (q_min, q_max) = aom_quantizer_range(ratio);
        let threads = codec_threads();
        let threads_u32 = threads as u32;
        let resolution = width_px * height_px;
        let mut cfg = EncoderConfig::new(
            width_px as u32,
            height_px as u32,
            if i444 {
                ImageFormat::I444
            } else {
                ImageFormat::I420
            },
        );
        // 8 位 4:4:4（真彩色）需要 AV1 Profile 1；4:2:0 使用 Profile 0
        cfg.g_profile = if i444 { 1 } else { 0 };
        cfg.g_usage = Usage::Realtime;
        cfg.g_threads = Some(threads_u32);
        cfg.g_timebase = AomRational { num: 1, den: fps };
        cfg.g_error_resilient = false;
        cfg.g_lag_in_frames = Some(0);
        cfg.rc_end_usage = RateControlMode::Cbr;
        cfg.rc_target_bitrate = kbps;
        cfg.rc_min_quantizer = q_min;
        cfg.rc_max_quantizer = q_max;
        cfg.rc_undershoot_pct = Some(50);
        cfg.rc_overshoot_pct = Some(50);
        cfg.rc_buf_initial_sz = Some(600);
        cfg.rc_buf_optimal_sz = Some(600);
        cfg.rc_buf_sz = Some(1000);
        cfg.kf_mode = Some(KeyframeMode::Disabled);
        cfg.cpu_used = Some(aom_cpu_speed(width_px, height_px));
        cfg.aq_mode = Some(3);
        cfg.tune_content = Some(ContentType::Screen);
        cfg.enable_palette = Some(true);
        cfg.enable_cdef = Some(true);
        cfg.enable_tpl_model = Some(false);
        cfg.deltaq_mode = Some(0);
        cfg.enable_order_hint = Some(false);
        cfg.enable_ref_frame_mvs = Some(false);
        cfg.enable_obmc = Some(false);
        cfg.noise_sensitivity = Some(0);
        cfg.enable_warped_motion = Some(false);
        cfg.enable_global_motion = Some(false);
        cfg.max_intra_bitrate_pct = Some(300);
        cfg.coeff_cost_upd_freq = Some(3);
        cfg.mode_cost_upd_freq = Some(3);
        cfg.mv_cost_upd_freq = Some(3);
        cfg.enable_cfl_intra = Some(false);
        cfg.enable_smooth_intra = Some(false);
        cfg.enable_angle_delta = Some(false);
        cfg.enable_filter_intra = Some(false);
        cfg.intra_default_tx_only = Some(true);
        cfg.enable_rect_partitions = Some(false);
        cfg.enable_restoration = Some(false);
        cfg.enable_paeth_intra = Some(false);
        cfg.enable_intrabc = Some(false);
        cfg.enable_dual_filter = Some(false);
        cfg.max_reference_frames = Some(3);
        cfg.row_mt = Some(true);
        cfg.superblock_size = Some(
            if threads >= 4 && resolution >= 960 * 540 && resolution < 1920 * 1080 {
                SuperblockSize::Size64x64
            } else {
                SuperblockSize::Dynamic
            },
        );
        let tile = tile_log2(threads);
        if threads == 4 && width_px == 640 && (height_px == 360 || height_px == 480) {
            cfg.tile_rows = Some(tile);
        } else {
            cfg.tile_columns = Some(tile);
        }
        let encoder = shiguredo_aom::Encoder::new(cfg)
            .map_err(|e| format!("创建 AV1 软件编码器失败: {e}"))?;
        Ok(Self {
            width: width_px,
            height: height_px,
            i444,
            encoder,
        })
    }
}

impl VideoEncoder for AomSoftwareEncoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::Av1
    }

    fn description(&self) -> String {
        "libaom 软件编码器（AV1）".to_string()
    }

    fn encode_rgb(
        &mut self,
        rgb: &[u8],
        width: u32,
        height: u32,
        _ts_ms: u32,
        force_keyframe: bool,
    ) -> Result<Vec<u8>, String> {
        let (y, u, v) = if self.i444 {
            rgb_to_i444(
                rgb,
                width as usize,
                height as usize,
                self.width,
                self.height,
            )
        } else {
            rgb_to_i420(
                rgb,
                width as usize,
                height as usize,
                self.width,
                self.height,
            )
        };
        let image = if self.i444 {
            shiguredo_aom::ImageData::I444 {
                y: &y,
                u: &u,
                v: &v,
            }
        } else {
            shiguredo_aom::ImageData::I420 {
                y: &y,
                u: &u,
                v: &v,
            }
        };
        let options = shiguredo_aom::EncodeOptions { force_keyframe };
        self.encoder
            .encode(&image, &options)
            .map_err(|e| format!("AV1 编码失败: {e}"))?;
        let mut out = Vec::new();
        while let Some(frame) = self.encoder.next_frame() {
            let data = frame
                .data()
                .map_err(|e| format!("读取 AV1 编码帧失败: {e}"))?;
            out.extend_from_slice(data);
        }
        Ok(out)
    }

    fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        let kbps = bitrate_kbps.clamp(200, 200_000);
        self.encoder
            .reconfigure(shiguredo_aom::ReconfigureParams {
                rc_target_bitrate: Some(kbps),
            })
            .map_err(|e| format!("调整 AV1 软件编码器码率失败: {e}"))
    }
}

struct AomSoftwareDecoder {
    width: u16,
    height: u16,
    decoder: shiguredo_aom::Decoder,
}

impl AomSoftwareDecoder {
    fn new(width: u16, height: u16) -> Result<Self, String> {
        let mut cfg = shiguredo_aom::DecoderConfig::new();
        cfg.threads = Some(codec_threads() as u32);
        cfg.allow_lowbitdepth = Some(true);
        let decoder = shiguredo_aom::Decoder::new(cfg)
            .map_err(|e| format!("创建 AV1 软件解码器失败: {e}"))?;
        Ok(Self {
            width,
            height,
            decoder,
        })
    }
}

impl VideoDecoder for AomSoftwareDecoder {
    fn codec(&self) -> VideoCodec {
        VideoCodec::Av1
    }

    fn description(&self) -> String {
        "libaom 软件解码器（AV1）".to_string()
    }

    fn decode(
        &mut self,
        data: &[u8],
        width: u16,
        height: u16,
    ) -> Result<Option<DecodedRgb>, String> {
        if data.is_empty() {
            return Err("收到空的压缩视频帧".to_string());
        }
        let _ = (width, height, self.width, self.height);
        self.decoder
            .decode(data)
            .map_err(|e| format!("AV1 解码失败: {e}"))?;
        let mut decoded = None;
        loop {
            let Some(frame) = self.decoder.next_frame() else {
                break;
            };
            if frame.is_high_depth() {
                return Err("AV1 解码输出为高色深格式，当前仅支持 8 位 I420/I444".to_string());
            }
            let format = frame
                .format()
                .map_err(|e| format!("读取 AV1 解码像素格式失败: {e}"))?;
            let i444 = match format {
                shiguredo_aom::ImageFormat::I420 => false,
                shiguredo_aom::ImageFormat::I444 => true,
                other => {
                    return Err(format!("AV1 解码输出为不支持的像素格式: {other:?}"));
                }
            };
            let w = frame.width();
            let h = frame.height();
            let y_plane = frame
                .y_plane()
                .map_err(|e| format!("读取 AV1 解码亮度平面失败: {e}"))?;
            let u_plane = frame
                .u_plane()
                .map_err(|e| format!("读取 AV1 解码色度 U 平面失败: {e}"))?;
            let v_plane = frame
                .v_plane()
                .map_err(|e| format!("读取 AV1 解码色度 V 平面失败: {e}"))?;
            let y_stride = frame
                .y_stride()
                .map_err(|e| format!("读取 AV1 解码亮度步长失败: {e}"))?;
            let u_stride = frame
                .u_stride()
                .map_err(|e| format!("读取 AV1 解码色度 U 步长失败: {e}"))?;
            let v_stride = frame
                .v_stride()
                .map_err(|e| format!("读取 AV1 解码色度 V 步长失败: {e}"))?;
            let rgb = if i444 {
                i444_to_rgb(
                    y_plane, u_plane, v_plane, w, h, y_stride, u_stride, v_stride,
                )
            } else {
                i420_to_rgb(
                    y_plane, u_plane, v_plane, w, h, y_stride, u_stride, v_stride,
                )
            };
            decoded = Some(DecodedRgb {
                width: w as u32,
                height: h as u32,
                rgb,
                chroma: if i444 {
                    VideoChroma::I444
                } else {
                    VideoChroma::I420
                },
            });
        }
        Ok(decoded)
    }
}

/// RGB24 转 I444 三平面（BT.601 limited range，色度逐像素采样，对应 RustDesk 真彩色 4:4:4）。
fn rgb_to_i444(
    rgb: &[u8],
    src_width: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let src_width = src_width.max(1);
    let src_height = src_height.max(1);
    let dst_width = dst_width.max(2);
    let dst_height = dst_height.max(2);
    let mut y_plane = vec![0u8; dst_width * dst_height];
    let mut u_plane = vec![0u8; dst_width * dst_height];
    let mut v_plane = vec![0u8; dst_width * dst_height];
    for y in 0..dst_height {
        let sy = y.min(src_height - 1);
        for x in 0..dst_width {
            let sx = x.min(src_width - 1);
            let idx = (sy * src_width + sx) * 3;
            let (r, g, b) = if idx + 2 < rgb.len() {
                (rgb[idx] as i32, rgb[idx + 1] as i32, rgb[idx + 2] as i32)
            } else {
                (0, 0, 0)
            };
            let luma = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            let plane_idx = y * dst_width + x;
            y_plane[plane_idx] = luma.clamp(0, 255) as u8;
            u_plane[plane_idx] = u.clamp(0, 255) as u8;
            v_plane[plane_idx] = v.clamp(0, 255) as u8;
        }
    }
    (y_plane, u_plane, v_plane)
}

/// I444 三平面转 RGB24（BT.601 limited range，支持带行填充的 stride）。
#[allow(clippy::too_many_arguments)]
fn i444_to_rgb(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    width: usize,
    height: usize,
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
) -> Vec<u8> {
    let mut out = vec![0u8; width * height * 3];
    for y in 0..height {
        for x in 0..width {
            let y_idx = y * y_stride + x;
            let u_idx = y * u_stride + x;
            let v_idx = y * v_stride + x;
            let luma = y_plane.get(y_idx).copied().unwrap_or(16) as i32;
            let u = u_plane.get(u_idx).copied().unwrap_or(128) as i32;
            let v = v_plane.get(v_idx).copied().unwrap_or(128) as i32;
            let c = luma - 16;
            let d = u - 128;
            let e = v - 128;
            let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
            let o = (y * width + x) * 3;
            out[o] = r;
            out[o + 1] = g;
            out[o + 2] = b;
        }
    }
    out
}

/// RGB24 转 I420 三平面（BT.601 limited range，2x2 块平均色度）。
fn rgb_to_i420(
    rgb: &[u8],
    src_width: usize,
    src_height: usize,
    dst_width: usize,
    dst_height: usize,
) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let src_width = src_width.max(1);
    let src_height = src_height.max(1);
    let dst_width = (dst_width & !1).max(2);
    let dst_height = (dst_height & !1).max(2);
    let chroma_width = dst_width / 2;
    let chroma_height = dst_height / 2;
    let mut y_plane = vec![0u8; dst_width * dst_height];
    let mut u_plane = vec![0u8; chroma_width * chroma_height];
    let mut v_plane = vec![0u8; chroma_width * chroma_height];
    for y in 0..dst_height {
        let sy = y.min(src_height - 1);
        for x in 0..dst_width {
            let sx = x.min(src_width - 1);
            let idx = (sy * src_width + sx) * 3;
            let (r, g, b) = if idx + 2 < rgb.len() {
                (rgb[idx] as i32, rgb[idx + 1] as i32, rgb[idx + 2] as i32)
            } else {
                (0, 0, 0)
            };
            let luma = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[y * dst_width + x] = luma.clamp(0, 255) as u8;
        }
    }
    for cy in 0..chroma_height {
        for cx in 0..chroma_width {
            let mut sum_r = 0i32;
            let mut sum_g = 0i32;
            let mut sum_b = 0i32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let sy = (cy * 2 + dy).min(src_height - 1);
                    let sx = (cx * 2 + dx).min(src_width - 1);
                    let idx = (sy * src_width + sx) * 3;
                    if idx + 2 < rgb.len() {
                        sum_r += rgb[idx] as i32;
                        sum_g += rgb[idx + 1] as i32;
                        sum_b += rgb[idx + 2] as i32;
                    }
                }
            }
            let r = sum_r / 4;
            let g = sum_g / 4;
            let b = sum_b / 4;
            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            let chroma_idx = cy * chroma_width + cx;
            u_plane[chroma_idx] = u.clamp(0, 255) as u8;
            v_plane[chroma_idx] = v.clamp(0, 255) as u8;
        }
    }
    (y_plane, u_plane, v_plane)
}

/// I420 三平面转 RGB24（BT.601 limited range，支持带行填充的 stride）。
#[allow(clippy::too_many_arguments)]
fn i420_to_rgb(
    y_plane: &[u8],
    u_plane: &[u8],
    v_plane: &[u8],
    width: usize,
    height: usize,
    y_stride: usize,
    u_stride: usize,
    v_stride: usize,
) -> Vec<u8> {
    let mut out = vec![0u8; width * height * 3];
    for y in 0..height {
        for x in 0..width {
            let y_idx = y * y_stride + x;
            let u_idx = (y / 2) * u_stride + x / 2;
            let v_idx = (y / 2) * v_stride + x / 2;
            let luma = y_plane.get(y_idx).copied().unwrap_or(16) as i32;
            let u = u_plane.get(u_idx).copied().unwrap_or(128) as i32;
            let v = v_plane.get(v_idx).copied().unwrap_or(128) as i32;
            let c = luma - 16;
            let d = u - 128;
            let e = v - 128;
            let r = ((298 * c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
            let g = ((298 * c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
            let b = ((298 * c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
            let o = (y * width + x) * 3;
            out[o] = r;
            out[o + 1] = g;
            out[o + 2] = b;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rgb(width: usize, height: usize, r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut out = vec![0u8; width * height * 3];
        for px in out.chunks_exact_mut(3) {
            px[0] = r;
            px[1] = g;
            px[2] = b;
        }
        out
    }

    #[test]
    fn i420_与rgb互转保持颜色近似一致() {
        let rgb = solid_rgb(32, 24, 80, 140, 200);
        let (y, u, v) = rgb_to_i420(&rgb, 32, 24, 32, 24);
        let back = i420_to_rgb(&y, &u, &v, 32, 24, 32, 16, 16);
        for px in back.chunks_exact(3) {
            assert!((i32::from(px[0]) - 80).abs() <= 3, "R={}", px[0]);
            assert!((i32::from(px[1]) - 140).abs() <= 3, "G={}", px[1]);
            assert!((i32::from(px[2]) - 200).abs() <= 3, "B={}", px[2]);
        }
    }

    #[test]
    fn vp8_vp9_av1软件编解码往返并支持动态码率() {
        for codec in [VideoCodec::Vp8, VideoCodec::Vp9, VideoCodec::Av1] {
            let mut encoder = create_software_encoder(codec, 64, 48, 30, 500, false)
                .unwrap_or_else(|e| panic!("创建 {} 编码器失败: {e}", codec.name()));
            assert_eq!(encoder.codec(), codec);
            assert!(encoder.description().contains(codec.name()));
            let first_rgb = solid_rgb(64, 48, 90, 150, 210);
            let key = encoder
                .encode_rgb(&first_rgb, 64, 48, 0, true)
                .unwrap_or_else(|e| panic!("{} 首帧编码失败: {e}", codec.name()));
            assert!(!key.is_empty(), "{} 首帧应输出关键帧码流", codec.name());
            encoder
                .set_bitrate(1200)
                .unwrap_or_else(|e| panic!("{} 动态调整码率失败: {e}", codec.name()));

            let mut decoder = create_software_decoder(codec, 64, 48)
                .unwrap_or_else(|e| panic!("创建 {} 解码器失败: {e}", codec.name()));
            assert_eq!(decoder.codec(), codec);
            assert!(decoder.description().contains(codec.name()));
            let decoded = decoder
                .decode(&key, 64, 48)
                .unwrap_or_else(|e| panic!("{} 解码失败: {e}", codec.name()))
                .unwrap_or_else(|| panic!("{} 首帧应解码出图像", codec.name()));
            assert_eq!((decoded.width, decoded.height), (64, 48));
            assert_eq!(decoded.rgb.len(), 64 * 48 * 3);
            assert_eq!(decoded.chroma, VideoChroma::I420);
            for (i, px) in decoded.rgb.chunks_exact(3).enumerate() {
                assert!(
                    (i32::from(px[0]) - 90).abs() <= 24
                        && (i32::from(px[1]) - 150).abs() <= 24
                        && (i32::from(px[2]) - 210).abs() <= 24,
                    "{} 第 {i} 像素颜色偏差过大: {:?}",
                    codec.name(),
                    px
                );
            }

            // 第二帧走帧间编码，验证动态码率调整后仍可正常连续编解码
            let second_rgb = solid_rgb(64, 48, 120, 170, 220);
            let delta = encoder
                .encode_rgb(&second_rgb, 64, 48, 33, false)
                .unwrap_or_else(|e| panic!("{} 第二帧编码失败: {e}", codec.name()));
            assert!(!delta.is_empty(), "{} 第二帧应输出码流", codec.name());
            let second = decoder
                .decode(&delta, 64, 48)
                .unwrap_or_else(|e| panic!("{} 第二帧解码失败: {e}", codec.name()))
                .unwrap_or_else(|| panic!("{} 第二帧应解码出图像", codec.name()));
            assert_eq!(second.rgb.len(), 64 * 48 * 3);
        }
    }

    #[test]
    fn 软件解码器拒绝空帧与错误编解码格式() {
        let mut decoder = create_software_decoder(VideoCodec::Vp9, 64, 48).unwrap();
        assert!(decoder.decode(&[], 64, 48).is_err());
        assert!(create_software_encoder(VideoCodec::Jpeg, 64, 48, 30, 500, false).is_err());
        assert!(create_software_decoder(VideoCodec::H264, 64, 48).is_err());
    }

    #[test]
    fn i444_真彩色编解码往返保留逐像素色度() {
        // 直接验证 RGB <-> I444 转换不产生 2x2 色度混合
        let mut split = vec![0u8; 32 * 24 * 3];
        for y in 0..24 {
            for x in 0..32 {
                let i = (y * 32 + x) * 3;
                if x < 16 {
                    split[i] = 240;
                    split[i + 1] = 20;
                    split[i + 2] = 20;
                } else {
                    split[i] = 20;
                    split[i + 1] = 220;
                    split[i + 2] = 220;
                }
            }
        }
        let (y, u, v) = rgb_to_i444(&split, 32, 24, 32, 24);
        let back = i444_to_rgb(&y, &u, &v, 32, 24, 32, 32, 32);
        let left = &back[(12 * 32 + 7) * 3..(12 * 32 + 7) * 3 + 3];
        let right = &back[(12 * 32 + 24) * 3..(12 * 32 + 24) * 3 + 3];
        assert!((i32::from(left[0]) - 240).abs() <= 3 && left[1] <= 24);
        assert!((i32::from(right[2]) - 220).abs() <= 3 && right[0] <= 24);

        // VP9/AV1 软件编码器按 I444 编码，解码端报告 4:4:4 并保持高饱和色块
        for codec in [VideoCodec::Vp9, VideoCodec::Av1] {
            let mut encoder = create_software_encoder(codec, 32, 24, 30, 2000, true)
                .unwrap_or_else(|e| panic!("创建 {} I444 编码器失败: {e}", codec.name()));
            let key = encoder
                .encode_rgb(&split, 32, 24, 0, true)
                .unwrap_or_else(|e| panic!("{} I444 首帧编码失败: {e}", codec.name()));
            assert!(!key.is_empty());
            let mut decoder = create_software_decoder(codec, 32, 24).unwrap();
            let decoded = decoder
                .decode(&key, 32, 24)
                .unwrap_or_else(|e| panic!("{} I444 解码失败: {e}", codec.name()))
                .unwrap_or_else(|| panic!("{} I444 首帧应解码出图像", codec.name()));
            assert_eq!(decoded.chroma, VideoChroma::I444, "{}", codec.name());
            let left = &decoded.rgb[(12 * 32 + 7) * 3..(12 * 32 + 7) * 3 + 3];
            let right = &decoded.rgb[(12 * 32 + 24) * 3..(12 * 32 + 24) * 3 + 3];
            assert!(
                left[0] >= 200 && left[1] <= 60 && left[2] <= 60,
                "{} 红色块偏色: {:?}",
                codec.name(),
                left
            );
            assert!(
                right[0] <= 60 && right[1] >= 180 && right[2] >= 180,
                "{} 青色块偏色: {:?}",
                codec.name(),
                right
            );
        }

        // VP8 不支持 I444：即使请求真彩色也回退 4:2:0
        let mut vp8 = create_software_encoder(VideoCodec::Vp8, 32, 24, 30, 1000, true).unwrap();
        let key = vp8.encode_rgb(&split, 32, 24, 0, true).unwrap();
        let decoded = create_software_decoder(VideoCodec::Vp8, 32, 24)
            .unwrap()
            .decode(&key, 32, 24)
            .unwrap()
            .unwrap();
        assert_eq!(decoded.chroma, VideoChroma::I420);
    }
}
