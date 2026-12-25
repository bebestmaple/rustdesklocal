//! 界面主题：深色配色、中文字体加载与公共卡片/按钮样式。

use std::path::Path;
use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Frame, Margin, RichText,
    Stroke,
};

/// 界面配色（深色主题）。
pub mod colors {
    use eframe::egui::Color32;

    /// 页面背景 #0F172A
    pub const BG: Color32 = Color32::from_rgb(15, 23, 42);
    /// 卡片背景 #1E293B
    pub const PANEL: Color32 = Color32::from_rgb(30, 41, 59);
    /// 卡片内的次级背景 #334155
    pub const ELEVATED: Color32 = Color32::from_rgb(51, 65, 85);
    /// 边框
    pub const BORDER: Color32 = Color32::from_rgb(51, 65, 85);
    /// 主文字 #E2E8F0
    pub const TEXT: Color32 = Color32::from_rgb(226, 232, 240);
    /// 次要文字 #94A3B8
    pub const MUTED: Color32 = Color32::from_rgb(148, 163, 184);
    /// 主色（蓝） #3B82F6
    pub const PRIMARY: Color32 = Color32::from_rgb(59, 130, 246);
    /// 成功/在线（绿） #10B981
    pub const SUCCESS: Color32 = Color32::from_rgb(16, 185, 129);
    /// 警告（黄） #F59E0B
    pub const WARN: Color32 = Color32::from_rgb(245, 158, 11);
    /// 危险/错误（红） #EF4444
    pub const DANGER: Color32 = Color32::from_rgb(239, 68, 68);
    /// 切换控制端按钮配色（对应 Material Colors.purple）
    pub const PURPLE: Color32 = Color32::from_rgb(156, 39, 176);
    /// 远程画面画布背景
    pub const CANVAS: Color32 = Color32::from_rgb(8, 12, 22);
}

/// 系统里可能存在的 CJK 字体候选：(字体名字, 路径, TTC 索引)。
const CJK_FONT_CANDIDATES: &[(&str, &str, u32)] = &[
    ("微软雅黑", r"C:\Windows\Fonts\msyh.ttc", 0),
    ("黑体", r"C:\Windows\Fonts\simhei.ttf", 0),
    ("宋体", r"C:\Windows\Fonts\simsun.ttc", 0),
    (
        "Noto Sans CJK",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        0,
    ),
    (
        "文泉驿微米黑",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        0,
    ),
    ("PingFang", "/System/Library/Fonts/PingFang.ttc", 0),
];

/// 从候选列表中加载第一个可用的中文字体；返回（字体名，字体数据）。
pub fn load_cjk_font_from(candidates: &[(&str, &str, u32)]) -> Option<(String, Vec<u8>)> {
    for (name, path, _index) in candidates {
        if Path::new(path).is_file() {
            match std::fs::read(path) {
                Ok(bytes) if !bytes.is_empty() => return Some(((*name).to_string(), bytes)),
                Ok(_) => continue,
                Err(e) => {
                    log::warn!("读取字体 {path} 失败: {e}");
                    continue;
                }
            }
        }
    }
    None
}

/// 加载本机可用的中文字体。
pub fn load_cjk_font() -> Option<(String, Vec<u8>)> {
    load_cjk_font_from(CJK_FONT_CANDIDATES)
}

/// 把中文字体注册到 egui 字体表：插到比例字体与等宽字体的最前面，确保中文优先用雅黑/黑体渲染。
pub fn install_cjk_font(fonts: &mut FontDefinitions, name: &str, bytes: Vec<u8>) {
    // 注意：msyh.ttc 等 TTC 文件的 0 号字体即简体中文主字体，FontData::from_owned 默认 index = 0
    fonts
        .font_data
        .insert(name.to_string(), Arc::new(FontData::from_owned(bytes)));
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        let list = fonts.families.entry(family).or_default();
        if !list.iter().any(|f| f == name) {
            list.insert(0, name.to_string());
        }
    }
}

/// 应用全局主题：深色配色、中文字体、字号与控件样式。
pub fn apply(ctx: &egui::Context) {
    // 强制深色主题（不跟随系统浅色）
    ctx.set_theme(egui::ThemePreference::Dark);

    // 中文字体
    match load_cjk_font() {
        Some((name, bytes)) => {
            let mut fonts = FontDefinitions::default();
            install_cjk_font(&mut fonts, &name, bytes);
            ctx.set_fonts(fonts);
            log::info!("已加载中文字体：{name}");
        }
        None => {
            log::warn!("未找到可用的中文字体，界面中的中文可能无法正常显示");
        }
    }

    // 配色
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = colors::BG;
    visuals.window_fill = colors::PANEL;
    visuals.window_stroke = Stroke::new(1.0, colors::BORDER);
    visuals.extreme_bg_color = Color32::from_rgb(10, 16, 30);
    visuals.selection.bg_fill = colors::PRIMARY;
    visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.noninteractive.bg_fill = colors::PANEL;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, colors::TEXT);
    visuals.widgets.inactive.bg_fill = colors::ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = colors::ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, colors::BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, colors::TEXT);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(71, 85, 105);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(71, 85, 105);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, colors::PRIMARY);
    visuals.widgets.active.bg_fill = colors::PRIMARY;
    visuals.widgets.active.weak_bg_fill = colors::PRIMARY;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.override_text_color = Some(colors::TEXT);
    ctx.set_visuals(visuals);

    // 字号与圆角
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size.y = 30.0;
        for w in [
            &mut style.visuals.widgets.noninteractive,
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
            &mut style.visuals.widgets.open,
        ] {
            w.corner_radius = CornerRadius::same(8);
        }
        style.text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::new(21.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Body,
            egui::FontId::new(14.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Button,
            egui::FontId::new(14.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Small,
            egui::FontId::new(12.0, FontFamily::Proportional),
        );
        style.text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::new(14.5, FontFamily::Monospace),
        );
    });
}

