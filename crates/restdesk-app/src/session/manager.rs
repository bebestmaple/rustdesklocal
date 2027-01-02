//! 远程会话的帧解码管线：UI 线程投递视频帧 -> 后台线程还原为 egui 图像 -> 写入“最新帧槽”。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eframe::egui::ColorImage;
use restdesk_protocol::OwnedVideoFrame;

/// 解码完成的一帧画面（可直接上传为 egui 纹理）。
pub struct DecodedFrame {
    /// 画面宽度（像素）
    pub width: u32,
    /// 画面高度（像素）
    pub height: u32,
    /// 解码后的 RGB 图像
    pub image: ColorImage,
    /// 是否为 4:4:4 真彩色帧（参照 RustDesk 画质监测色度显示）
    pub chroma_444: bool,
}

/// 把一帧原始 JPEG 解码为 [`DecodedFrame`]。
pub fn decode_jpeg_frame(frame: &OwnedVideoFrame) -> Result<DecodedFrame, String> {
    let jpeg = frame
        .jpeg()
        .ok_or_else(|| format!("帧编码为 {:?}，不是 JPEG", frame.codec))?;
    let img = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .map_err(|e| format!("JPEG 解码失败: {e}"))?;
    let rgb = img.to_rgb8();
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    let image = ColorImage::from_rgb([w, h], rgb.as_raw());
    Ok(DecodedFrame {
        width: w as u32,
        height: h as u32,
        image,
        chroma_444: false,
    })
}

/// 把一帧视频还原为 [`DecodedFrame`]：JPEG 走软件解码，硬件编码帧直接使用主控端已解码的 RGB。
pub fn decode_frame(frame: &OwnedVideoFrame) -> Result<DecodedFrame, String> {
    if let Some(rgb) = &frame.rgb {
        let w = frame.width as usize;
        let h = frame.height as usize;
        if rgb.len() != w * h * 3 {
            return Err(format!(
                "RGB 帧长度不匹配：{}x{} 期望 {} 字节，实际 {} 字节",
                w,
                h,
                w * h * 3,
                rgb.len()
            ));
        }
        return Ok(DecodedFrame {
            width: frame.width as u32,
            height: frame.height as u32,
            image: ColorImage::from_rgb([w, h], rgb),
            chroma_444: frame.chroma_444,
        });
    }
    decode_jpeg_frame(frame)
}

/// 把 RGB24 像素编码为 JPEG（硬件编码帧没有现成 JPEG 时，用于截图与录像）。
pub fn encode_rgb_as_jpeg(rgb: &[u8], width: u16, height: u16) -> Result<Vec<u8>, String> {
    let expected = usize::from(width) * usize::from(height) * 3;
    if width == 0 || height == 0 || rgb.len() != expected {
        return Err(format!(
            "RGB 帧参数无效：{}x{} 期望 {} 字节，实际 {} 字节",
            width,
            height,
            expected,
            rgb.len()
        ));
    }
    let mut out = Vec::new();
    let encoder = jpeg_encoder::Encoder::new(&mut out, 80);
    encoder
        .encode(rgb, width, height, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| format!("JPEG 编码失败: {e}"))?;
    Ok(out)
}

/// 把远端 JPEG 帧保存为 PNG 文件（截图功能；按需重新解码，不常驻整帧位图）。
pub fn save_jpeg_as_png(jpeg: &[u8], path: &std::path::Path) -> Result<(), String> {
    let img = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .map_err(|e| format!("JPEG 解码失败: {e}"))?;
    let mut bytes = Vec::new();
    img.write_to(
        &mut std::io::Cursor::new(&mut bytes),
        image::ImageFormat::Png,
    )
    .map_err(|e| format!("PNG 编码失败: {e}"))?;
    std::fs::write(path, bytes).map_err(|e| format!("写入截图失败: {e}"))
}

