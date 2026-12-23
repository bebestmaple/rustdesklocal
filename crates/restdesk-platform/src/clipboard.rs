//! 剪贴板读写抽象：支持文本（`CF_UNICODETEXT`）、文件列表（`CF_HDROP`）与图片（PNG）。

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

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
    /// 剪贴板序列号：内容每变化一次系统会使其递增，可用于轮询检测变化。
    fn sequence_number(&self) -> u32;
}

/// 内存剪贴板（测试替身，不触碰系统剪贴板）。
#[derive(Debug, Default)]
pub struct MemoryClipboard {
    text: Mutex<String>,
    files: Mutex<Vec<PathBuf>>,
    image: Mutex<Option<Vec<u8>>>,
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
        // 写入文本会清空文件列表与图片
        self.files.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.image.lock().unwrap_or_else(|e| e.into_inner()) = None;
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
        // 写入文件列表会清空文本与图片
        self.text.lock().unwrap_or_else(|e| e.into_inner()).clear();
        *self.image.lock().unwrap_or_else(|e| e.into_inner()) = None;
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
        self.seq.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn sequence_number(&self) -> u32 {
        self.seq.load(Ordering::Relaxed)
    }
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
}
