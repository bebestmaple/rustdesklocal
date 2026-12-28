//! 会话录制公共实现：主控端传出会话与被控端传入会话共用同一套 MJPEG AVI 写入器。
//!
//! 参照 RustDesk 在主控端/被控端视频处理线程直接保存编码帧的做法：本项目视频编码为
//! JPEG，因此将编码后的 JPEG 帧封装为 MJPEG AVI——每帧作为 `00dc` 块写入 `movi`，
//! 收尾时写入 `idx1` 索引并按整段实际时长回填平均帧间隔、帧数与码流头部；文件名使用
//! `outgoing_`（主控端录制远端画面）或 `incoming_`（被控端自动录制传入会话）前缀。
//!
//! 录制在独立线程执行，视频线程只投递帧，避免磁盘 I/O 阻塞收帧/推流；停止、断线或
//! 会话对象析构时都会收尾并关闭当前文件。

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use restdesk_protocol::ALL_DISPLAYS_INDEX;
use restdesk_protocol::OwnedVideoFrame;

/// 录像文件扩展名（MJPEG AVI）。
pub const RECORDING_EXTENSION: &str = "avi";
/// 录像最短保留时长（整秒）；收尾时不足该时长的文件会被删除（对应 RustDesk `record.rs` 的 `MIN_SECS = 1`）。
pub const MIN_RECORDING_SECS: u64 = 1;
/// AVI 单文件大小上限（RIFF 32 位长度字段限制为 4 GiB，预留尾部索引与对齐余量）。
const MAX_AVI_BYTES: u64 = u32::MAX as u64 - 65_536;
/// 单次录制保留的错误条目上限，避免持续失败时无限占用内存。
const MAX_RECORDED_ERRORS: usize = 16;

// ============================================================
// 文件命名
// ============================================================

/// 替换 Windows 文件名非法字符与控制字符（与 RustDesk 录制文件名规则一致）。
fn sanitize_filename_component(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect()
}

/// 把显示器序号转换为文件名片段；全部显示器合并视图使用 `_all`（拼出 `display_all`）。
fn display_tag(display_idx: u32) -> String {
    if display_idx == ALL_DISPLAYS_INDEX {
        "_all".to_string()
    } else {
        display_idx.to_string()
    }
}

/// 录制方向：主控端本地录制传出会话，或被控端自动录制传入会话。
///
/// 对应 RustDesk `RecorderContext.server`：服务端录制使用 `incoming_` 前缀，客户端录制使用 `outgoing_`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingDirection {
    Outgoing,
    Incoming,
}

impl RecordingDirection {
    fn file_prefix(self) -> &'static str {
        match self {
            Self::Outgoing => "outgoing",
            Self::Incoming => "incoming",
        }
    }
}

/// 构造录像文件名（不含目录）：`<outgoing|incoming>_<设备码>_<时间戳>_display<序号>_mjpeg.avi`。
///
/// 命名规则参照 RustDesk 的 `<outgoing|incoming>_<id>_<时间>_display<idx>_<codec>.<ext>`。
pub fn recording_file_name_for(
    direction: RecordingDirection,
    id: &str,
    display_idx: u32,
    timestamp: &str,
) -> String {
    format!(
        "{}_{}_{}_display{}_{}.{}",
        direction.file_prefix(),
        sanitize_filename_component(id),
        sanitize_filename_component(timestamp),
        display_tag(display_idx),
        "mjpeg",
        RECORDING_EXTENSION
    )
}

/// 构造传出会话（主控端）录像文件名：`outgoing_<设备码>_<时间戳>_display<序号>_mjpeg.avi`。
pub fn recording_file_name(peer_id: &str, display_idx: u32, timestamp: &str) -> String {
    recording_file_name_for(
        RecordingDirection::Outgoing,
        peer_id,
        display_idx,
        timestamp,
    )
}

/// 同一毫秒内切换显示器/分辨率时避免覆盖已有录像：`xxx.avi` → `xxx_2.avi`。
fn numbered_file_name(base: &str, n: u32) -> String {
    if n == 0 {
        return base.to_string();
    }
    match base.strip_suffix(".avi") {
        Some(stem) => format!("{stem}_{n}.avi"),
        None => format!("{base}_{n}"),
    }
}

