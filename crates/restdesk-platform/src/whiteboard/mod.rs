//! 「显示我的光标」（Show my cursor）白板覆盖层。
//!
//! 照搬 RustDesk `src/whiteboard/*`（MIT）：
//! - 被控端本机屏幕上显示一个点击穿透的透明置顶覆盖层；
//! - 用彩色箭头 + 主控端名称标注主控端当前鼠标位置；
//! - 鼠标移动每 4 次发送一次，300ms 定时补发最后一次待发移动；
//! - 左键点击时先补发待发移动，再在最后位置绘制一次 500ms 涟漪扩散效果。
//!
//! 与 RustDesk 通过 IPC 启动独立白板进程不同，本项目由被控端会话按需创建覆盖层，
//! 窗口实现改用 Win32 分层窗口 + tiny-skia 绘制，绘制逻辑与 RustDesk 保持一致。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::PlatformError;

mod paint;
#[cfg(windows)]
mod windows;

pub use paint::{WhiteboardCursor, WhiteboardEvent, WhiteboardPainter, argb_to_rgba};

/// 白板覆盖层事件接收端（Windows 实现为分层窗口线程）。
pub trait WhiteboardSink: Send {
    /// 下发一个白板事件。
    fn update(&mut self, event: WhiteboardEvent);
}

/// 创建系统白板覆盖层；非 Windows 平台返回不支持。
pub fn create_whiteboard() -> Result<WhiteboardHandle, PlatformError> {
    #[cfg(windows)]
    {
        let sink = windows::create_whiteboard_sink()?;
        Ok(WhiteboardHandle::with_sink(Box::new(sink)))
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported("显示我的光标白板覆盖层"))
    }
}

/// 主控端连接的白板发送状态（对应 RustDesk `whiteboard/client.rs` 的 `Conn`）。
struct ThrottleState {
    last_cursor_pos: (f32, f32),
    last_cursor_evt: Option<WhiteboardEvent>,
    last_cursor_tm: Instant,
    counter: usize,
    sink: Box<dyn WhiteboardSink>,
    exited: bool,
}

impl ThrottleState {
    fn new(sink: Box<dyn WhiteboardSink>) -> Self {
        Self {
            last_cursor_pos: (0.0, 0.0),
            last_cursor_evt: None,
            last_cursor_tm: Instant::now(),
            counter: 0,
            sink,
            exited: false,
        }
    }

    /// 按 RustDesk 节流规则处理事件（`update_whiteboard`）。
    fn update(&mut self, event: WhiteboardEvent, now: Instant) {
        match &event {
            WhiteboardEvent::Cursor(cursor) => {
                self.counter += 1;
                self.last_cursor_tm = now;
                if cursor.btns == 0 {
                    // 每 4 次移动才发送一次
                    if self.counter > 3 {
                        self.counter = 0;
                        self.last_cursor_evt = None;
                        self.tx_send_event(event);
                    } else {
                        self.last_cursor_evt = Some(event);
                    }
                } else {
                    if let Some(evt) = self.last_cursor_evt.take() {
                        self.tx_send_event(evt);
                        self.counter = 0;
                    }
                    let click_evt = WhiteboardEvent::Cursor(WhiteboardCursor {
                        x: self.last_cursor_pos.0,
                        y: self.last_cursor_pos.1,
                        argb: cursor.argb,
                        btns: cursor.btns,
                        text: cursor.text.clone(),
                    });
                    self.tx_send_event(click_evt);
                }
            }
            _ => {
                self.tx_send_event(event);
            }
        }
    }

    fn tx_send_event(&mut self, event: WhiteboardEvent) {
        if let WhiteboardEvent::Cursor(cursor) = &event {
            if cursor.btns == 0 {
                self.last_cursor_pos = (cursor.x, cursor.y);
            }
        }
        self.sink.update(event);
    }

    /// 300ms 定时器补发待发移动（对应 RustDesk 白板客户端 tick）。
    fn tick(&mut self, now: Instant) {
        if now.duration_since(self.last_cursor_tm).as_millis() > 300 {
            if let Some(evt) = self.last_cursor_evt.take() {
                self.tx_send_event(evt);
                self.counter = 0;
            }
        }
    }

    fn clear(&mut self) {
        self.last_cursor_evt = None;
        self.counter = 0;
        self.sink.update(WhiteboardEvent::Clear);
    }

    fn exit(&mut self) {
        if self.exited {
            return;
        }
        self.exited = true;
        self.last_cursor_evt = None;
        self.counter = 0;
        self.sink.update(WhiteboardEvent::Clear);
        self.sink.update(WhiteboardEvent::Exit);
    }
}

