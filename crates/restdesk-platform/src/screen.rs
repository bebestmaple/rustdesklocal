//! 屏幕采集抽象与测试用的合成屏幕源。

use restdesk_protocol::{ALL_DISPLAYS_INDEX, DisplayInfo};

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
    bgra_rows_to_rgb(src, width * 4, width, height, dst)
}

/// 将带行跨距（`pitch`，如 DXGI 映射后的 `RowPitch`）的 32 位 BGRA 像素缓冲转换为紧凑 RGB24。
///
/// `pitch` 必须不小于 `width * 4`，且缓冲至少包含最后一行有效像素。
pub fn bgra_rows_to_rgb(
    src: &[u8],
    pitch: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) -> Result<(), PlatformError> {
    let row_len = width
        .checked_mul(4)
        .ok_or_else(|| PlatformError::Api("屏幕宽度溢出".into()))?;
    if pitch < row_len {
        return Err(PlatformError::Api(format!(
            "BGRA 行跨距不足: 需要至少 {row_len}，实际 {pitch}"
        )));
    }
    let need = if height == 0 {
        0
    } else {
        (height - 1)
            .checked_mul(pitch)
            .and_then(|n| n.checked_add(row_len))
            .ok_or_else(|| PlatformError::Api("屏幕尺寸溢出".into()))?
    };
    if src.len() < need {
        return Err(PlatformError::Api(format!(
            "BGRA 缓冲长度不足: 需要 {need}，实际 {}",
            src.len()
        )));
    }
    let out_len = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| PlatformError::Api("屏幕尺寸溢出".into()))?;
    dst.clear();
    dst.reserve_exact(out_len);
    for row in 0..height {
        let start = row * pitch;
        let row_src = &src[start..start + row_len];
        for px in row_src.chunks_exact(4) {
            dst.push(px[2]);
            dst.push(px[1]);
            dst.push(px[0]);
        }
    }
    Ok(())
}

/// 屏幕采集选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenCaptureOptions {
    /// Windows 上是否优先使用 DXGI 桌面复制采集；初始化或采集失败时自动回退 GDI。
    pub prefer_dxgi: bool,
    /// 隐私屏兼容降级：改用放大镜（Magnification API）采集并排除隐私遮罩窗口。
    pub magnifier_privacy: bool,
}

impl ScreenCaptureOptions {
    /// 返回复用当前选项、仅覆盖隐私屏放大镜采集标记的新选项。
    pub fn with_magnifier_privacy(mut self, enabled: bool) -> Self {
        self.magnifier_privacy = enabled;
        self
    }
}

impl Default for ScreenCaptureOptions {
    fn default() -> Self {
        Self {
            prefer_dxgi: true,
            magnifier_privacy: false,
        }
    }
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
    create_screen_source_with_options(ScreenCaptureOptions::default())
}

