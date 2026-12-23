//! 剪贴板文本读写抽象。

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

/// 剪贴板访问抽象。
pub trait ClipboardAccess: Send {
    /// 读取剪贴板中的文本（纯文本），没有文本时返回 `None`。
    fn get_text(&mut self) -> Option<String>;
    /// 将文本写入剪贴板，成功返回 `true`。
    fn set_text(&mut self, text: &str) -> bool;
    /// 剪贴板序列号：内容每变化一次系统会使其递增，可用于轮询检测变化。
    fn sequence_number(&self) -> u32;
}

/// 内存剪贴板（测试替身，不触碰系统剪贴板）。
#[derive(Debug, Default)]
pub struct MemoryClipboard {
    text: Mutex<String>,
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
}