/// 白板覆盖层句柄：注入白板事件、定时补发待发移动并在销毁时关闭覆盖层。
pub struct WhiteboardHandle {
    state: Arc<Mutex<ThrottleState>>,
    stop: Arc<AtomicBool>,
    ticker: Option<JoinHandle<()>>,
}

impl WhiteboardHandle {
    /// 使用指定覆盖层接收端创建句柄。
    pub fn with_sink(sink: Box<dyn WhiteboardSink>) -> Self {
        let state = Arc::new(Mutex::new(ThrottleState::new(sink)));
        let stop = Arc::new(AtomicBool::new(false));
        let ticker_state = Arc::clone(&state);
        let ticker_stop = Arc::clone(&stop);
        let ticker = thread::Builder::new()
            .name("restdesk-whiteboard-tick".to_string())
            .spawn(move || {
                while !ticker_stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(50));
                    if let Ok(mut guard) = ticker_state.lock() {
                        guard.tick(Instant::now());
                    }
                }
            })
            .ok();
        Self {
            state,
            stop,
            ticker,
        }
    }

    /// 发送白板事件（移动节流/点击涟漪逻辑见 `ThrottleState::update`）。
    pub fn update(&self, event: WhiteboardEvent) {
        if let Ok(mut guard) = self.state.lock() {
            guard.update(event, Instant::now());
        }
    }

    /// 清空当前覆盖层上显示的全部光标与涟漪。
    pub fn clear(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.clear();
        }
    }
}

impl Drop for WhiteboardHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.state.lock() {
            guard.exit();
        }
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingSink {
        events: Arc<Mutex<Vec<WhiteboardEvent>>>,
    }

    impl WhiteboardSink for RecordingSink {
        fn update(&mut self, event: WhiteboardEvent) {
            if let Ok(mut events) = self.events.lock() {
                events.push(event);
            }
        }
    }

    fn cursor(x: f32, y: f32, btns: i32) -> WhiteboardEvent {
        WhiteboardEvent::Cursor(WhiteboardCursor {
            x,
            y,
            argb: 0xff112233,
            btns,
            text: "Alice".to_string(),
        })
    }

    fn setup() -> (ThrottleState, Arc<Mutex<Vec<WhiteboardEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = RecordingSink {
            events: Arc::clone(&events),
        };
        (ThrottleState::new(Box::new(sink)), events)
    }

    #[test]
    fn 移动每四次发送一次并由定时器补发最后一次() {
        let (mut state, events) = setup();
        let base = Instant::now();
        for i in 0..3 {
            state.update(cursor(i as f32, 0.0, 0), base);
        }
        assert!(events.lock().unwrap().is_empty());
        state.update(cursor(3.0, 0.0, 0), base);
        assert_eq!(events.lock().unwrap().len(), 1);
        state.update(cursor(4.0, 0.0, 0), base);
        assert_eq!(events.lock().unwrap().len(), 1);
        // 300ms 后定时器补发待发移动
        state.tick(base + Duration::from_millis(301));
        let events = events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1], cursor(4.0, 0.0, 0));
    }

    #[test]
    fn 点击先补发待发移动再在最新位置触发涟漪() {
        let (mut state, events) = setup();
        let base = Instant::now();
        for i in 0..4 {
            state.update(cursor(10.0 + i as f32, 20.0 + i as f32, 0), base);
        }
        // 第 4 次已发送，last_cursor_pos = (13,23)，此时无待发移动
        state.update(cursor(13.0, 23.0, 1), base);
        let events_now = events.lock().unwrap().clone();
        assert_eq!(
            events_now.last(),
            Some(&WhiteboardEvent::Cursor(WhiteboardCursor {
                x: 13.0,
                y: 23.0,
                argb: 0xff112233,
                btns: 1,
                text: "Alice".to_string(),
            }))
        );
        // 有待发移动时，先补发待发移动，再在其最新位置触发涟漪（与 RustDesk 一致）
        state.update(cursor(50.0, 60.0, 0), base);
        state.update(cursor(50.0, 60.0, 1), base);
        let events = events.lock().unwrap();
        let len = events.len();
        assert_eq!(events[len - 2], cursor(50.0, 60.0, 0));
        assert_eq!(
            events[len - 1],
            WhiteboardEvent::Cursor(WhiteboardCursor {
                x: 50.0,
                y: 60.0,
                argb: 0xff112233,
                btns: 1,
                text: "Alice".to_string(),
            })
        );
    }

    #[test]
    fn 清空与销毁依次发送清空退出() {
        let (mut state, events) = setup();
        state.clear();
        state.exit();
        state.exit();
        assert_eq!(
            events.lock().unwrap().as_slice(),
            &[
                WhiteboardEvent::Clear,
                WhiteboardEvent::Clear,
                WhiteboardEvent::Exit
            ]
        );
    }
}