// ============================================================
// MJPEG AVI 写入器
// ============================================================

/// AVI 写入错误。
#[derive(Debug)]
pub enum AviError {
    Io(io::Error),
    /// JPEG 数据无效或尺寸非法
    InvalidFrame(&'static str),
    /// 时间戳回退，需要另起文件（对应 RustDesk `check_pts` 的时间戳回退处理）
    TimestampWentBack,
    /// 达到 AVI 4 GiB 上限，需要另起文件
    TooLarge,
}

impl std::fmt::Display for AviError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "写入录像失败：{e}"),
            Self::InvalidFrame(reason) => write!(f, "视频帧无效：{reason}"),
            Self::TimestampWentBack => write!(f, "视频时间戳回退"),
            Self::TooLarge => write!(f, "录像文件达到 AVI 4 GiB 上限"),
        }
    }
}

impl std::error::Error for AviError {}

impl From<io::Error> for AviError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// 单个 AVI 文件收尾后的统计。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AviSummary {
    pub frames: u32,
    pub duration_ms: u64,
    pub bytes: u64,
}

struct AviIndexEntry {
    offset: u32,
    size: u32,
}

/// AVI 主头 `avih` 的 Field 偏移（相对 `avih` 数据区）。
const AVIH_MICROSEC_PER_FRAME: u64 = 0;
const AVIH_MAX_BYTES_PER_SEC: u64 = 4;
const AVIH_TOTAL_FRAMES: u64 = 16;
const AVIH_SUGGESTED_BUFFER: u64 = 28;

/// AVI 流头 `strh` 的字段偏移（相对 `strh` 数据区）。
const STRH_SCALE: u64 = 20;
const STRH_RATE: u64 = 24;
const STRH_LENGTH: u64 = 32;
const STRH_SUGGESTED_BUFFER: u64 = 36;

/// 把 JPEG 帧打包为标准 MJPEG AVI 的写入器。
///
/// 文件始终从当前位置为基准写出；`finish` 会回填 RIFF/LIST 大小、AVI 主头与流头、
/// 并追加 `idx1` 索引，返回底层写入器（便于测试读取完整字节）。
pub struct MjpegAviWriter<W: io::Write + io::Seek> {
    w: W,
    base: u64,
    riff_size_pos: u64,
    movi_size_pos: u64,
    /// `movi` 四字符码在文件中的位置；`idx1` 偏移以它为基准（首块偏移为 4）
    movi_fourcc_pos: u64,
    avih_pos: u64,
    strh_pos: u64,
    index: Vec<AviIndexEntry>,
    first_ts_ms: Option<u32>,
    last_ts_ms: Option<u32>,
    max_frame_size: u32,
    finished: bool,
}

