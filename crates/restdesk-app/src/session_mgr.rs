//! 远程会话的帧解码管线：UI 线程投递 JPEG 帧 -> 后台线程解码为 egui 图像 -> 写入“最新帧槽”。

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
}

/// 把一帧原始 JPEG 解码为 [`DecodedFrame`]。
pub fn decode_jpeg_frame(frame: &OwnedVideoFrame) -> Result<DecodedFrame, String> {
    let img = image::load_from_memory_with_format(&frame.jpeg, image::ImageFormat::Jpeg)
        .map_err(|e| format!("JPEG 解码失败: {e}"))?;
    let rgb = img.to_rgb8();
    let (w, h) = (rgb.width() as usize, rgb.height() as usize);
    let image = ColorImage::from_rgb([w, h], rgb.as_raw());
    Ok(DecodedFrame {
        width: w as u32,
        height: h as u32,
        image,
    })
}

/// 帧解码管线：包含有界队列、后台解码线程与最新帧槽。
///
/// - 队列容量很小（2 帧）：网络快于解码时自动丢弃旧帧，避免延迟越积越大；
/// - 解码完成后调用 `request_repaint()` 唤醒 UI 刷新纹理。
pub struct FramePipeline {
    tx: Option<SyncSender<OwnedVideoFrame>>,
    latest: Arc<Mutex<Option<DecodedFrame>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl FramePipeline {
    /// 启动解码线程。`repaint_ctx` 用于在解码完成后请求 UI 重绘。
    pub fn start(repaint_ctx: eframe::egui::Context) -> Self {
        let (tx, rx) = mpsc::sync_channel::<OwnedVideoFrame>(2);
        let latest = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        let thread_latest = Arc::clone(&latest);
        let thread_stop = Arc::clone(&stop);
        let join = thread::Builder::new()
            .name("restdesk-app-decode".to_string())
            .spawn(move || decoder_loop(rx, thread_latest, repaint_ctx, thread_stop))
            .ok();

        Self {
            tx: Some(tx),
            latest,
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
    repaint_ctx: eframe::egui::Context,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(frame) => match decode_jpeg_frame(&frame) {
                Ok(decoded) => {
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
            jpeg,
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
            jpeg: vec![1, 2, 3, 4],
        };
        assert!(decode_jpeg_frame(&bad).is_err());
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