/// 圆圈问号帮助图标：平时只显示一个小问号，鼠标悬停时再展示说明，避免界面堆满提示文字。
pub fn help_icon(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let color = if response.hovered() {
            colors::TEXT
        } else {
            colors::MUTED
        };
        ui.painter()
            .circle_stroke(rect.center(), 7.0, Stroke::new(1.0, color));
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "?",
            egui::FontId::proportional(11.0),
            color,
        );
    }
    response.on_hover_text(text)
}

/// 标准卡片样式：圆角深色面板 + 细边框 + 内边距。
pub fn card() -> Frame {
    Frame::NONE
        .fill(colors::PANEL)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(18))
        .stroke(Stroke::new(1.0, colors::BORDER))
}

/// 紧凑卡片样式（列表行用）。
pub fn card_tight() -> Frame {
    Frame::NONE
        .fill(colors::PANEL)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(16, 12))
        .stroke(Stroke::new(1.0, colors::BORDER))
}

/// 主按钮：蓝底白字。
pub fn primary_button(text: impl Into<String>) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.into()).color(Color32::WHITE).strong())
        .fill(colors::PRIMARY)
        .corner_radius(CornerRadius::same(8))
}

/// 危险按钮：红底白字（用于“断开连接”等）。
pub fn danger_button(text: impl Into<String>) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.into()).color(Color32::WHITE).strong())
        .fill(colors::DANGER)
        .corner_radius(CornerRadius::same(8))
}

/// 次要文字标签。
pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text.into()).color(colors::MUTED)
}

/// 把 9 位设备码格式化为 `123 456 789`，便于口述和抄写。
pub fn format_device_code(code: &str) -> String {
    if code.len() == 9 && code.bytes().all(|b| b.is_ascii_digit()) {
        format!("{} {} {}", &code[0..3], &code[3..6], &code[6..9])
    } else {
        code.to_string()
    }
}

/// 把字节数格式化为人类可读的大小（B / KiB / MiB / GiB）。
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KIB {
        format!("{bytes} B")
    } else if b < KIB * KIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < KIB * KIB * KIB {
        format!("{:.1} MiB", b / (KIB * KIB))
    } else {
        format!("{:.2} GiB", b / (KIB * KIB * KIB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 设备码分组格式化() {
        assert_eq!(format_device_code("123456789"), "123 456 789");
        assert_eq!(format_device_code("000000000"), "000 000 000");
        // 非 9 位数字原样返回
        assert_eq!(format_device_code("12345"), "12345");
        assert_eq!(format_device_code("12345678a"), "12345678a");
    }

    #[test]
    fn 字节数格式化() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536), "1.5 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GiB");
    }

    #[test]
    fn 加载候选字体时跳过不存在的路径并返回第一个可用字体() {
        let dir = std::env::temp_dir().join(format!("restdesk-font-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f1 = dir.join("a.ttf");
        let f2 = dir.join("b.ttf");
        std::fs::write(&f1, b"fake-font-bytes").unwrap();
        std::fs::write(&f2, b"other").unwrap();

        let missing = dir.join("missing.ttf");
        let candidates = vec![
            ("缺失字体", missing.to_str().unwrap(), 0u32),
            ("字体一", f1.to_str().unwrap(), 0u32),
            ("字体二", f2.to_str().unwrap(), 0u32),
        ];
        let (name, bytes) = load_cjk_font_from(&candidates).expect("应加载到第一个存在的字体");
        assert_eq!(name, "字体一");
        assert_eq!(bytes, b"fake-font-bytes");

        // 空候选或全部缺失时返回 None
        assert!(load_cjk_font_from(&[]).is_none());
        let only_missing = vec![("缺失", missing.to_str().unwrap(), 0u32)];
        assert!(load_cjk_font_from(&only_missing).is_none());

        // 空文件不算可用字体
        let empty = dir.join("empty.ttf");
        std::fs::write(&empty, b"").unwrap();
        let with_empty = vec![
            ("空文件", empty.to_str().unwrap(), 0u32),
            ("字体二", f2.to_str().unwrap(), 0u32),
        ];
        assert_eq!(load_cjk_font_from(&with_empty).unwrap().0, "字体二");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 安装中文字体后位于比例与等宽字体首位且不重复() {
        let mut fonts = FontDefinitions::default();
        install_cjk_font(&mut fonts, "测试字体", b"abc".to_vec());
        install_cjk_font(&mut fonts, "测试字体", b"abc".to_vec());
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            let list = &fonts.families[&family];
            assert_eq!(list.first().map(String::as_str), Some("测试字体"));
            assert_eq!(list.iter().filter(|f| *f == "测试字体").count(), 1);
        }
        assert!(fonts.font_data.contains_key("测试字体"));
    }

    #[test]
    fn 本机应存在可用的中文字体候选() {
        // 测试环境为 Windows，应能找到微软雅黑或其它候选中文字体
        let found = load_cjk_font();
        assert!(found.is_some(), "未找到任何候选中文字体");
        let (name, bytes) = found.unwrap();
        assert!(!name.is_empty());
        assert!(bytes.len() > 1024, "字体文件过小，可能无效");
    }
}