impl<W: io::Write + io::Seek> MjpegAviWriter<W> {
    /// 创建写入器并写出 AVI 头（时间相关字段与总帧数在 `finish` 时回填）。
    pub fn new(mut w: W, width: u32, height: u32) -> Result<Self, AviError> {
        if width == 0 || height == 0 || width > u16::MAX as u32 || height > u16::MAX as u32 {
            return Err(AviError::InvalidFrame("画面尺寸非法"));
        }
        let base = w.stream_position()?;
        w.write_all(b"RIFF")?;
        let riff_size_pos = w.stream_position()?;
        write_u32(&mut w, 0)?;
        w.write_all(b"AVI ")?;

        // hdrl -> avih
        w.write_all(b"LIST")?;
        let hdrl_size_pos = w.stream_position()?;
        write_u32(&mut w, 0)?;
        w.write_all(b"hdrl")?;

        w.write_all(b"avih")?;
        write_u32(&mut w, 56)?;
        let avih_pos = w.stream_position()?;
        write_u32(&mut w, 33_333)?; // dwMicroSecPerFrame（收尾时按平均帧间隔回填）
        write_u32(&mut w, 0)?; // dwMaxBytesPerSec
        write_u32(&mut w, 0)?; // dwPaddingGranularity
        write_u32(&mut w, 0x10)?; // dwFlags: AVIF_HASINDEX
        write_u32(&mut w, 0)?; // dwTotalFrames
        write_u32(&mut w, 0)?; // dwInitialFrames
        write_u32(&mut w, 1)?; // dwStreams
        write_u32(&mut w, 0)?; // dwSuggestedBufferSize
        write_u32(&mut w, width)?;
        write_u32(&mut w, height)?;
        for _ in 0..4 {
            write_u32(&mut w, 0)?; // dwReserved[4]
        }
        debug_assert_eq!(w.stream_position()? - avih_pos, 56);

        // hdrl -> strl
        w.write_all(b"LIST")?;
        let strl_size_pos = w.stream_position()?;
        write_u32(&mut w, 0)?;
        w.write_all(b"strl")?;

        w.write_all(b"strh")?;
        write_u32(&mut w, 56)?;
        let strh_pos = w.stream_position()?;
        w.write_all(b"vids")?;
        w.write_all(b"MJPG")?;
        write_u32(&mut w, 0)?; // dwFlags
        write_u16(&mut w, 0)?; // wPriority
        write_u16(&mut w, 0)?; // wLanguage
        write_u32(&mut w, 0)?; // dwInitialFrames
        write_u32(&mut w, 1)?; // dwScale
        write_u32(&mut w, 30)?; // dwRate
        write_u32(&mut w, 0)?; // dwStart
        write_u32(&mut w, 0)?; // dwLength
        write_u32(&mut w, 0)?; // dwSuggestedBufferSize
        write_u32(&mut w, u32::MAX)?; // dwQuality
        write_u32(&mut w, 0)?; // dwSampleSize
        write_i16(&mut w, 0)?; // rcFrame.left
        write_i16(&mut w, 0)?; // rcFrame.top
        write_i16(&mut w, width.min(i16::MAX as u32) as i16)?; // rcFrame.right
        write_i16(&mut w, height.min(i16::MAX as u32) as i16)?; // rcFrame.bottom
        debug_assert_eq!(w.stream_position()? - strh_pos, 56);

        w.write_all(b"strf")?;
        write_u32(&mut w, 40)?;
        let strf_pos = w.stream_position()?;
        write_u32(&mut w, 40)?; // biSize
        write_i32(&mut w, width as i32)?; // biWidth
        write_i32(&mut w, height as i32)?; // biHeight
        write_u16(&mut w, 1)?; // biPlanes
        write_u16(&mut w, 24)?; // biBitCount
        w.write_all(b"MJPG")?; // biCompression
        write_u32(&mut w, width.saturating_mul(height).saturating_mul(3))?; // biSizeImage
        write_i32(&mut w, 0)?; // biXPelsPerMeter
        write_i32(&mut w, 0)?; // biYPelsPerMeter
        write_u32(&mut w, 0)?; // biClrUsed
        write_u32(&mut w, 0)?; // biClrImportant
        debug_assert_eq!(w.stream_position()? - strf_pos, 40);

        // 回填 strl 与 hdrl 的 LIST 大小
        let strl_end = w.stream_position()?;
        patch_u32(
            &mut w,
            strl_size_pos,
            (strl_end - (strl_size_pos + 4)) as u32,
        )?;
        let hdrl_end = w.stream_position()?;
        patch_u32(
            &mut w,
            hdrl_size_pos,
            (hdrl_end - (hdrl_size_pos + 4)) as u32,
        )?;

        // movi 列表
        w.write_all(b"LIST")?;
        let movi_size_pos = w.stream_position()?;
        write_u32(&mut w, 0)?;
        let movi_fourcc_pos = w.stream_position()?;
        w.write_all(b"movi")?;

        Ok(Self {
            w,
            base,
            riff_size_pos,
            movi_size_pos,
            movi_fourcc_pos,
            avih_pos,
            strh_pos,
            index: Vec::new(),
            first_ts_ms: None,
            last_ts_ms: None,
            max_frame_size: 0,
            finished: false,
        })
    }

    /// 最近写入帧的时间戳（毫秒）。
    pub fn last_ts_ms(&self) -> Option<u32> {
        self.last_ts_ms
    }

    /// 已写入帧数。
    pub fn frame_count(&self) -> u32 {
        self.index.len() as u32
    }

