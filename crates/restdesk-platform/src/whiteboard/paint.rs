//! 白板绘制逻辑（照搬 RustDesk `whiteboard/server.rs`、`windows.rs`、`win_linux.rs`）。

use std::collections::HashMap;
use std::time::{Duration, Instant};

use tiny_skia::{
    Color, FillRule, Paint, PathBuilder, Pixmap, PixmapMut, Point, Rect, Stroke, Transform,
};
use ttf_parser::Face;

const RIPPLE_DURATION: Duration = Duration::from_millis(500);
type RippleFloat = f32;

/// 主控端光标（对应 RustDesk `whiteboard::Cursor`）。
#[derive(Debug, Clone, PartialEq)]
pub struct WhiteboardCursor {
    pub x: f32,
    pub y: f32,
    pub argb: u32,
    pub btns: i32,
    pub text: String,
}

/// 白板事件（对应 RustDesk `CustomEvent`）。
#[derive(Debug, Clone, PartialEq)]
pub enum WhiteboardEvent {
    Cursor(WhiteboardCursor),
    Clear,
    Exit,
}

/// ARGB -> RGBA（对应 RustDesk `whiteboard::server::argb_to_rgba`）。
#[inline]
pub fn argb_to_rgba(argb: u32) -> (u8, u8, u8, u8) {
    (
        (argb >> 16 & 0xFF) as u8,
        (argb >> 8 & 0xFF) as u8,
        (argb & 0xFF) as u8,
        (argb >> 24 & 0xFF) as u8,
    )
}

/// 点击涟漪（对应 RustDesk `whiteboard::server::Ripple`）。
pub(super) struct Ripple {
    pub x: RippleFloat,
    pub y: RippleFloat,
    pub start_time: Instant,
}

impl Ripple {
    #[inline]
    pub fn retain_active(ripples: &mut Vec<Ripple>) {
        ripples.retain(|r| r.start_time.elapsed() < RIPPLE_DURATION);
    }

    pub fn get_radius_alpha(&self) -> (RippleFloat, RippleFloat) {
        let elapsed = self.start_time.elapsed();
        let progress = (elapsed.as_secs_f32() / RIPPLE_DURATION.as_secs_f32()).min(1.0);
        let radius = 45.0 * progress;
        let alpha = 1.0 - progress;
        (radius, alpha)
    }
}

/// A helper struct to bridge `ttf-parser` and `tiny-skia`（照搬 RustDesk `win_linux.rs`）。
struct PathBuilderWrapper<'a> {
    path_builder: &'a mut PathBuilder,
    transform: Transform,
}

impl ttf_parser::OutlineBuilder for PathBuilderWrapper<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let mut pt = Point::from_xy(x, y);
        self.transform.map_point(&mut pt);
        self.path_builder.move_to(pt.x, pt.y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let mut pt = Point::from_xy(x, y);
        self.transform.map_point(&mut pt);
        self.path_builder.line_to(pt.x, pt.y);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let mut pt1 = Point::from_xy(x1, y1);
        self.transform.map_point(&mut pt1);
        let mut pt = Point::from_xy(x, y);
        self.transform.map_point(&mut pt);
        self.path_builder.quad_to(pt1.x, pt1.y, pt.x, pt.y);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let mut pt1 = Point::from_xy(x1, y1);
        self.transform.map_point(&mut pt1);
        let mut pt2 = Point::from_xy(x2, y2);
        self.transform.map_point(&mut pt2);
        let mut pt = Point::from_xy(x, y);
        self.transform.map_point(&mut pt);
        self.path_builder
            .cubic_to(pt1.x, pt1.y, pt2.x, pt2.y, pt.x, pt.y);
    }

    fn close(&mut self) {
        self.path_builder.close();
    }
}

