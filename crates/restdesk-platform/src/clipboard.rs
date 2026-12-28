//! 剪贴板读写抽象：支持文本（`CF_UNICODETEXT`）、富文本（HTML/RTF）、文件列表（`CF_HDROP`）与图片（PNG）。

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

/// 过滤空字符串选项（多格式剪贴板参数整理）。
fn non_empty_str(v: Option<&str>) -> Option<&str> {
    v.filter(|s| !s.is_empty())
}

/// 剪贴板访问抽象。
///
/// 剪贴板中同一时刻承载一种主要内容：文本、文件列表或图片。
/// 写入任意一种都会清空其余两种。
pub trait ClipboardAccess: Send {
    /// 读取剪贴板中的文本（纯文本），没有文本时返回 `None`。
    fn get_text(&mut self) -> Option<String>;
    /// 将文本写入剪贴板，成功返回 `true`。
    fn set_text(&mut self, text: &str) -> bool;
    /// 读取剪贴板中的文件列表（`CF_HDROP`），没有文件时返回空列表。
    fn get_files(&mut self) -> Vec<PathBuf> {
        Vec::new()
    }
    /// 将文件列表写入剪贴板（`CF_HDROP`），成功返回 `true`。
    fn set_files(&mut self, _paths: &[PathBuf]) -> bool {
        false
    }
    /// 读取剪贴板中的图片（PNG 字节），没有图片时返回 `None`。
    fn get_image_png(&mut self) -> Option<Vec<u8>> {
        None
    }
    /// 将 PNG 图片写入剪贴板，成功返回 `true`。
    fn set_image_png(&mut self, _png: &[u8]) -> bool {
        false
    }
    /// 读取剪贴板中的 HTML 片段（已去除 `CF_HTML` 头），没有时返回 `None`。
    fn get_html(&mut self) -> Option<String> {
        None
    }
    /// 读取剪贴板中的 RTF 文本，没有时返回 `None`。
    fn get_rtf(&mut self) -> Option<String> {
        None
    }
    /// 一次性写入富文本剪贴板（HTML / RTF / 纯文本回退），三者均可选；成功返回 `true`。
    ///
    /// 合并为单次写入是为了让 Windows 剪贴板中同时保留 `HTML Format`、`Rich Text Format`
    /// 与 `CF_UNICODETEXT`，不同应用可按自己支持的格式粘贴。
    fn set_rich(&mut self, _html: Option<&str>, _rtf: Option<&str>, _text: Option<&str>) -> bool {
        false
    }
    /// 一次性写入扩展富文本剪贴板：在 HTML/RTF/纯文本之外还包含 SVG 与 Excel `XML Spreadsheet`。
    fn set_rich_ext(
        &mut self,
        html: Option<&str>,
        rtf: Option<&str>,
        text: Option<&str>,
        _svg: Option<&str>,
        _excel_xml: Option<&str>,
    ) -> bool {
        if html.is_none() && rtf.is_none() && text.is_none() {
            return false;
        }
        self.set_rich(html, rtf, text)
    }
    /// 一次性写入多格式剪贴板：同时保留文本、HTML、RTF、SVG、Excel XML 与 PNG 图片。
    ///
    /// 对应 RustDesk `MultiClipboards` 的落地语义：同一份剪贴板内容携带的全部格式
    /// 在系统剪贴板中同时可用，应用可按自身支持的格式粘贴。全部为空时返回 `false`。
    fn set_multi(
        &mut self,
        text: Option<&str>,
        html: Option<&str>,
        rtf: Option<&str>,
        svg: Option<&str>,
        excel_xml: Option<&str>,
        image_png: Option<&[u8]>,
    ) -> bool {
        let (text, html, rtf, svg, excel_xml) = (
            non_empty_str(text),
            non_empty_str(html),
            non_empty_str(rtf),
            non_empty_str(svg),
            non_empty_str(excel_xml),
        );
        let png = image_png.filter(|p| !p.is_empty());
        let has_rich = html.is_some()
            || rtf.is_some()
            || text.is_some()
            || svg.is_some()
            || excel_xml.is_some();
        if !has_rich && png.is_none() {
            return false;
        }
        if !has_rich {
            return self.set_image_png(png.unwrap_or_default());
        }
        let rich_ok = if svg.is_some() || excel_xml.is_some() {
            self.set_rich_ext(html, rtf, text, svg, excel_xml)
        } else {
            self.set_rich(html, rtf, text)
        };
        if !rich_ok {
            return false;
        }
        // 通用降级路径：平台不支持原子多格式写入时，保留图片优先于仅保留文字
        if let Some(png) = png {
            let _ = self.set_image_png(png);
        }
        true
    }
    /// 读取剪贴板中的 SVG 矢量图文本，没有时返回 `None`。
    fn get_svg(&mut self) -> Option<String> {
        None
    }
    /// 将 SVG 文本作为图片写入剪贴板，成功返回 `true`。
    fn set_image_svg(&mut self, _svg: &str) -> bool {
        false
    }
    /// 读取剪贴板中的 Excel `XML Spreadsheet` 数据，没有时返回 `None`。
    fn get_excel_xml(&mut self) -> Option<String> {
        None
    }
    /// 剪贴板序列号：内容每变化一次系统会使其递增，可用于轮询检测变化。
    fn sequence_number(&self) -> u32;
}

