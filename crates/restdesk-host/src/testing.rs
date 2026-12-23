//! 测试替身后端：合成屏幕 + 记录型输入 + 内存剪贴板。
//!
//! 供 host / client 的集成测试与程序自检使用，不触碰真实屏幕、鼠标和系统剪贴板。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use restdesk_platform::clipboard::{ClipboardAccess, MemoryClipboard};
use restdesk_platform::input::{InputSink, RecordingInputSink};
use restdesk_platform::screen::{ScreenSource, SyntheticScreenSource};
use restdesk_platform::PlatformError;
use restdesk_protocol::InputEvent;

use crate::service::HostBackend;

/// 测试替身后端（可克隆，内部共享状态）。
#[derive(Clone)]
pub struct TestBackend {
    width: u32,
    height: u32,
    input: RecordingInputSink,
    clipboard: Arc<Mutex<MemoryClipboard>>,
    screen_created: Arc<AtomicUsize>,
}

impl TestBackend {
    /// 创建指定屏幕尺寸的测试后端。
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            input: RecordingInputSink::new(),
            clipboard: Arc::new(Mutex::new(MemoryClipboard::new())),
            screen_created: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 输入记录器（可读取被控端执行过的输入事件）。
    pub fn input(&self) -> &RecordingInputSink {
        &self.input
    }

    /// 已记录的输入事件快照。
    pub fn input_events(&self) -> Vec<InputEvent> {
        self.input.snapshot()
    }

    /// 共享的内存剪贴板（测试可预置/读取内容）。
    pub fn clipboard(&self) -> Arc<Mutex<MemoryClipboard>> {
        Arc::clone(&self.clipboard)
    }

    /// 已创建过的屏幕采集源数量。
    pub fn screen_created_count(&self) -> usize {
        self.screen_created.load(Ordering::Relaxed)
    }
}

/// 把共享的内存剪贴板包装成 `ClipboardAccess`。
struct SharedClipboard(Arc<Mutex<MemoryClipboard>>);

impl ClipboardAccess for SharedClipboard {
    fn get_text(&mut self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get_text()
    }

    fn set_text(&mut self, text: &str) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).set_text(text)
    }

    fn sequence_number(&self) -> u32 {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).sequence_number()
    }
}

impl HostBackend for TestBackend {
    fn create_screen(&self) -> Result<Box<dyn ScreenSource>, PlatformError> {
        self.screen_created.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(SyntheticScreenSource::new(self.width, self.height)))
    }

    fn create_input(&self) -> Box<dyn InputSink> {
        Box::new(self.input.clone())
    }

    fn create_clipboard(&self) -> Box<dyn ClipboardAccess> {
        Box::new(SharedClipboard(Arc::clone(&self.clipboard)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use restdesk_protocol::{KeyCode, MouseButton};

    #[test]
    fn 测试后端可记录输入与共享剪贴板() {
        let backend = TestBackend::new(320, 240);
        let mut screen = backend.create_screen().unwrap();
        assert_eq!(screen.dimensions(), (320, 240));
        assert_eq!(backend.screen_created_count(), 1);

        let mut sink = backend.create_input();
        sink.dispatch(&InputEvent::MouseMove { x: 1, y: 2 });
        sink.dispatch(&InputEvent::Key {
            code: KeyCode::B,
            pressed: true,
        });
        let recorded = backend.input_events();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0], InputEvent::MouseMove { x: 1, y: 2 });
        assert_eq!(backend.input().len(), 2);

        let mut cb = backend.create_clipboard();
        assert_eq!(cb.get_text(), None);
        assert!(cb.set_text("共享剪贴板"));
        assert_eq!(cb.sequence_number(), 1);
        // 通过共享句柄读到同一份内容
        let shared = backend.clipboard();
        assert_eq!(shared.lock().unwrap().get_text().as_deref(), Some("共享剪贴板"));
        shared.lock().unwrap().set_text("来自共享句柄");
        assert_eq!(cb.get_text().as_deref(), Some("来自共享句柄"));
        assert_eq!(cb.sequence_number(), 2);
        let _ = MouseButton::Left;
    }
}