/// Draws a string of text with the white background rectangle onto the pixmap.
/// 照搬 RustDesk `whiteboard/win_linux.rs`。
fn draw_text(
    pixmap: &mut PixmapMut,
    face: &Face,
    text: &str,
    x: f32,
    y: f32,
    paint: &Paint,
    font_size: f32,
) {
    let units_per_em = face.units_per_em() as f32;
    let scale = font_size / units_per_em;

    // --- 1. Calculate text dimensions for the background ---
    let mut total_width = 0.0;
    for ch in text.chars() {
        let glyph_id = face.glyph_index(ch).unwrap_or_default();
        if let Some(h_advance) = face.glyph_hor_advance(glyph_id) {
            total_width += h_advance as f32 * scale;
        }
    }

    // Use font metrics for a consistent background height.
    let font_height = (face.ascender() - face.descender()) as f32 * scale;
    let ascent = face.ascender() as f32 * scale;
    // Add some padding around the text
    let padding = 3.0;

    let mut bg_filled = false;
    // --- 2. Draw the white background rectangle ---
    if let Some(bg_rect) = Rect::from_xywh(
        x - padding,
        y - ascent - padding,
        total_width + 2.0 * padding,
        font_height + 2.0 * padding,
    ) {
        // Corner radius
        let radius = 5.0;
        let path = {
            let mut pb = PathBuilder::new();
            let r_x = bg_rect.x();
            let r_y = bg_rect.y();
            let r_w = bg_rect.width();
            let r_h = bg_rect.height();
            pb.move_to(r_x + radius, r_y);
            pb.line_to(r_x + r_w - radius, r_y);
            pb.quad_to(r_x + r_w, r_y, r_x + r_w, r_y + radius);
            pb.line_to(r_x + r_w, r_y + r_h - radius);
            pb.quad_to(r_x + r_w, r_y + r_h, r_x + r_w - radius, r_y + r_h);
            pb.line_to(r_x + radius, r_y + r_h);
            pb.quad_to(r_x, r_y + r_h, r_x, r_y + r_h - radius);
            pb.line_to(r_x, r_y + radius);
            pb.quad_to(r_x, r_y, r_x + radius, r_y);
            pb.close();
            pb.finish()
        };

        if let Some(path) = path {
            let mut bg_paint = Paint::default();
            bg_paint.set_color_rgba8(255, 255, 255, 255);
            bg_paint.anti_alias = true;
            pixmap.fill_path(
                &path,
                &bg_paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
            bg_filled = true;
        }
    }

    // --- 3. Draw the text ---
    let transform = Transform::from_translate(x, y).pre_scale(scale, -scale);
    let mut path_builder = PathBuilder::new();
    let mut current_x = 0.0;

    for ch in text.chars() {
        let glyph_id = face.glyph_index(ch).unwrap_or_default();

        let mut builder = PathBuilderWrapper {
            path_builder: &mut path_builder,
            transform: transform.post_translate(current_x, 0.0),
        };

        face.outline_glyph(glyph_id, &mut builder);

        if let Some(h_advance) = face.glyph_hor_advance(glyph_id) {
            current_x += h_advance as f32 * scale;
        }
    }

    if let Some(path) = path_builder.finish() {
        if bg_filled {
            let mut text_paint = Paint::default();
            text_paint.set_color_rgba8(0, 0, 0, 255);
            text_paint.anti_alias = true;
            pixmap.fill_path(
                &path,
                &text_paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        } else {
            pixmap.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
        }
    }
}

/// 查找并解析系统字体（照搬 RustDesk `whiteboard/win_linux.rs::create_font_face`）。
pub(super) fn create_font_face() -> Result<Face<'static>, String> {
    let mut font_db = fontdb::Database::new();
    font_db.load_system_fonts();
    let query = fontdb::Query {
        families: &[fontdb::Family::Monospace, fontdb::Family::SansSerif],
        ..fontdb::Query::default()
    };
    let Some(font_id) = font_db.query(&query) else {
        return Err("未找到等宽或无语义衬线字体".to_string());
    };
    let Some((font_source, face_index)) = font_db.face_source(font_id) else {
        return Err("字体缺少可用字形数据".to_string());
    };
    // Load the font data into a static slice to satisfy `ttf-parser`'s lifetime requirements.
    // We use `Box::leak` to leak the memory, which is acceptable here since the font data
    // is needed for the entire lifetime of the application.
    let font_data: &'static [u8] = Box::leak(match font_source {
        fontdb::Source::File(path) => std::fs::read(path)
            .map_err(|e| format!("读取字体文件失败: {e}"))?
            .into_boxed_slice(),
        fontdb::Source::Binary(data) => data.as_ref().as_ref().to_vec().into_boxed_slice(),
        fontdb::Source::SharedFile(path, _) => std::fs::read(path)
            .map_err(|e| format!("读取字体文件失败: {e}"))?
            .into_boxed_slice(),
    });
    Face::parse(font_data, face_index).map_err(|e| format!("解析字体失败: {e}"))
}

/// 白板画布状态：保存当前主控端光标与点击涟漪，将事件绘制为透明覆盖层图像。
pub struct WhiteboardPainter {
    face: Option<Face<'static>>,
    ripples: Vec<Ripple>,
    last_cursors: HashMap<String, WhiteboardCursor>,
    origin_x: i32,
    origin_y: i32,
}

impl WhiteboardPainter {
    /// 创建画布状态并加载系统字体；`origin_x/origin_y` 为覆盖层左上角在虚拟桌面中的坐标。
    pub fn new(origin_x: i32, origin_y: i32) -> Self {
        let face = match create_font_face() {
            Ok(face) => Some(face),
            Err(err) => {
                log::error!("创建白板字体失败: {err}");
                None
            }
        };
        Self::with_face(origin_x, origin_y, face)
    }

    pub(crate) fn with_face(origin_x: i32, origin_y: i32, face: Option<Face<'static>>) -> Self {
        Self {
            face,
            ripples: Vec::new(),
            last_cursors: HashMap::new(),
            origin_x,
            origin_y,
        }
    }

    /// 应用一个白板事件（对应 RustDesk `windows.rs` 的 `UserEvent` 处理）。
    pub fn apply(&mut self, key: &str, event: &WhiteboardEvent) {
        match event {
            WhiteboardEvent::Cursor(cursor) => {
                if cursor.btns != 0 {
                    self.ripples.push(Ripple {
                        x: cursor.x - self.origin_x as f32,
                        y: cursor.y - self.origin_y as f32,
                        start_time: Instant::now(),
                    });
                }
                self.last_cursors.insert(key.to_string(), cursor.clone());
            }
            WhiteboardEvent::Clear => {
                self.last_cursors.clear();
                self.ripples.clear();
            }
            WhiteboardEvent::Exit => {}
        }
    }

