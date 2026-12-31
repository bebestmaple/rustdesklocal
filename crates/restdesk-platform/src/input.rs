//! 键鼠输入注入抽象与测试替身。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use restdesk_protocol::InputEvent;

/// 键鼠输入执行器抽象：被控端把主控端发来的输入事件交给它落地。
pub trait InputSink: Send {
    /// 执行一条输入事件。
    fn dispatch(&mut self, event: &InputEvent);

    /// 设置当前控制目标显示器的视口（虚拟桌面坐标）：
    /// 鼠标坐标是相对于该显示器左上角的像素，实际注入时需加上 `origin_x/origin_y`。
    fn set_viewport(&mut self, _origin_x: i32, _origin_y: i32, _width: u32, _height: u32) {}

    /// 释放当前仍处于按下状态的全部按键和鼠标按键。
    ///
    /// 参照 RustDesk 的 `release_pressed_keys`：被控端收回键鼠权限或会话结束时
    /// 必须抬起仍按住的输入，避免远端出现“卡键”。返回释放的按键/鼠标按键数量。
    fn release_all(&mut self) -> usize {
        0
    }

    /// 释放按下时间超过 `max_age` 的按键。
    ///
    /// 参照 RustDesk 的 `fix_key_down_timeout(force)`：主控端异常断线来不及发送
    /// 抬起事件时，超时后自动补发抬起，避免长时间粘键。
    fn release_stale(&mut self, _max_age: Duration) -> usize {
        0
    }
}

/// 空实现：不执行任何输入（无显示环境或不需要真实注入时使用）。
#[derive(Debug, Default)]
pub struct NullInputSink;

impl InputSink for NullInputSink {
    fn dispatch(&mut self, _event: &InputEvent) {}
}

/// 记录型输入执行器：把收到的事件记入内存，供测试断言使用。
///
/// 通过 [`RecordingInputSink::events`] 可以在其它线程安全地读取已记录的事件。
#[derive(Debug, Clone, Default)]
pub struct RecordingInputSink {
    events: Arc<Mutex<Vec<InputEvent>>>,
    viewport: Arc<Mutex<Option<(i32, i32, u32, u32)>>>,
    release_calls: Arc<AtomicUsize>,
}

impl RecordingInputSink {
    /// 创建空的记录器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取最近一次设置的视口。
    pub fn viewport(&self) -> Option<(i32, i32, u32, u32)> {
        *self.viewport.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 获取共享的事件列表。
    pub fn events(&self) -> Arc<Mutex<Vec<InputEvent>>> {
        Arc::clone(&self.events)
    }

    /// 当前已记录的事件快照。
    pub fn snapshot(&self) -> Vec<InputEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 已记录的事件数量。
    pub fn len(&self) -> usize {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// 是否还没有任何事件。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `release_all` / `release_stale` 被调用的累计次数（供权限收回与超时释放测试断言）。
    pub fn release_count(&self) -> usize {
        self.release_calls.load(Ordering::SeqCst)
    }
}

impl InputSink for RecordingInputSink {
    fn dispatch(&mut self, event: &InputEvent) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event.clone());
    }

    fn set_viewport(&mut self, origin_x: i32, origin_y: i32, width: u32, height: u32) {
        *self.viewport.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((origin_x, origin_y, width, height));
    }

    fn release_all(&mut self) -> usize {
        self.release_calls.fetch_add(1, Ordering::SeqCst);
        0
    }

    fn release_stale(&mut self, _max_age: Duration) -> usize {
        self.release_calls.fetch_add(1, Ordering::SeqCst);
        0
    }
}

/// 创建当前平台的输入执行器。
///
/// 非 Windows 平台返回 [`NullInputSink`]。
pub fn create_input_sink() -> Box<dyn InputSink> {
    #[cfg(windows)]
    {
        Box::new(crate::windows::WindowsInputSink::new())
    }
    #[cfg(not(windows))]
    {
        Box::new(NullInputSink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use restdesk_protocol::MouseButton;

    #[test]
    fn 空实现吞掉事件不报错() {
        let mut sink = NullInputSink;
        sink.dispatch(&InputEvent::MouseMove { x: 1, y: 2 });
    }

    #[test]
    fn 记录器按顺序保存事件且可跨线程共享() {
        let mut sink = RecordingInputSink::new();
        assert!(sink.is_empty());
        let events = sink.events();
        sink.dispatch(&InputEvent::MouseMove { x: 10, y: 20 });
        sink.dispatch(&InputEvent::Key {
            code: restdesk_protocol::KeyCode::Enter,
            pressed: true,
            mode: restdesk_protocol::KeyboardMode::Translate,
        });
        sink.dispatch(&InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: false,
            x: 3,
            y: 4,
        });
        assert_eq!(sink.len(), 3);
        assert!(!sink.is_empty());
        assert_eq!(sink.snapshot().len(), 3);
        // clone 出来的是同一份共享列表
        let clone = sink.clone();
        sink.dispatch(&InputEvent::MouseWheel {
            delta: 120,
            x: 0,
            y: 0,
        });
        assert_eq!(clone.len(), 4);
        assert_eq!(events.lock().unwrap().len(), 4);
        assert_eq!(
            events.lock().unwrap()[0],
            InputEvent::MouseMove { x: 10, y: 20 }
        );
    }

    #[test]
    fn 记录器累计释放调用次数供测试断言() {
        let mut sink = RecordingInputSink::new();
        assert_eq!(sink.release_count(), 0);
        let clone = sink.clone();
        assert_eq!(sink.release_all(), 0);
        assert_eq!(sink.release_stale(Duration::from_secs(360)), 0);
        assert_eq!(clone.release_count(), 2);
    }
}