/// 内存剪贴板（测试替身，不触碰系统剪贴板）。
#[derive(Debug, Default)]
pub struct MemoryClipboard {
    text: Mutex<String>,
    files: Mutex<Vec<PathBuf>>,
    image: Mutex<Option<Vec<u8>>>,
    html: Mutex<Option<String>>,
    rtf: Mutex<Option<String>>,
    svg: Mutex<Option<String>>,
    excel_xml: Mutex<Option<String>>,
    seq: AtomicU32,
}

impl MemoryClipboard {
    /// 创建空的内存剪贴板。
    pub fn new() -> Self {
        Self::default()
    }
}

impl ClipboardAccess for MemoryClipboard {
    fn get_text(&mut self) -> Option<String> {
        let t = self.text.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if t.is_empty() { None } else { Some(t) }
    }

    fn set_text(&mut self, text: &str) -> bool {
        *self.text.lock().unwrap_or_else(|e| e.into_inner()) = text.to_string();
        // 写入文本会清空文件列表、图片与富文本
        self.files.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.image.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.html.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.rtf.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.svg.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.excel_xml.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.seq.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn get_files(&mut self) -> Vec<PathBuf> {
        self.files.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_files(&mut self, paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        *self.files.lock().unwrap_or_else(|e| e.into_inner()) = paths.to_vec();
        // 写入文件列表会清空文本、图片与富文本
        self.text.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.image.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.html.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.rtf.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.svg.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.excel_xml.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.seq.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn get_image_png(&mut self) -> Option<Vec<u8>> {
        self.image.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_image_png(&mut self, png: &[u8]) -> bool {
        if png.is_empty() {
            return false;
        }
        *self.image.lock().unwrap_or_else(|e| e.into_inner()) = Some(png.to_vec());
        self.text.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.files.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.html.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.rtf.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.svg.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.excel_xml.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.seq.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn get_html(&mut self) -> Option<String> {
        self.html.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn get_rtf(&mut self) -> Option<String> {
        self.rtf.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_rich(&mut self, html: Option<&str>, rtf: Option<&str>, text: Option<&str>) -> bool {
        self.set_rich_ext(html, rtf, text, None, None)
    }

    fn set_rich_ext(
        &mut self,
        html: Option<&str>,
        rtf: Option<&str>,
        text: Option<&str>,
        svg: Option<&str>,
        excel_xml: Option<&str>,
    ) -> bool {
        let html = html.filter(|s| !s.is_empty());
        let rtf = rtf.filter(|s| !s.is_empty());
        let text = text.filter(|s| !s.is_empty());
        let svg = svg.filter(|s| !s.is_empty());
        let excel_xml = excel_xml.filter(|s| !s.is_empty());
        if html.is_none() && rtf.is_none() && text.is_none() && svg.is_none() && excel_xml.is_none()
        {
            return false;
        }
        *self.html.lock().unwrap_or_else(|e| e.into_inner()) = html.map(str::to_string);
        *self.rtf.lock().unwrap_or_else(|e| e.into_inner()) = rtf.map(str::to_string);
        *self.text.lock().unwrap_or_else(|e| e.into_inner()) =
            text.map(str::to_string).unwrap_or_default();
        *self.svg.lock().unwrap_or_else(|e| e.into_inner()) = svg.map(str::to_string);
        *self.excel_xml.lock().unwrap_or_else(|e| e.into_inner()) = excel_xml.map(str::to_string);
        // 富文本 / 图片 / 文件列表互斥
        self.files.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.image.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.seq.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn set_multi(
        &mut self,
        text: Option<&str>,
        html: Option<&str>,
        rtf: Option<&str>,
        svg: Option<&str>,
        excel_xml: Option<&str>,
        image_png: Option<&[u8]>,
    ) -> bool {
        let html = non_empty_str(html);
        let rtf = non_empty_str(rtf);
        let text = non_empty_str(text);
        let svg = non_empty_str(svg);
        let excel_xml = non_empty_str(excel_xml);
        let png = image_png.filter(|p| !p.is_empty());
        if html.is_none()
            && rtf.is_none()
            && text.is_none()
            && svg.is_none()
            && excel_xml.is_none()
            && png.is_none()
        {
            return false;
        }
        *self.html.lock().unwrap_or_else(|e| e.into_inner()) = html.map(str::to_string);
        *self.rtf.lock().unwrap_or_else(|e| e.into_inner()) = rtf.map(str::to_string);
        *self.text.lock().unwrap_or_else(|e| e.into_inner()) =
            text.map(str::to_string).unwrap_or_default();
        *self.svg.lock().unwrap_or_else(|e| e.into_inner()) = svg.map(str::to_string);
        *self.excel_xml.lock().unwrap_or_else(|e| e.into_inner()) = excel_xml.map(str::to_string);
        *self.image.lock().unwrap_or_else(|e| e.into_inner()) = png.map(|p| p.to_vec());
        // 多格式写入后文件列表仍互斥清空，其余格式同时可用
        self.files.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.seq.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn get_svg(&mut self) -> Option<String> {
        self.svg.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_image_svg(&mut self, svg: &str) -> bool {
        if svg.is_empty() {
            return false;
        }
        *self.svg.lock().unwrap_or_else(|e| e.into_inner()) = Some(svg.to_string());
        self.text.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.files.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.image.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.html.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.rtf.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.excel_xml.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.seq.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn get_excel_xml(&mut self) -> Option<String> {
        self.excel_xml
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn sequence_number(&self) -> u32 {
        self.seq.load(Ordering::Relaxed)
    }
}

/// 将原始 RGBA 像素编码为 PNG（用于接收 MultiClipboards 中的 `ImageRgba` 条目）。
#[cfg(windows)]
pub fn rgba_to_png(rgba: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return None;
    }
    let img = image::RgbaImage::from_raw(width, height, rgba.to_vec())?;
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

/// 非 Windows 平台暂不提供 RGBA 转 PNG（当前项目仅支持 Windows）。
#[cfg(not(windows))]
pub fn rgba_to_png(_rgba: &[u8], _width: u32, _height: u32) -> Option<Vec<u8>> {
    None
}

/// 创建当前平台的剪贴板访问器。
pub fn create_clipboard() -> Box<dyn ClipboardAccess> {
    #[cfg(windows)]
    {
        Box::new(crate::windows::WindowsClipboard::new())
    }
    #[cfg(not(windows))]
    {
        Box::new(MemoryClipboard::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 内存剪贴板读写与序列号() {
        let mut cb = MemoryClipboard::new();
        assert_eq!(cb.get_text(), None);
        assert_eq!(cb.sequence_number(), 0);

        assert!(cb.set_text("你好"));
        assert_eq!(cb.get_text().as_deref(), Some("你好"));
        assert_eq!(cb.sequence_number(), 1);

        // 相同内容再写一次序列号仍递增（与系统剪贴板行为一致）
        assert!(cb.set_text("你好"));
        assert_eq!(cb.sequence_number(), 2);

        assert!(cb.set_text(""));
        assert_eq!(cb.get_text(), None);
    }

    #[test]
    fn 内存剪贴板文件列表与文本互斥() {
        let mut cb = MemoryClipboard::new();
        let files = vec![
            PathBuf::from(r"C:\tmp\a.txt"),
            PathBuf::from(r"C:\tmp\b c.pdf"),
        ];

        // 空列表写入应失败且不改变序列号
        assert!(!cb.set_files(&[]));
        assert_eq!(cb.sequence_number(), 0);

        assert!(cb.set_files(&files));
        assert_eq!(cb.get_files(), files);
        assert_eq!(cb.get_text(), None, "文件列表存在时不应读到文本");
        assert_eq!(cb.sequence_number(), 1);

        // 写入文本清空文件列表
        assert!(cb.set_text("hi"));
        assert!(cb.get_files().is_empty());
        assert_eq!(cb.get_text().as_deref(), Some("hi"));
        assert_eq!(cb.sequence_number(), 2);

        // 再次写入文件列表清空文本
        assert!(cb.set_files(&files));
        assert_eq!(cb.get_text(), None);
        assert_eq!(cb.get_files(), files);
        assert_eq!(cb.sequence_number(), 3);
    }

    #[test]
    fn 默认剪贴板实现不提供文件能力() {
        struct TextOnly;
        impl ClipboardAccess for TextOnly {
            fn get_text(&mut self) -> Option<String> {
                None
            }
            fn set_text(&mut self, _text: &str) -> bool {
                false
            }
            fn sequence_number(&self) -> u32 {
                0
            }
        }
        let mut cb = TextOnly;
        assert!(cb.get_files().is_empty());
        assert!(!cb.set_files(&[PathBuf::from("x")]));
        assert!(cb.get_image_png().is_none());
        assert!(!cb.set_image_png(&[1, 2, 3]));
    }

    #[test]
    fn 内存剪贴板图片与文本文件互斥() {
        let mut cb = MemoryClipboard::new();
        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
        assert!(!cb.set_image_png(&[]));
        assert_eq!(cb.sequence_number(), 0);
        assert!(cb.set_image_png(&png));
        assert_eq!(cb.get_image_png(), Some(png.clone()));
        assert_eq!(cb.get_text(), None);
        assert!(cb.get_files().is_empty());
        assert_eq!(cb.sequence_number(), 1);
        // 写入文本清空图片
        assert!(cb.set_text("hello"));
        assert!(cb.get_image_png().is_none());
        assert_eq!(cb.get_text().as_deref(), Some("hello"));
        // 写入图片清空文本
        assert!(cb.set_image_png(&png));
        assert_eq!(cb.get_text(), None);
        // 写入文件列表清空图片
        assert!(cb.set_files(&[PathBuf::from("a.txt")]));
        assert!(cb.get_image_png().is_none());
    }

    #[test]
    fn 内存剪贴板富文本同时保留格式与纯文本回退() {
        let mut cb = MemoryClipboard::new();
        assert!(cb.get_html().is_none());
        assert!(cb.get_rtf().is_none());
        assert!(!cb.set_rich(None, None, None), "全空不得写入");
        assert!(!cb.set_rich(Some(""), None, Some("")), "空字符串不得写入");
        assert_eq!(cb.sequence_number(), 0);

        assert!(cb.set_rich(Some("<b>粗体</b>"), Some(r"{\rtf1\b 粗体}"), Some("粗体")));
        assert_eq!(cb.get_html().as_deref(), Some("<b>粗体</b>"));
        assert_eq!(cb.get_rtf().as_deref(), Some(r"{\rtf1\b 粗体}"));
        assert_eq!(cb.get_text().as_deref(), Some("粗体"));
        assert_eq!(cb.sequence_number(), 1);

        // 写入富文本清空文件列表与图片
        assert!(cb.set_image_png(&[1, 2, 3]));
        assert!(cb.set_rich(Some("<i>x</i>"), None, None));
        assert!(cb.get_image_png().is_none());
        assert!(cb.get_rtf().is_none());
        assert_eq!(cb.get_html().as_deref(), Some("<i>x</i>"));
        // 写入普通文本清空富文本
        assert!(cb.set_text("plain"));
        assert!(cb.get_html().is_none());
        assert!(cb.get_rtf().is_none());
        assert_eq!(cb.get_text().as_deref(), Some("plain"));
        // 写入图片清空富文本
        assert!(cb.set_rich(Some("<u>u</u>"), None, None));
        assert!(cb.set_image_png(&[9]));
        assert!(cb.get_html().is_none());
        // 写入文件清空富文本
        assert!(cb.set_rich(None, Some(r"{\rtf1 x}"), None));
        assert!(cb.set_files(&[PathBuf::from("b.txt")]));
        assert!(cb.get_rtf().is_none());
    }

    #[test]
    fn 内存剪贴板扩展支持svg与excel_xml() {
        let mut cb = MemoryClipboard::new();
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="2" height="2"/></svg>"#;
        let xml = r#"<?xml version="1.0"?><Workbook><Worksheet/></Workbook>"#;
        assert!(cb.set_rich_ext(Some("<b>x</b>"), None, Some("x"), Some(svg), Some(xml)));
        assert_eq!(cb.get_svg().as_deref(), Some(svg));
        assert_eq!(cb.get_excel_xml().as_deref(), Some(xml));
        assert_eq!(cb.get_html().as_deref(), Some("<b>x</b>"));

        // 仅 SVG 也可作为富文本写入；写入普通图片 SVG 会清空 HTML/Excel
        assert!(!cb.set_image_svg(""));
        assert!(cb.set_image_svg("<svg/>"));
        assert_eq!(cb.get_svg().as_deref(), Some("<svg/>"));
        assert!(cb.get_html().is_none());
        assert!(cb.get_excel_xml().is_none());

        // 写入纯文本清空 SVG 与 Excel XML
        assert!(cb.set_rich_ext(
            None,
            None,
            Some("plain"),
            Some("<svg/>"),
            Some("<Workbook/>")
        ));
        assert!(cb.set_text("plain"));
        assert!(cb.get_svg().is_none());
        assert!(cb.get_excel_xml().is_none());
    }

    #[test]
    fn 内存剪贴板一次写入多格式且格式间不互相清空() {
        let mut cb = MemoryClipboard::new();
        assert!(cb.set_files(&[PathBuf::from("old.txt")]));
        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
        assert!(
            !cb.set_multi(None, None, None, None, None, None),
            "全空不得写入"
        );
        assert_eq!(cb.sequence_number(), 1);

        assert!(cb.set_multi(
            Some("纯文本"),
            Some("<b>HTML</b>"),
            Some(r"{\rtf1 RTF}"),
            Some("<svg/>"),
            Some("<Workbook/>"),
            Some(&png),
        ));
        assert_eq!(cb.get_text().as_deref(), Some("纯文本"));
        assert_eq!(cb.get_html().as_deref(), Some("<b>HTML</b>"));
        assert_eq!(cb.get_rtf().as_deref(), Some(r"{\rtf1 RTF}"));
        assert_eq!(cb.get_svg().as_deref(), Some("<svg/>"));
        assert_eq!(cb.get_excel_xml().as_deref(), Some("<Workbook/>"));
        assert_eq!(cb.get_image_png(), Some(png.clone()));
        assert!(cb.get_files().is_empty(), "一次写入多格式应清空旧文件列表");
        assert_eq!(cb.sequence_number(), 2);

        // 仅更新部分格式时其余格式保持为空，不残留上一次内容
        assert!(cb.set_multi(Some("只剩文本"), None, None, None, None, None));
        assert_eq!(cb.get_text().as_deref(), Some("只剩文本"));
        assert!(cb.get_html().is_none());
        assert!(cb.get_rtf().is_none());
        assert!(cb.get_svg().is_none());
        assert!(cb.get_excel_xml().is_none());
        assert!(cb.get_image_png().is_none());
    }
}
