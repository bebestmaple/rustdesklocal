//! 屏幕采集抽象与测试用的合成屏幕源。

use restdesk_protocol::DisplayInfo;

use crate::PlatformError;

/// 一帧屏幕画面（RGB24，行优先，无行填充）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScreenFrame {
    pub width: u32,
    pub height: u32,
    /// 长度为 `width * height * 3` 的 RGB 字节
    pub rgb: Vec<u8>,
}

impl ScreenFrame {
    /// 按目标尺寸调整缓冲（复用已有内存，避免每帧重新分配）。
    pub fn resize(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        let need = (width as usize) * (height as usize) * 3;
        if self.rgb.len() != need {
            self.rgb.resize(need, 0);
        }
    }

    /// 读取指定像素的 RGB 值（越界返回 `None`）。
    pub fn pixel(&self, x: u32, y: u32) -> Option<[u8; 3]> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 3;
        let s = self.rgb.get(idx..idx + 3)?;
        Some([s[0], s[1], s[2]])
    }
}

/// 将 32 位 BGRA 像素缓冲（每像素 4 字节，B,G,R,A/X 顺序）转换为紧凑 RGB24。
///
/// `width * height * 4` 必须不超过 `src.len()`。
pub fn bgra_to_rgb(
    src: &[u8],
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) -> Result<(), PlatformError> {
    let need = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| PlatformError::Api("屏幕尺寸溢出".into()))?;
    if src.len() < need {
        return Err(PlatformError::Api(format!(
            "BGRA 缓冲长度不足: 需要 {need}，实际 {}",
            src.len()
        )));
    }
    dst.clear();
    dst.reserve_exact(width * height * 3);
    // 逐像素 B,G,R -> R,G,B
    for px in src[..need].chunks_exact(4) {
        dst.push(px[2]);
        dst.push(px[1]);
        dst.push(px[0]);
    }
    Ok(())
}

/// 屏幕采集源抽象。
pub trait ScreenSource: Send {
    /// 目标屏幕的像素尺寸（宽, 高）。
    fn dimensions(&self) -> (u32, u32);

    /// 采集一帧画面写入 `out`（允许复用 `out` 中的内存）。
    fn capture(&mut self, out: &mut ScreenFrame) -> Result<(), PlatformError>;
}

/// 创建当前平台的屏幕采集源（主显示器）。
pub fn create_screen_source() -> Result<Box<dyn ScreenSource>, PlatformError> {
    #[cfg(windows)]
    {
        Ok(Box::new(crate::windows::GdiScreenSource::new()?))
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported("屏幕采集"))
    }
}

/// 枚举当前平台的显示器列表（按虚拟桌面坐标从左到右、从上到下排序，带主屏标记）。
pub fn list_displays() -> Result<Vec<DisplayInfo>, PlatformError> {
    #[cfg(windows)]
    {
        crate::windows::list_displays()
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported("显示器枚举"))
    }
}

/// 创建指定序号的显示器采集源（序号来自 [`list_displays`]）。
pub fn create_screen_source_for(index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
    #[cfg(windows)]
    {
        Ok(Box::new(crate::windows::GdiScreenSource::new_for(index)?))
    }
    #[cfg(not(windows))]
    {
        let _ = index;
        Err(PlatformError::Unsupported("多显示器屏幕采集"))
    }
}

/// 合成屏幕源：不依赖系统屏幕，按帧序号生成会变化的渐变画面。
///
/// 供集成测试、自检与无显示环境使用；每帧画面不同，便于验证“有变化才推送”的逻辑。
pub struct SyntheticScreenSource {
    width: u32,
    height: u32,
    tick: u32,
}

impl SyntheticScreenSource {
    /// 创建指定尺寸的合成屏幕源。
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            tick: 0,
        }
    }

    /// 当前已生成的帧序号。
    pub fn tick(&self) -> u32 {
        self.tick
    }
}