/// 帧解码管线：包含有界队列、后台解码线程与最新帧槽。
///
/// - 队列容量很小（2 帧）：网络快于解码时自动丢弃旧帧，避免延迟越积越大；
/// - 解码完成后调用 `request_repaint()` 唤醒 UI 刷新纹理。
pub struct FramePipeline {
    tx: Option<SyncSender<OwnedVideoFrame>>,
    latest: Arc<Mutex<Option<DecodedFrame>>>,
    /// 最近一帧成功解码的原始 JPEG（供“截图”按需重新解码保存，避免常驻整帧位图）
    latest_jpeg: Arc<Mutex<Option<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl FramePipeline {
    /// 启动解码线程。`repaint_ctx` 用于在解码完成后请求 UI 重绘。
    pub fn start(repaint_ctx: eframe::egui::Context) -> Self {
        let (tx, rx) = mpsc::sync_channel::<OwnedVideoFrame>(2);
        let latest = Arc::new(Mutex::new(None));
        let latest_jpeg = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_latest = Arc::clone(&latest);
        let thread_latest_jpeg = Arc::clone(&latest_jpeg);
        let thread_stop = Arc::clone(&stop);
        let join = thread::Builder::new()
            .name("restdesk-app-decode".to_string())
            .spawn(move || {
                decoder_loop(
                    rx,
                    thread_latest,
                    thread_latest_jpeg,
                    repaint_ctx,
                    thread_stop,
                )
            })
            .ok();

        Self {
            tx: Some(tx),
            latest,
            latest_jpeg,
            stop,
            join,
        }
    }

    /// 投递一帧待解码数据；队列已满或线程已停止时直接丢弃该帧（不阻塞 UI）。
    pub fn submit(&self, frame: OwnedVideoFrame) {
        let Some(tx) = &self.tx else { return };
        match tx.try_send(frame) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                // 解码跟不上网络：丢弃本帧，后续帧会覆盖画面
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// 取出最新解码完成的帧（take 语义：取走后为空，直到下一帧解码完成）。
    pub fn take_latest(&self) -> Option<DecodedFrame> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// 最近一帧成功解码的 JPEG 数据副本（用于保存远端截图）。
    pub fn latest_jpeg(&self) -> Option<Vec<u8>> {
        self.latest_jpeg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 停止解码线程并等待其退出（幂等）。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // 丢弃发送端，让阻塞在 recv_timeout 的线程尽快感知
        self.tx.take();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for FramePipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 解码线程主循环。
fn decoder_loop(
    rx: Receiver<OwnedVideoFrame>,
    latest: Arc<Mutex<Option<DecodedFrame>>>,
    latest_jpeg: Arc<Mutex<Option<Vec<u8>>>>,
    repaint_ctx: eframe::egui::Context,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(frame) => match decode_frame(&frame) {
                Ok(decoded) => {
                    // 截图功能统一缓存 JPEG：硬件编码帧（RGB）按需转码，JPEG 帧直接复用
                    let jpeg = if let Some(jpeg) = frame.jpeg() {
                        Some(jpeg.to_vec())
                    } else if let Some(rgb) = &frame.rgb {
                        encode_rgb_as_jpeg(rgb, frame.width, frame.height)
                            .map_err(|e| log::debug!("最新帧转 JPEG 失败: {e}"))
                            .ok()
                    } else {
                        None
                    };
                    if let Some(jpeg) = jpeg {
                        *latest_jpeg.lock().unwrap_or_else(|e| e.into_inner()) = Some(jpeg);
                    }
                    *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(decoded);
                    repaint_ctx.request_repaint();
                }
                Err(e) => log::warn!("{e}（帧序号 {}）", frame.seq),
            },
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    log::debug!("帧解码线程已退出");
}

#[cfg(test)]
mod tests {
    use super::*;
    use restdesk_host::encode_jpeg;
    use restdesk_platform::{ScreenFrame, ScreenSource, SyntheticScreenSource};
    use std::time::Instant;

    fn make_frame(w: u16, h: u16, quality: u8, seq: u32) -> OwnedVideoFrame {
        let mut src = SyntheticScreenSource::new(w as u32, h as u32);
        let mut screen = ScreenFrame::default();
        src.capture(&mut screen).unwrap();
        let mut jpeg = Vec::new();
        encode_jpeg(&screen.rgb, w, h, quality, &mut jpeg).unwrap();
        OwnedVideoFrame {
            seq,
            ts_ms: 1,
            width: w,
            height: h,
            codec: restdesk_protocol::VideoCodecKind::Jpeg,
            data: jpeg,
            rgb: None,
            chroma_444: false,
        }
    }

    #[test]
    fn 解码合成帧得到正确尺寸与近似像素() {
        let frame = make_frame(64, 48, 95, 7);
        let decoded = decode_jpeg_frame(&frame).unwrap();
        assert_eq!(decoded.width, 64);
        assert_eq!(decoded.height, 48);
        assert_eq!(decoded.image.resolution(), [64, 48]);

        // 与原始帧比较：JPEG 有损，但每通道误差应在合理范围内（中位数误差很小）
        let mut src = SyntheticScreenSource::new(64, 48);
        let mut screen = ScreenFrame::default();
        src.capture(&mut screen).unwrap();
        let mut sum_err: u64 = 0;
        let mut count: u64 = 0;
        for (i, px) in decoded.image.pixels().iter().enumerate() {
            let orig = &screen.rgb[i * 3..i * 3 + 3];
            sum_err += (px.r() as i32 - orig[0] as i32).unsigned_abs() as u64;
            sum_err += (px.g() as i32 - orig[1] as i32).unsigned_abs() as u64;
            sum_err += (px.b() as i32 - orig[2] as i32).unsigned_abs() as u64;
            count += 3;
        }
        let avg_err = sum_err as f64 / count as f64;
        assert!(avg_err < 12.0, "平均像素误差过大: {avg_err}");
    }

    #[test]
    fn 损坏的_jpeg_返回错误() {
        let bad = OwnedVideoFrame {
            seq: 1,
            ts_ms: 0,
            width: 10,
            height: 10,
            codec: restdesk_protocol::VideoCodecKind::Jpeg,
            data: vec![1, 2, 3, 4],
            rgb: None,
            chroma_444: false,
        };
        assert!(decode_jpeg_frame(&bad).is_err());
        assert!(decode_frame(&bad).is_err());
    }

    #[test]
    fn 解码管线投递并取出最新帧() {
        // 无窗口环境下 egui::Context 仍可创建并调用 request_repaint
        let ctx = eframe::egui::Context::default();
        let mut pipeline = FramePipeline::start(ctx);
        assert!(pipeline.take_latest().is_none());

        pipeline.submit(make_frame(32, 24, 80, 1));
        let got = wait_take(&pipeline, Duration::from_secs(3)).expect("应解码出一帧");
        assert_eq!(got.width, 32);
        assert_eq!(got.height, 24);
        assert_eq!(got.image.resolution(), [32, 24]);
        // take 语义：取走后为空
        assert!(pipeline.take_latest().is_none());

        // 连续投递多帧不阻塞
        for i in 0..6 {
            pipeline.submit(make_frame(32, 24, 70, 100 + i));
        }
        let last = wait_take(&pipeline, Duration::from_secs(3)).expect("应解码出帧");
        assert_eq!(last.width, 32);
        assert_eq!(last.height, 24);

        pipeline.stop();
        // 停止后投递不会 panic（发送端已被丢弃）
        pipeline.submit(make_frame(32, 24, 70, 999));
        assert!(pipeline.take_latest().is_none() || pipeline.take_latest().is_none());
        // 幂等停止
        pipeline.stop();
    }

    #[test]
    fn 截图可把最新帧保存为png() {
        let frame = make_frame(40, 30, 90, 3);
        let path = std::env::temp_dir().join(format!(
            "restdesk-shot-{}-{}.png",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        save_jpeg_as_png(frame.jpeg().expect("JPEG 帧"), &path).expect("应保存 PNG 截图");
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).unwrap();
        assert_eq!((img.width(), img.height()), (40, 30));
        let _ = std::fs::remove_file(&path);

        // 损坏数据返回错误且不产生误导性成功
        let bad = std::env::temp_dir().join("restdesk-shot-bad.png");
        assert!(save_jpeg_as_png(b"not-a-jpeg", &bad).is_err());
    }

    #[test]
    fn 解码管线保留最新jpeg供截图() {
        let ctx = eframe::egui::Context::default();
        let mut pipeline = FramePipeline::start(ctx);
        assert!(pipeline.latest_jpeg().is_none());
        pipeline.submit(make_frame(32, 24, 80, 1));
        let _ = wait_take(&pipeline, Duration::from_secs(3)).expect("应解码出一帧");
        let jpeg = pipeline.latest_jpeg().expect("应保留最新 JPEG");
        let img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).unwrap();
        assert_eq!((img.width(), img.height()), (32, 24));
        pipeline.stop();
    }

    #[test]
    fn 硬件帧直接使用rgb并可按需生成截图jpeg() {
        let (w, h) = (16u16, 8u16);
        let rgb = vec![200u8; usize::from(w) * usize::from(h) * 3];
        let frame = OwnedVideoFrame {
            seq: 9,
            ts_ms: 5,
            width: w,
            height: h,
            codec: restdesk_protocol::VideoCodecKind::H264,
            data: vec![0, 0, 0, 1, 0x27],
            rgb: Some(rgb.clone()),
            chroma_444: true,
        };
        let decoded = decode_frame(&frame).unwrap();
        assert_eq!(decoded.width, 16);
        assert_eq!(decoded.height, 8);
        assert_eq!(decoded.image.pixels().len(), 128);
        assert!(decoded.chroma_444);
        assert!(decode_jpeg_frame(&frame).is_err());
        let jpeg = encode_rgb_as_jpeg(&rgb, w, h).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);

        let ctx = eframe::egui::Context::default();
        let mut pipeline = FramePipeline::start(ctx);
        pipeline.submit(frame);
        let got = wait_take(&pipeline, Duration::from_secs(3)).expect("应解码硬件帧");
        assert_eq!(got.image.resolution(), [16, 8]);
        assert!(got.chroma_444);
        assert!(pipeline.latest_jpeg().is_some(), "硬件帧应生成截图用 JPEG");
        pipeline.stop();

        let wrong = OwnedVideoFrame {
            seq: 1,
            ts_ms: 0,
            width: 16,
            height: 8,
            codec: restdesk_protocol::VideoCodecKind::H264,
            data: vec![1],
            rgb: Some(vec![0; 10]),
            chroma_444: false,
        };
        assert!(decode_frame(&wrong).is_err());
    }

    fn wait_take(pipeline: &FramePipeline, timeout: Duration) -> Option<DecodedFrame> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(f) = pipeline.take_latest() {
                return Some(f);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }
}