/// 按采集选项创建当前平台的主显示器采集源。
pub fn create_screen_source_with_options(
    options: ScreenCaptureOptions,
) -> Result<Box<dyn ScreenSource>, PlatformError> {
    #[cfg(windows)]
    {
        if options.magnifier_privacy {
            crate::windows_mag::create_magnifier_screen_source()
        } else {
            crate::windows_dxgi::create_screen_source(options)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = options;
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
    create_screen_source_for_with_options(index, ScreenCaptureOptions::default())
}

/// 按采集选项创建指定序号的显示器采集源。
pub fn create_screen_source_for_with_options(
    index: u32,
    options: ScreenCaptureOptions,
) -> Result<Box<dyn ScreenSource>, PlatformError> {
    #[cfg(windows)]
    {
        if options.magnifier_privacy {
            crate::windows_mag::create_magnifier_screen_source_for(index)
        } else {
            crate::windows_dxgi::create_screen_source_for(index, options)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (index, options);
        Err(PlatformError::Unsupported("多显示器屏幕采集"))
    }
}

/// 把多个显示器采集源合并成一张虚拟桌面画面（对应 RustDesk 的“显示全部显示器”）。
///
/// 各显示器按虚拟桌面坐标摆放，显示器之间的空隙填充黑色；宽高取自实际采集源尺寸。
pub struct CompositeScreenSource {
    tiles: Vec<CompositeTile>,
    info: DisplayInfo,
    scratch: ScreenFrame,
}

struct CompositeTile {
    origin_x: i64,
    origin_y: i64,
    width: u32,
    height: u32,
    source: Box<dyn ScreenSource>,
}

impl CompositeScreenSource {
    /// 用带虚拟桌面坐标的采集源构造合成源；列表为空或尺寸无效时返回错误。
    pub fn new(tiles: Vec<(DisplayInfo, Box<dyn ScreenSource>)>) -> Result<Self, PlatformError> {
        if tiles.is_empty() {
            return Err(PlatformError::NoDisplay);
        }
        let mut prepared = Vec::with_capacity(tiles.len());
        let mut min_x = i64::MAX;
        let mut min_y = i64::MAX;
        let mut max_x = i64::MIN;
        let mut max_y = i64::MIN;
        for (display, source) in tiles {
            let (width, height) = source.dimensions();
            if width == 0 || height == 0 {
                return Err(PlatformError::Api(format!(
                    "显示器 {} 尺寸无效: {width}x{height}",
                    display.name
                )));
            }
            let x0 = display.origin_x as i64;
            let y0 = display.origin_y as i64;
            let Some(x1) = x0.checked_add(width as i64) else {
                return Err(PlatformError::Api("虚拟桌面坐标溢出".into()));
            };
            let Some(y1) = y0.checked_add(height as i64) else {
                return Err(PlatformError::Api("虚拟桌面坐标溢出".into()));
            };
            min_x = min_x.min(x0);
            min_y = min_y.min(y0);
            max_x = max_x.max(x1);
            max_y = max_y.max(y1);
            prepared.push(CompositeTile {
                origin_x: x0,
                origin_y: y0,
                width,
                height,
                source,
            });
        }
        let width = u32::try_from(max_x - min_x)
            .ok()
            .filter(|w| *w > 0)
            .ok_or_else(|| PlatformError::Api("虚拟桌面宽度无效".into()))?;
        let height = u32::try_from(max_y - min_y)
            .ok()
            .filter(|h| *h > 0)
            .ok_or_else(|| PlatformError::Api("虚拟桌面高度无效".into()))?;
        let info = DisplayInfo {
            index: ALL_DISPLAYS_INDEX,
            name: "全部显示器".to_string(),
            width,
            height,
            origin_x: i32::try_from(min_x)
                .map_err(|_| PlatformError::Api("虚拟桌面横向坐标超出范围".into()))?,
            origin_y: i32::try_from(min_y)
                .map_err(|_| PlatformError::Api("虚拟桌面纵向坐标超出范围".into()))?,
            primary: false,
        };
        Ok(Self {
            tiles: prepared,
            info,
            scratch: ScreenFrame::default(),
        })
    }

    /// 合并后虚拟桌面的显示器信息（序号为 [`ALL_DISPLAYS_INDEX`]）。
    pub fn info(&self) -> &DisplayInfo {
        &self.info
    }
}

impl ScreenSource for CompositeScreenSource {
    fn dimensions(&self) -> (u32, u32) {
        (self.info.width, self.info.height)
    }

    fn capture(&mut self, out: &mut ScreenFrame) -> Result<(), PlatformError> {
        out.resize(self.info.width, self.info.height);
        out.rgb.fill(0);
        let out_w = self.info.width as usize;
        let out_h = self.info.height as usize;
        for tile in &mut self.tiles {
            tile.source.capture(&mut self.scratch)?;
            let tw = tile.width as usize;
            let th = tile.height as usize;
            if self.scratch.rgb.len() < tw * th * 3 {
                return Err(PlatformError::Api("采集源返回的帧长度不足".into()));
            }
            let dst_x0 = (tile.origin_x - self.info.origin_x as i64).max(0) as usize;
            let dst_y0 = (tile.origin_y - self.info.origin_y as i64).max(0) as usize;
            for row in 0..th {
                let dy = dst_y0 + row;
                if dy >= out_h {
                    break;
                }
                let src_off = row * tw * 3;
                let dst_off = (dy * out_w + dst_x0) * 3;
                out.rgb[dst_off..dst_off + tw * 3]
                    .copy_from_slice(&self.scratch.rgb[src_off..src_off + tw * 3]);
            }
        }
        Ok(())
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
    fn bgra_带行跨距按行转换并忽略填充() {
        // 2x2 画面，RowPitch=10（每行有效 8 字节 + 2 字节填充）
        let src = [
            10u8, 20, 30, 255, 40, 50, 60, 0, 0xEE, 0xEE, // 第 0 行
            70, 80, 90, 255, 100, 110, 120, 0, 0xEE, 0xEE, // 第 1 行
        ];
        let mut dst = vec![9u8; 32];
        bgra_rows_to_rgb(&src, 10, 2, 2, &mut dst).unwrap();
        assert_eq!(dst, vec![30, 20, 10, 60, 50, 40, 90, 80, 70, 120, 110, 100]);
        // 跨距小于有效行宽时拒绝
        let err = bgra_rows_to_rgb(&src, 6, 2, 2, &mut dst).unwrap_err();
        assert!(matches!(err, PlatformError::Api(_)));
        // 缓冲不足以容纳最后一行有效像素时拒绝
        let err = bgra_rows_to_rgb(&src[..17], 10, 2, 2, &mut dst).unwrap_err();
        assert!(matches!(err, PlatformError::Api(_)));
        // 带填充但尺寸恰好 1x1 时正常
        bgra_rows_to_rgb(&src[..8], 8, 1, 1, &mut dst).unwrap();
        assert_eq!(dst, vec![30, 20, 10]);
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

    struct SolidSource {
        width: u32,
        height: u32,
        rgb: [u8; 3],
    }

    impl ScreenSource for SolidSource {
        fn dimensions(&self) -> (u32, u32) {
            (self.width, self.height)
        }

        fn capture(&mut self, out: &mut ScreenFrame) -> Result<(), PlatformError> {
            out.resize(self.width, self.height);
            for px in out.rgb.chunks_exact_mut(3) {
                px.copy_from_slice(&self.rgb);
            }
            Ok(())
        }
    }

    fn display(index: u32, x: i32, y: i32) -> DisplayInfo {
        DisplayInfo {
            index,
            name: format!("D{index}"),
            width: 0,
            height: 0,
            origin_x: x,
            origin_y: y,
            primary: index == 0,
        }
    }

    #[test]
    fn 合并采集源按虚拟坐标拼接并填充空隙() {
        let tiles = vec![
            (
                display(0, 0, 0),
                Box::new(SolidSource {
                    width: 2,
                    height: 2,
                    rgb: [255, 0, 0],
                }) as Box<dyn ScreenSource>,
            ),
            (
                display(1, 2, 1),
                Box::new(SolidSource {
                    width: 1,
                    height: 1,
                    rgb: [0, 255, 0],
                }),
            ),
        ];
        let mut merged = CompositeScreenSource::new(tiles).unwrap();
        assert_eq!(merged.info().index, ALL_DISPLAYS_INDEX);
        assert_eq!(merged.dimensions(), (3, 2));
        let mut frame = ScreenFrame::default();
        merged.capture(&mut frame).unwrap();
        // 左上是主屏红色，右下是副屏绿色，其余空隙为黑色
        assert_eq!(frame.pixel(0, 0), Some([255, 0, 0]));
        assert_eq!(frame.pixel(1, 1), Some([255, 0, 0]));
        assert_eq!(frame.pixel(2, 1), Some([0, 255, 0]));
        assert_eq!(frame.pixel(2, 0), Some([0, 0, 0]));
        // 再次采集复用缓冲且结果一致
        merged.capture(&mut frame).unwrap();
        assert_eq!(frame.pixel(2, 1), Some([0, 255, 0]));
    }

    #[test]
    fn 合并采集源支持负坐标并拒绝空输入() {
        let tiles = vec![
            (
                display(0, 0, 0),
                Box::new(SolidSource {
                    width: 2,
                    height: 2,
                    rgb: [1, 2, 3],
                }) as Box<dyn ScreenSource>,
            ),
            (
                display(1, -2, 0),
                Box::new(SolidSource {
                    width: 2,
                    height: 2,
                    rgb: [4, 5, 6],
                }),
            ),
        ];
        let mut merged = CompositeScreenSource::new(tiles).unwrap();
        assert_eq!(merged.info().origin_x, -2);
        assert_eq!(merged.dimensions(), (4, 2));
        let mut frame = ScreenFrame::default();
        merged.capture(&mut frame).unwrap();
        assert_eq!(frame.pixel(0, 0), Some([4, 5, 6]));
        assert_eq!(frame.pixel(2, 0), Some([1, 2, 3]));
        assert!(CompositeScreenSource::new(Vec::new()).is_err());
        let invalid = vec![(
            display(0, 0, 0),
            Box::new(SolidSource {
                width: 0,
                height: 2,
                rgb: [0, 0, 0],
            }) as Box<dyn ScreenSource>,
        )];
        assert!(CompositeScreenSource::new(invalid).is_err());
    }
}