impl ScreenSource for SyntheticScreenSource {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn capture(&mut self, out: &mut ScreenFrame) -> Result<(), PlatformError> {
        self.tick = self.tick.wrapping_add(1);
        let w = self.width as usize;
        let h = self.height as usize;
        out.resize(self.width, self.height);
        let tick = self.tick as u8;
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 3;
                // 横向渐变 + 纵向渐变 + 随时间移动的高亮块，保证相邻帧不同
                let r = ((x * 255) / w.max(1)) as u8;
                let g = ((y * 255) / h.max(1)) as u8;
                let bx = (self.tick as usize * 7) % w.max(1);
                let by = (self.tick as usize * 5) % h.max(1);
                let highlight = x.abs_diff(bx) < 8 && y.abs_diff(by) < 8;
                out.rgb[idx] = if highlight { 255 } else { r };
                out.rgb[idx + 1] = if highlight { tick } else { g };
                out.rgb[idx + 2] = if highlight { 0 } else { tick.wrapping_add(r) };
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 帧缓冲调整与像素读取() {
        let mut f = ScreenFrame::default();
        f.resize(4, 3);
        assert_eq!(f.rgb.len(), 4 * 3 * 3);
        // 复用缓冲：尺寸不变时长度不变
        f.rgb[0] = 9;
        f.resize(4, 3);
        assert_eq!(f.rgb[0], 9);
        // 尺寸变化时重新调整
        f.resize(2, 2);
        assert_eq!(f.rgb.len(), 2 * 2 * 3);
        f.rgb[0..3].copy_from_slice(&[1, 2, 3]);
        f.rgb[3..6].copy_from_slice(&[4, 5, 6]);
        assert_eq!(f.pixel(0, 0), Some([1, 2, 3]));
        assert_eq!(f.pixel(1, 0), Some([4, 5, 6]));
        assert_eq!(f.pixel(2, 0), None);
        assert_eq!(f.pixel(0, 2), None);
    }

    #[test]
    fn bgra_转_rgb_正确() {
        // 两个像素：BGR = (10,20,30) 和 (40,50,60)
        let src = [10u8, 20, 30, 255, 40, 50, 60, 0];
        let mut dst = vec![9u8; 100]; // 旧数据应被清空
        bgra_to_rgb(&src, 2, 1, &mut dst).unwrap();
        assert_eq!(dst, vec![30, 20, 10, 60, 50, 40]);
    }

    #[test]
    fn bgra_缓冲不足时报错() {
        let mut dst = Vec::new();
        let err = bgra_to_rgb(&[0u8; 7], 2, 1, &mut dst).unwrap_err();
        assert!(matches!(err, PlatformError::Api(_)));
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn 合成屏幕源每帧不同且尺寸正确() {
        let mut src = SyntheticScreenSource::new(64, 48);
        assert_eq!(src.dimensions(), (64, 48));
        let mut a = ScreenFrame::default();
        let mut b = ScreenFrame::default();
        src.capture(&mut a).unwrap();
        src.capture(&mut b).unwrap();
        assert_eq!(a.width, 64);
        assert_eq!(a.height, 48);
        assert_eq!(a.rgb.len(), 64 * 48 * 3);
        assert_ne!(a, b, "相邻帧应不同");
        assert_eq!(src.tick(), 2);
        // 捕获到同一缓冲对象也正常工作
        let mut c = ScreenFrame::default();
        src.capture(&mut c).unwrap();
        src.capture(&mut c).unwrap();
        assert_eq!(c.width, 64);
    }

    #[test]
    fn 合成屏幕源支持极窄尺寸() {
        let mut src = SyntheticScreenSource::new(1, 1);
        let mut f = ScreenFrame::default();
        src.capture(&mut f).unwrap();
        assert_eq!(f.rgb.len(), 3);
    }

    #[test]
    fn 平台错误显示文本完整() {
        let errs = [
            PlatformError::Unsupported("x"),
            PlatformError::NoDisplay,
            PlatformError::Api("y".into()),
            PlatformError::Io(std::io::Error::new(std::io::ErrorKind::Other, "z")),
        ];
        for e in errs {
            assert!(!e.to_string().is_empty());
            let _: &dyn std::error::Error = &e;
        }
        let io_err: PlatformError = std::io::Error::new(std::io::ErrorKind::Other, "a").into();
        assert!(matches!(io_err, PlatformError::Io(_)));
    }
}