    /// 是否仍有需要重绘的内容（点击涟漪动画未结束）。
    pub fn has_active_animations(&self) -> bool {
        !self.ripples.is_empty()
    }

    /// 将当前光标、涟漪与文字绘制到透明画布（照搬 RustDesk `whiteboard/windows.rs` 绘制段）。
    pub fn paint(&mut self, pixmap: &mut Pixmap) {
        let pixmap = &mut pixmap.as_mut();
        pixmap.fill(Color::TRANSPARENT);

        Ripple::retain_active(&mut self.ripples);
        for ripple in &self.ripples {
            let (radius, alpha) = ripple.get_radius_alpha();

            let mut ripple_paint = Paint::default();
            // Note: The real color is bgra here.
            ripple_paint.set_color_rgba8(64, 64, 255, (alpha * 128.0) as u8);
            ripple_paint.anti_alias = true;

            let mut ripple_pb = PathBuilder::new();
            ripple_pb.push_circle(ripple.x, ripple.y, radius);
            if let Some(path) = ripple_pb.finish() {
                pixmap.fill_path(
                    &path,
                    &ripple_paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }
        }

        let origin_x = self.origin_x as f32;
        let origin_y = self.origin_y as f32;
        for cursor in self.last_cursors.values() {
            let (x, y) = (cursor.x - origin_x, cursor.y - origin_y);
            let size = 1.5f32;

            let mut pb = PathBuilder::new();
            pb.move_to(x, y);
            pb.line_to(x, y + 16.0 * size);
            pb.line_to(x + 4.0 * size, y + 13.0 * size);
            pb.line_to(x + 7.0 * size, y + 20.0 * size);
            pb.line_to(x + 9.0 * size, y + 19.0 * size);
            pb.line_to(x + 6.0 * size, y + 12.0 * size);
            pb.line_to(x + 11.0 * size, y + 12.0 * size);
            pb.close();

            if let Some(path) = pb.finish() {
                let rgba = argb_to_rgba(cursor.argb);
                let mut arrow_paint = Paint::default();
                // Note: The real color is bgra here.
                arrow_paint.set_color_rgba8(rgba.2, rgba.1, rgba.0, rgba.3);
                arrow_paint.anti_alias = true;
                pixmap.fill_path(
                    &path,
                    &arrow_paint,
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );

                let mut black_paint = Paint::default();
                black_paint.set_color_rgba8(0, 0, 0, 255);
                black_paint.anti_alias = true;
                let mut stroke = Stroke::default();
                stroke.width = 1.0f32;
                pixmap.stroke_path(&path, &black_paint, &stroke, Transform::identity(), None);

                if let Some(face) = self.face.as_ref() {
                    draw_text(
                        pixmap,
                        face,
                        &cursor.text,
                        x + 24.0 * size,
                        y + 24.0 * size,
                        &arrow_paint,
                        14.0f32,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::Pixmap;

    #[test]
    fn 颜色解包与涟漪参数符合_rustdesk() {
        assert_eq!(argb_to_rgba(0x80112233), (0x11, 0x22, 0x33, 0x80));
        let ripple = Ripple {
            x: 10.0,
            y: 20.0,
            start_time: Instant::now(),
        };
        let (radius, alpha) = ripple.get_radius_alpha();
        assert!(radius >= 0.0 && radius <= 45.0);
        assert!(alpha >= 0.0 && alpha <= 1.0);
    }

    #[test]
    fn 光标事件绘制非透明像素且清空后消失() {
        let mut painter = WhiteboardPainter::with_face(100, 50, None);
        let mut pixmap = Pixmap::new(200, 200).unwrap();
        painter.apply(
            "conn",
            &WhiteboardEvent::Cursor(WhiteboardCursor {
                x: 130.0,
                y: 80.0,
                argb: 0xffff0000,
                btns: 0,
                text: String::new(),
            }),
        );
        painter.paint(&mut pixmap);
        assert!(pixmap.data().chunks_exact(4).any(|px| px[3] > 0));
        // 覆盖层内坐标 = 绝对坐标 - 覆盖层起点 (30, 30)
        let idx = (32 * 200 + 32) * 4;
        assert!(pixmap.data()[idx + 3] > 0);

        painter.apply("conn", &WhiteboardEvent::Clear);
        painter.paint(&mut pixmap);
        assert!(pixmap.data().iter().all(|&b| b == 0));
    }

    #[test]
    fn 点击事件产生正在衰减的涟漪() {
        let mut painter = WhiteboardPainter::with_face(0, 0, None);
        painter.apply(
            "conn",
            &WhiteboardEvent::Cursor(WhiteboardCursor {
                x: 50.0,
                y: 50.0,
                argb: 0xff00ff00,
                btns: 1,
                text: String::new(),
            }),
        );
        assert!(painter.has_active_animations());
    }
}