    /// 写入一帧 JPEG 数据；`ts_ms` 为被控端会话时间戳（毫秒）。
    pub fn write_frame(&mut self, ts_ms: u32, jpeg: &[u8]) -> Result<(), AviError> {
        if self.finished {
            return Err(AviError::InvalidFrame("写入器已收尾"));
        }
        if !is_valid_jpeg_frame(jpeg) {
            return Err(AviError::InvalidFrame("不是有效的 JPEG 帧"));
        }
        if let Some(last) = self.last_ts_ms {
            if ts_ms < last {
                return Err(AviError::TimestampWentBack);
            }
        }
        if self.index.len() >= u32::MAX as usize {
            return Err(AviError::TooLarge);
        }
        let chunk_pos = self.w.stream_position()?;
        let relative = chunk_pos.saturating_sub(self.movi_fourcc_pos);
        if relative > u32::MAX as u64 || jpeg.len() > u32::MAX as usize {
            return Err(AviError::TooLarge);
        }
        let padded = jpeg.len() + (jpeg.len() & 1);
        let projected = (chunk_pos - self.base)
            .saturating_add(8)
            .saturating_add(padded as u64)
            .saturating_add((self.index.len() as u64 + 1) * 16)
            .saturating_add(8);
        if projected > MAX_AVI_BYTES {
            return Err(AviError::TooLarge);
        }

        self.w.write_all(b"00dc")?;
        write_u32(&mut self.w, jpeg.len() as u32)?;
        self.w.write_all(jpeg)?;
        if jpeg.len() & 1 == 1 {
            self.w.write_all(&[0u8])?;
        }
        self.index.push(AviIndexEntry {
            offset: relative as u32,
            size: jpeg.len() as u32,
        });
        if self.first_ts_ms.is_none() {
            self.first_ts_ms = Some(ts_ms);
        }
        self.last_ts_ms = Some(ts_ms);
        self.max_frame_size = self.max_frame_size.max(jpeg.len() as u32);
        Ok(())
    }

    /// 收尾：回填头部与列表大小、写入 `idx1` 索引，返回底层写入器与统计。
    pub fn finish(mut self) -> Result<(W, AviSummary), AviError> {
        self.finished = true;
        let movi_end = self.w.stream_position()?;
        let movi_size = movi_end - self.movi_fourcc_pos;
        patch_u32(&mut self.w, self.movi_size_pos, movi_size as u32)?;

        // idx1 索引：偏移相对 movi 四字符码位置，首页块为 4
        self.w.write_all(b"idx1")?;
        let idx_size = (self.index.len() as u64) * 16;
        write_u32(&mut self.w, idx_size as u32)?;
        for entry in &self.index {
            self.w.write_all(b"00dc")?;
            write_u32(&mut self.w, 0x10)?; // AVIIF_KEYFRAME：MJPEG 每帧均可独立解码
            write_u32(&mut self.w, entry.offset)?;
            write_u32(&mut self.w, entry.size)?;
        }

        let end = self.w.stream_position()?;
        patch_u32(
            &mut self.w,
            self.riff_size_pos,
            (end - self.base - 8) as u32,
        )?;

        let frames = self.index.len() as u32;
        let frames_u64 = frames as u64;
        let (total_ms, us_per_frame) = if frames == 0 {
            (0u64, 0u64)
        } else if frames == 1 {
            (33u64, 33_000u64)
        } else {
            let first = self.first_ts_ms.unwrap_or(0);
            let last = self.last_ts_ms.unwrap_or(first);
            let span = last.saturating_sub(first) as u64;
            if span == 0 {
                (frames_u64.saturating_mul(33), 33_000)
            } else {
                let total = span
                    .saturating_mul(frames_u64)
                    .checked_div(frames_u64 - 1)
                    .unwrap_or(span)
                    .max(1);
                (total, (total.saturating_mul(1000) / frames_u64).max(1))
            }
        };
        let scale = total_ms.clamp(1, u32::MAX as u64) as u32;
        let rate = frames_u64.saturating_mul(1000).min(u32::MAX as u64) as u32;
        let max_bytes_per_sec = if total_ms > 0 {
            (movi_size.saturating_mul(1000) / total_ms).min(u32::MAX as u64) as u32
        } else {
            0
        };

        // 回填 avih
        patch_u32(
            &mut self.w,
            self.avih_pos + AVIH_MICROSEC_PER_FRAME,
            us_per_frame.min(u32::MAX as u64) as u32,
        )?;
        patch_u32(
            &mut self.w,
            self.avih_pos + AVIH_MAX_BYTES_PER_SEC,
            max_bytes_per_sec,
        )?;
        patch_u32(&mut self.w, self.avih_pos + AVIH_TOTAL_FRAMES, frames)?;
        patch_u32(
            &mut self.w,
            self.avih_pos + AVIH_SUGGESTED_BUFFER,
            self.max_frame_size,
        )?;

        // 回填 strh
        patch_u32(&mut self.w, self.strh_pos + STRH_SCALE, scale)?;
        patch_u32(&mut self.w, self.strh_pos + STRH_RATE, rate)?;
        patch_u32(&mut self.w, self.strh_pos + STRH_LENGTH, frames)?;
        patch_u32(
            &mut self.w,
            self.strh_pos + STRH_SUGGESTED_BUFFER,
            self.max_frame_size,
        )?;
        self.w.flush()?;

        Ok((
            self.w,
            AviSummary {
                frames,
                duration_ms: total_ms,
                bytes: end - self.base,
            },
        ))
    }
}

fn is_valid_jpeg_frame(jpeg: &[u8]) -> bool {
    jpeg.len() >= 4 && jpeg[0] == 0xFF && jpeg[1] == 0xD8
}

fn write_u16<W: Write>(w: &mut W, v: u16) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn write_i16<W: Write>(w: &mut W, v: i16) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn write_u32<W: Write>(w: &mut W, v: u32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn write_i32<W: Write>(w: &mut W, v: i32) -> io::Result<()> {
    w.write_all(&v.to_le_bytes())
}

fn patch_u32<W: Write + Seek>(w: &mut W, pos: u64, v: u32) -> io::Result<()> {
    let cur = w.stream_position()?;
    w.seek(SeekFrom::Start(pos))?;
    w.write_all(&v.to_le_bytes())?;
    w.seek(SeekFrom::Start(cur))?;
    Ok(())
}

// ============================================================
// 后台录制线程与共享开关
// ============================================================

/// 一次会话录制的汇总结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordingSummary {
    /// 成功收尾的录像文件（切换显示器、分辨率变化或文件达到上限时会拆成多个文件）
    pub files: Vec<PathBuf>,
    /// 已写入的总帧数
    pub frames: u64,
    /// 各文件累计时长（毫秒）
    pub duration_ms: u64,
    /// 非致命错误（非法帧、磁盘写入失败等）
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
struct RecordingConfig {
    dir: PathBuf,
    peer_id: String,
    direction: RecordingDirection,
}

enum RecordCommand {
    Frame {
        ts_ms: u32,
        width: u16,
        height: u16,
        jpeg: Vec<u8>,
        display_idx: u32,
    },
}

struct ActiveRecorder {
    tx: Sender<RecordCommand>,
    join: JoinHandle<RecordingSummary>,
}

/// 会话内的录制开关，由视频线程与会话控制方共享。
#[derive(Clone, Default)]
pub struct RecorderSwitch {
    inner: Arc<Mutex<Option<ActiveRecorder>>>,
}

impl RecorderSwitch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_recording(&self) -> bool {
        lock(&self.inner).is_some()
    }

    /// 开始录制：创建保存目录并启动后台写线程；未收到帧前不会产生空文件。
    pub fn start(
        &self,
        dir: PathBuf,
        peer_id: String,
        direction: RecordingDirection,
    ) -> Result<(), String> {
        let mut guard = lock(&self.inner);
        if guard.is_some() {
            return Err("已经在录制".to_string());
        }
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("创建录像目录失败（{}）：{e}", dir.display()))?;
        let config = RecordingConfig {
            dir,
            peer_id,
            direction,
        };
        let (tx, rx) = mpsc::channel();
        let join = thread::Builder::new()
            .name("restdesk-recorder".to_string())
            .spawn(move || run_recorder(rx, config))
            .map_err(|e| format!("启动录制线程失败：{e}"))?;
        *guard = Some(ActiveRecorder { tx, join });
        Ok(())
    }

    /// 停止录制并等待后台线程收尾，返回录像汇总。
    pub fn stop(&self) -> Result<RecordingSummary, String> {
        let active = lock(&self.inner).take();
        let Some(ActiveRecorder { tx, join }) = active else {
            return Err("当前未在录制".to_string());
        };
        drop(tx);
        join.join().map_err(|_| "录制线程异常退出".to_string())
    }

    /// 向后台线程投递一帧（未录制时直接忽略；不阻塞视频线程）。
    pub fn write_frame(&self, frame: &OwnedVideoFrame, display_idx: u32) {
        if let Some(jpeg) = frame.jpeg() {
            self.write_frame_data(frame.ts_ms, frame.width, frame.height, display_idx, jpeg);
            return;
        }
        // 硬件编码帧（H.264/H.265）没有现成 JPEG：仅在录制开启时把主控端解码出的 RGB 转成 JPEG
        let Some(rgb) = &frame.rgb else {
            return;
        };
        if !self.is_recording() {
            return;
        }
        let width = frame.width;
        let height = frame.height;
        if width == 0 || height == 0 || rgb.len() != usize::from(width) * usize::from(height) * 3 {
            log::warn!("录像帧 RGB 数据尺寸不匹配，已跳过");
            return;
        }
        let mut jpeg = Vec::new();
        let encoder = jpeg_encoder::Encoder::new(&mut jpeg, 80);
        if let Err(e) = encoder.encode(rgb, width, height, jpeg_encoder::ColorType::Rgb) {
            log::warn!("录像帧 JPEG 转码失败: {e}");
            return;
        }
        self.write_frame_data(frame.ts_ms, width, height, display_idx, &jpeg);
    }

    /// 向后台线程投递一帧原始 JPEG 数据（被控端推流线程直接写入编码结果时使用）。
    pub fn write_frame_data(
        &self,
        ts_ms: u32,
        width: u16,
        height: u16,
        display_idx: u32,
        jpeg: &[u8],
    ) {
        let guard = lock(&self.inner);
        let Some(active) = guard.as_ref() else {
            return;
        };
        let jpeg = jpeg.to_vec();
        if active
            .tx
            .send(RecordCommand::Frame {
                ts_ms,
                width,
                height,
                jpeg,
                display_idx,
            })
            .is_err()
        {
            log::debug!("录制线程已退出，丢弃视频帧");
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct OpenRecorder {
    path: PathBuf,
    display_idx: u32,
    width: u16,
    height: u16,
    writer: MjpegAviWriter<File>,
    /// 写入器创建时刻（首帧到达时创建，对应 RustDesk `RecorderApi` 的 `start: Instant::now()`）
    started: Instant,
}

fn push_error(errors: &mut Vec<String>, msg: String) {
    log::warn!("{msg}");
    if errors.len() < MAX_RECORDED_ERRORS {
        errors.push(msg);
    }
}

fn finish_current(
    current: &mut Option<OpenRecorder>,
    files: &mut Vec<PathBuf>,
    duration_ms: &mut u64,
    errors: &mut Vec<String>,
) {
    let Some(rec) = current.take() else {
        return;
    };
    match rec.writer.finish() {
        Ok((file, summary)) if summary.frames == 0 => {
            // 未写入任何帧的空文件直接清理，避免在录像目录留下无法播放的文件
            drop(file);
            let _ = std::fs::remove_file(&rec.path);
        }
        // 参照 RustDesk 的 `MIN_SECS` 规则：不足 1 秒的录像收尾后直接删除，不记入保存列表
        Ok((file, summary)) if rec.started.elapsed() < Duration::from_secs(MIN_RECORDING_SECS) => {
            drop(file);
            let _ = std::fs::remove_file(&rec.path);
            log::info!(
                "录像不足 {} 秒，已删除：{}（{} 帧，{} ms）",
                MIN_RECORDING_SECS,
                rec.path.display(),
                summary.frames,
                summary.duration_ms
            );
        }
        Ok((_file, summary)) => {
            log::info!(
                "录像文件已保存：{}（{} 帧，{} ms）",
                rec.path.display(),
                summary.frames,
                summary.duration_ms
            );
            *duration_ms = duration_ms.saturating_add(summary.duration_ms);
            files.push(rec.path);
        }
        Err(e) => push_error(
            errors,
            format!("结束录像失败（{}）：{e}", rec.path.display()),
        ),
    }
}

fn open_recorder(
    config: &RecordingConfig,
    width: u16,
    height: u16,
    display_idx: u32,
) -> Result<OpenRecorder, String> {
    let stamp = restdesk_platform::system::local_recording_timestamp();
    let base = recording_file_name_for(config.direction, &config.peer_id, display_idx, &stamp);
    let mut last_err = None;
    for n in 0..10_000u32 {
        let path = config.dir.join(numbered_file_name(&base, n));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => {
                let writer = MjpegAviWriter::new(file, width as u32, height as u32)
                    .map_err(|e| format!("创建录像文件失败（{}）：{e}", path.display()))?;
                return Ok(OpenRecorder {
                    path,
                    display_idx,
                    width,
                    height,
                    writer,
                    started: Instant::now(),
                });
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
            }
            Err(e) => {
                return Err(format!("创建录像文件失败（{}）：{e}", path.display()));
            }
        }
    }
    Err(format!(
        "无法生成唯一的录像文件名：{}",
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

fn run_recorder(rx: mpsc::Receiver<RecordCommand>, config: RecordingConfig) -> RecordingSummary {
    let mut current: Option<OpenRecorder> = None;
    let mut summary = RecordingSummary::default();

    while let Ok(RecordCommand::Frame {
        ts_ms,
        width,
        height,
        jpeg,
        display_idx,
    }) = rx.recv()
    {
        if width == 0 || height == 0 {
            push_error(
                &mut summary.errors,
                "收到尺寸为 0 的视频帧，已跳过".to_string(),
            );
            continue;
        }
        // 先校验帧头再打开文件，避免首帧非法时创建空录像文件
        if !is_valid_jpeg_frame(&jpeg) {
            push_error(
                &mut summary.errors,
                "跳过非法视频帧：不是有效的 JPEG 帧".to_string(),
            );
            continue;
        }

        let mut rotate_attempted = false;
        loop {
            // 显示器切换或分辨率变化时另起文件（对应 RustDesk Recorder::check 的宽高/格式变化处理）
            if current.as_ref().is_some_and(|rec| {
                rec.display_idx != display_idx || rec.width != width || rec.height != height
            }) {
                finish_current(
                    &mut current,
                    &mut summary.files,
                    &mut summary.duration_ms,
                    &mut summary.errors,
                );
            }
            if current.is_none() {
                match open_recorder(&config, width, height, display_idx) {
                    Ok(rec) => current = Some(rec),
                    Err(e) => {
                        push_error(&mut summary.errors, e);
                        break;
                    }
                }
            }

            let rec = current.as_mut().expect("已确保打开录像文件");
            match rec.writer.write_frame(ts_ms, &jpeg) {
                Ok(()) => {
                    summary.frames += 1;
                    break;
                }
                // 时间戳回退或达到 4 GiB 上限：收尾当前文件后另起一个继续录
                Err(AviError::TimestampWentBack | AviError::TooLarge) if !rotate_attempted => {
                    rotate_attempted = true;
                    finish_current(
                        &mut current,
                        &mut summary.files,
                        &mut summary.duration_ms,
                        &mut summary.errors,
                    );
                }
                Err(AviError::InvalidFrame(reason)) => {
                    push_error(&mut summary.errors, format!("跳过非法视频帧：{reason}"));
                    break;
                }
                Err(e) => {
                    push_error(&mut summary.errors, e.to_string());
                    // 磁盘写入失败后结束当前文件，避免后续帧继续写入损坏文件
                    finish_current(
                        &mut current,
                        &mut summary.files,
                        &mut summary.duration_ms,
                        &mut summary.errors,
                    );
                    break;
                }
            }
        }
    }

    finish_current(
        &mut current,
        &mut summary.files,
        &mut summary.duration_ms,
        &mut summary.errors,
    );
    summary
}

#[cfg(test)]
mod tests;
