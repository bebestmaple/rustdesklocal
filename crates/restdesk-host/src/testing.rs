//! 测试替身后端：合成屏幕 + 记录型输入 + 内存剪贴板。
//!
//! 供 host / client 的集成测试与程序自检使用，不触碰真实屏幕、鼠标和系统剪贴板。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use restdesk_platform::clipboard::{ClipboardAccess, MemoryClipboard};
use restdesk_platform::input::{InputSink, RecordingInputSink};
use restdesk_platform::screen::{ScreenSource, SyntheticScreenSource};
use restdesk_platform::{
    AudioCapture, CursorShape, CursorSnapshot, PlatformError, PrivacyOptions, PrivacyReport,
    SyntheticAudioCapture, WhiteboardEvent, WhiteboardHandle, WhiteboardSink,
};
use restdesk_protocol::{DisplayInfo, InputEvent, PrivacyMode, SystemActionKind};

use crate::service::HostBackend;

/// 测试替身后端（可克隆，内部共享状态）。
#[derive(Clone)]
pub struct TestBackend {
    width: u32,
    height: u32,
    input: RecordingInputSink,
    clipboard: Arc<Mutex<MemoryClipboard>>,
    screen_created: Arc<AtomicUsize>,
    /// 测试观测：以放大镜兼容模式创建的采集源数量
    magnifier_screen_created: Arc<AtomicUsize>,
    /// 测试观测：最近一次创建采集源是否要求放大镜兼容采集
    last_capture_magnifier: Arc<AtomicBool>,
    privacy: RecordingPrivacy,
    displays: Arc<Mutex<Vec<DisplayInfo>>>,
    system_actions: Arc<Mutex<Vec<SystemActionKind>>>,
    audio: bool,
    /// 测试观测：音频线程每次创建采集时传入的输入设备名称
    audio_inputs: Arc<Mutex<Vec<String>>>,
    /// 合成摄像头列表（序号、名称、分辨率）
    cameras: Vec<DisplayInfo>,
    /// 测试观测：创建摄像头采集源的次数
    camera_created: Arc<AtomicUsize>,
    /// 合成鼠标光标快照（默认 `None`，不产生远端光标帧）
    cursor: Arc<Mutex<Option<CursorSnapshot>>>,
    /// 测试替身：前台窗口矩形中心点（虚拟桌面坐标，用于跟随远端窗口焦点）
    focused_window_center: Arc<Mutex<Option<(i32, i32)>>>,
    /// 白板覆盖层记录事件（测试观测“显示我的光标”）
    whiteboard_events: Arc<Mutex<Vec<WhiteboardEvent>>>,
    /// 测试观测：当前是否处于阻止本机用户输入状态
    block_input_active: Arc<AtomicBool>,
    /// 测试观测：每次 `set_block_input` 调用的目标状态
    block_input_calls: Arc<Mutex<Vec<bool>>>,
    /// 测试注入：阻止用户输入失败时的错误文字
    block_input_error: Arc<Mutex<Option<String>>>,
    /// 测试观测：是否模拟支持虚拟显示器（默认不支持，避免普通会话显示该入口）
    virtual_display_supported: Arc<AtomicBool>,
    /// 测试观测：当前活动的虚拟显示器数量
    virtual_display_count: Arc<AtomicUsize>,
    /// 测试观测：每次 `toggle_virtual_display` 调用的 (display, on)
    virtual_display_calls: Arc<Mutex<Vec<(i32, bool)>>>,
    /// 测试注入：虚拟显示器操作失败时的错误文字
    virtual_display_error: Arc<Mutex<Option<String>>>,
    /// 测试观测：会话结束调用 `reset_virtual_displays` 的次数
    virtual_display_reset_calls: Arc<AtomicUsize>,
    /// 测试替身：可共享的 Windows 登录会话列表
    windows_sessions: Arc<Mutex<Vec<restdesk_protocol::WindowsSession>>>,
    /// 测试替身：当前 worker 所在 Windows 会话 ID
    current_windows_sid: Arc<AtomicUsize>,
    /// 测试观测：主控端请求切换到的 Windows 会话 ID 记录
    switched_windows_sessions: Arc<Mutex<Vec<u32>>>,
    /// 测试替身：是否支持传入会话移除桌面壁纸
    remove_wallpaper_supported: Arc<AtomicBool>,
    /// 测试观测：壁纸移除/恢复调用记录（true=移除，false=恢复）
    wallpaper_calls: Arc<Mutex<Vec<bool>>>,
    /// 测试替身：是否模拟后台服务进程
    service_process: Arc<AtomicBool>,
    /// 测试替身：同会话主窗口是否打开
    main_window_open: Arc<AtomicBool>,
}

impl TestBackend {
    /// 创建指定屏幕尺寸的测试后端。
    ///
    /// 默认提供两块显示器：0 号为 `width x height`，1 号为 `2*width x 2*height`（位于 0 号右侧），
    /// 用于覆盖多显示器切换逻辑。
    pub fn new(width: u32, height: u32) -> Self {
        let displays = vec![
            DisplayInfo {
                index: 0,
                name: "主显示器".into(),
                width,
                height,
                origin_x: 0,
                origin_y: 0,
                primary: true,
            },
            DisplayInfo {
                index: 1,
                name: "副显示器".into(),
                width: width.saturating_mul(2),
                height: height.saturating_mul(2),
                origin_x: width as i32,
                origin_y: 0,
                primary: false,
            },
        ];
        Self {
            width,
            height,
            input: RecordingInputSink::new(),
            clipboard: Arc::new(Mutex::new(MemoryClipboard::new())),
            screen_created: Arc::new(AtomicUsize::new(0)),
            magnifier_screen_created: Arc::new(AtomicUsize::new(0)),
            last_capture_magnifier: Arc::new(AtomicBool::new(false)),
            privacy: RecordingPrivacy::new(),
            displays: Arc::new(Mutex::new(displays)),
            system_actions: Arc::new(Mutex::new(Vec::new())),
            audio: false,
            audio_inputs: Arc::new(Mutex::new(Vec::new())),
            cameras: Vec::new(),
            camera_created: Arc::new(AtomicUsize::new(0)),
            cursor: Arc::new(Mutex::new(None)),
            focused_window_center: Arc::new(Mutex::new(None)),
            whiteboard_events: Arc::new(Mutex::new(Vec::new())),
            block_input_active: Arc::new(AtomicBool::new(false)),
            block_input_calls: Arc::new(Mutex::new(Vec::new())),
            block_input_error: Arc::new(Mutex::new(None)),
            virtual_display_supported: Arc::new(AtomicBool::new(false)),
            virtual_display_count: Arc::new(AtomicUsize::new(0)),
            virtual_display_calls: Arc::new(Mutex::new(Vec::new())),
            virtual_display_error: Arc::new(Mutex::new(None)),
            virtual_display_reset_calls: Arc::new(AtomicUsize::new(0)),
            windows_sessions: Arc::new(Mutex::new(Vec::new())),
            current_windows_sid: Arc::new(AtomicUsize::new(0)),
            switched_windows_sessions: Arc::new(Mutex::new(Vec::new())),
            remove_wallpaper_supported: Arc::new(AtomicBool::new(false)),
            wallpaper_calls: Arc::new(Mutex::new(Vec::new())),
            service_process: Arc::new(AtomicBool::new(false)),
            main_window_open: Arc::new(AtomicBool::new(true)),
        }
    }

    /// 配置模拟“后台服务进程”以及同会话主窗口是否打开（用于 `allow-only-conn-window-open` 测试）。
    pub fn with_service_window(mut self, service_process: bool, main_window_open: bool) -> Self {
        self.service_process = Arc::new(AtomicBool::new(service_process));
        self.main_window_open = Arc::new(AtomicBool::new(main_window_open));
        self
    }

    /// 启用模拟“传入会话移除桌面壁纸”支持。
    pub fn with_remove_wallpaper(mut self) -> Self {
        self.remove_wallpaper_supported = Arc::new(AtomicBool::new(true));
        self
    }

    /// 测试观测：壁纸移除/恢复调用记录（true=移除，false=恢复）。
    pub fn wallpaper_calls(&self) -> Vec<bool> {
        self.wallpaper_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 配置模拟的 Windows 登录会话列表与当前会话（用于 RDP 会话共享测试）。
    pub fn with_windows_sessions(
        mut self,
        sessions: Vec<restdesk_protocol::WindowsSession>,
        current_sid: u32,
    ) -> Self {
        self.windows_sessions = Arc::new(Mutex::new(sessions));
        self.current_windows_sid = Arc::new(AtomicUsize::new(current_sid as usize));
        self
    }

    /// 测试观测：主控端请求切换到的 Windows 会话 ID 列表。
    pub fn switched_windows_sessions(&self) -> Vec<u32> {
        self.switched_windows_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 启用模拟虚拟显示器支持并设置初始活动数量（默认 0 块）。
    pub fn with_virtual_display(mut self, count: usize) -> Self {
        self.virtual_display_supported = Arc::new(AtomicBool::new(true));
        self.virtual_display_count = Arc::new(AtomicUsize::new(count));
        self
    }

    /// 测试观测：虚拟显示器操作记录 (display, on)。
    pub fn virtual_display_calls(&self) -> Vec<(i32, bool)> {
        self.virtual_display_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 测试观测：当前活动虚拟显示器数量。
    pub fn virtual_display_count_value(&self) -> usize {
        self.virtual_display_count.load(Ordering::SeqCst)
    }

    /// 测试观测：会话结束复位虚拟显示器的次数。
    pub fn virtual_display_reset_calls(&self) -> usize {
        self.virtual_display_reset_calls.load(Ordering::SeqCst)
    }

    /// 设置后虚拟显示器操作返回该错误（`None` 恢复正常模拟）。
    pub fn set_virtual_display_error(&self, error: Option<&str>) {
        *self
            .virtual_display_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = error.map(str::to_string);
    }

    /// 注入初始鼠标光标快照（用于远端光标同步集成测试）。
    pub fn with_cursor(mut self, snapshot: CursorSnapshot) -> Self {
        self.cursor = Arc::new(Mutex::new(Some(snapshot)));
        self
    }

    /// 更新测试后端的鼠标光标快照；传入 `None` 模拟采集不可用。
    pub fn set_cursor_snapshot(&self, snapshot: Option<CursorSnapshot>) {
        if let Ok(mut guard) = self.cursor.lock() {
            *guard = snapshot;
        }
    }

    /// 设置测试替身的前台窗口中心点（虚拟桌面坐标）。
    pub fn set_focused_window_center(&self, center: Option<(i32, i32)>) {
        if let Ok(mut guard) = self.focused_window_center.lock() {
            *guard = center;
        }
    }

    /// 构造指定位置/可见性的合成光标快照（默认带 2x2 形状用于断言）。
    pub fn synthetic_cursor(x: i32, y: i32, visible: bool) -> CursorSnapshot {
        let shape = CursorShape {
            width: 2,
            height: 2,
            hot_x: 0,
            hot_y: 0,
            rgba: vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
            ],
        };
        CursorSnapshot {
            x,
            y,
            visible,
            shape: if visible { Some(shape) } else { None },
        }
    }

    /// 启用合成音频采集源（默认关闭，避免普通会话测试产生额外音频事件）。
    pub fn with_audio(mut self) -> Self {
        self.audio = true;
        self
    }

    /// 启用一台合成摄像头（默认无摄像头，避免普通会话测试受影响）。
    pub fn with_camera(mut self, width: u32, height: u32) -> Self {
        self.cameras = vec![DisplayInfo {
            index: 0,
            name: "测试摄像头".into(),
            width,
            height,
            origin_x: 0,
            origin_y: 0,
            primary: true,
        }];
        self
    }

    /// 启用多台合成摄像头，序号按传入顺序从 0 递增。
    pub fn with_cameras(mut self, cameras: &[(u32, u32)]) -> Self {
        self.cameras = cameras
            .iter()
            .enumerate()
            .map(|(i, (w, h))| DisplayInfo {
                index: i as u32,
                name: format!("测试摄像头 {}", i + 1),
                width: *w,
                height: *h,
                origin_x: 0,
                origin_y: 0,
                primary: i == 0,
            })
            .collect();
        self
    }

    /// 已创建过的摄像头采集源数量。
    pub fn camera_created_count(&self) -> usize {
        self.camera_created.load(Ordering::Relaxed)
    }

    /// 已执行过的远程系统快捷动作。
    pub fn system_actions(&self) -> Vec<SystemActionKind> {
        self.system_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 测试观测：当前是否处于阻止本机用户输入状态。
    pub fn block_input_active(&self) -> bool {
        self.block_input_active.load(Ordering::SeqCst)
    }

    /// 测试观测：每次 `set_block_input` 调用的目标状态。
    pub fn block_input_calls(&self) -> Vec<bool> {
        self.block_input_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 设置后 `set_block_input` 返回该错误（`None` 恢复正常模拟）。
    pub fn set_block_input_error(&self, error: Option<&str>) {
        *self
            .block_input_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = error.map(str::to_string);
    }

    /// 测试观测：已下发给白板覆盖层的全部事件。
    pub fn whiteboard_events(&self) -> Vec<WhiteboardEvent> {
        self.whiteboard_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 测试观测：音频线程每次创建采集时请求的输入设备名称（空字符串表示系统声音）。
    pub fn audio_inputs(&self) -> Vec<String> {
        self.audio_inputs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 共享的隐私屏记录器（测试可读取模拟遮罩的开关状态）。
    pub fn privacy(&self) -> RecordingPrivacy {
        self.privacy.clone()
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

    /// 测试观测：以放大镜兼容模式创建过的采集源数量。
    pub fn magnifier_screen_created_count(&self) -> usize {
        self.magnifier_screen_created.load(Ordering::Relaxed)
    }

    /// 测试观测：最近一次创建采集源是否要求放大镜兼容采集。
    pub fn last_capture_magnifier(&self) -> bool {
        self.last_capture_magnifier.load(Ordering::Relaxed)
    }

    /// 记录采集选项，供隐私屏放大镜降级测试断言。
    fn record_capture_options(&self, options: restdesk_platform::ScreenCaptureOptions) {
        self.last_capture_magnifier
            .store(options.magnifier_privacy, Ordering::Relaxed);
        if options.magnifier_privacy {
            self.magnifier_screen_created
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    /// 供测试模拟显示器热插拔：共享修改后端当前显示器列表。
    pub fn displays_handle(&self) -> Arc<Mutex<Vec<DisplayInfo>>> {
        Arc::clone(&self.displays)
    }
}

/// 把共享的内存剪贴板包装成 `ClipboardAccess`。
struct SharedClipboard(Arc<Mutex<MemoryClipboard>>);

/// 记录白板事件用于集成测试断言。
struct RecordingWhiteboardSink(Arc<Mutex<Vec<WhiteboardEvent>>>);

impl WhiteboardSink for RecordingWhiteboardSink {
    fn update(&mut self, event: WhiteboardEvent) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(event);
    }
}

impl ClipboardAccess for SharedClipboard {
    fn get_text(&mut self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get_text()
    }

    fn set_text(&mut self, text: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_text(text)
    }

    fn get_files(&mut self) -> Vec<std::path::PathBuf> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get_files()
    }

    fn set_files(&mut self, paths: &[std::path::PathBuf]) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_files(paths)
    }

    fn get_image_png(&mut self) -> Option<Vec<u8>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_image_png()
    }

    fn set_image_png(&mut self, png: &[u8]) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_image_png(png)
    }

    fn get_html(&mut self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get_html()
    }

    fn get_rtf(&mut self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get_rtf()
    }

    fn set_rich(&mut self, html: Option<&str>, rtf: Option<&str>, text: Option<&str>) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_rich(html, rtf, text)
    }

    fn set_rich_ext(
        &mut self,
        html: Option<&str>,
        rtf: Option<&str>,
        text: Option<&str>,
        svg: Option<&str>,
        excel_xml: Option<&str>,
    ) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_rich_ext(html, rtf, text, svg, excel_xml)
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
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_multi(text, html, rtf, svg, excel_xml, image_png)
    }

    fn get_svg(&mut self) -> Option<String> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).get_svg()
    }

    fn set_image_svg(&mut self, svg: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_image_svg(svg)
    }

    fn get_excel_xml(&mut self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_excel_xml()
    }

    fn sequence_number(&self) -> u32 {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sequence_number()
    }
}

/// 记录型隐私屏控制器（测试用，不创建真实遮罩窗口）。
#[derive(Clone, Default)]
pub struct RecordingPrivacy {
    enabled: Arc<AtomicBool>,
    fail_on_enable: Arc<AtomicBool>,
    input_locked: Arc<AtomicBool>,
    last_lock_input: Arc<AtomicBool>,
    last_mode: Arc<Mutex<Option<PrivacyMode>>>,
    /// 当前是否以放大镜兼容模式提供隐私屏
    magnifier_capture: Arc<AtomicBool>,
}

impl RecordingPrivacy {
    /// 创建未开启的记录型遮罩控制器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前是否开启。
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// 最近一次请求是否要求锁定本机键鼠。
    pub fn last_lock_input(&self) -> bool {
        self.last_lock_input.load(Ordering::Relaxed)
    }

    /// 最近一次请求的隐私屏模式。
    pub fn last_mode(&self) -> Option<PrivacyMode> {
        *self.last_mode.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 设置后 `set_enabled(true)` 会返回错误（模拟不支持抓屏排除的系统）。
    pub fn set_fail_on_enable(&self, fail: bool) {
        self.fail_on_enable.store(fail, Ordering::Relaxed);
    }
}

impl restdesk_platform::PrivacyShield for RecordingPrivacy {
    fn set_enabled(&mut self, enabled: bool) -> Result<(), PlatformError> {
        if enabled && self.fail_on_enable.load(Ordering::Relaxed) {
            return Err(PlatformError::Unsupported("隐私屏"));
        }
        self.enabled.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.input_locked.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn set_options(
        &mut self,
        enabled: bool,
        options: &PrivacyOptions,
    ) -> Result<PrivacyReport, PlatformError> {
        if enabled && self.fail_on_enable.load(Ordering::Relaxed) {
            return Ok(PrivacyReport {
                enabled: false,
                input_locked: false,
                message: "模拟：当前系统不支持隐私屏".into(),
            });
        }
        self.enabled.store(enabled, Ordering::Relaxed);
        let locked = enabled && options.lock_input;
        self.input_locked.store(locked, Ordering::Relaxed);
        self.last_lock_input
            .store(options.lock_input, Ordering::Relaxed);
        *self.last_mode.lock().unwrap_or_else(|e| e.into_inner()) = Some(options.mode);
        // 模拟平台：仅显式指定 Magnifier 时使用放大镜采集（Auto 仍走抓屏排除）
        self.magnifier_capture.store(
            enabled && options.mode == PrivacyMode::Magnifier,
            Ordering::Relaxed,
        );
        Ok(PrivacyReport {
            enabled,
            input_locked: locked,
            message: if enabled {
                if locked {
                    "模拟：隐私屏已开启并锁定键鼠".into()
                } else {
                    "模拟：隐私屏已开启".into()
                }
            } else {
                "模拟：隐私屏已关闭".into()
            },
        })
    }

    fn input_locked(&self) -> bool {
        self.input_locked.load(Ordering::Relaxed)
    }

    fn uses_magnifier_capture(&self) -> bool {
        self.enabled.load(Ordering::Relaxed) && self.magnifier_capture.load(Ordering::Relaxed)
    }
}

impl HostBackend for TestBackend {
    fn create_screen(&self) -> Result<Box<dyn ScreenSource>, PlatformError> {
        self.screen_created.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(SyntheticScreenSource::new(
            self.width,
            self.height,
        )))
    }

    fn create_screen_for(&self, index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
        let d = self
            .displays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|d| d.index == index)
            .cloned()
            .ok_or_else(|| PlatformError::Api(format!("显示器序号不存在: {index}")))?;
        self.screen_created.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(SyntheticScreenSource::new(d.width, d.height)))
    }

    fn create_screen_for_with_options(
        &self,
        index: u32,
        options: restdesk_platform::ScreenCaptureOptions,
    ) -> Result<Box<dyn ScreenSource>, PlatformError> {
        self.record_capture_options(options);
        self.create_screen_for(index)
    }

    fn cursor_snapshot(&self) -> Option<CursorSnapshot> {
        self.cursor.lock().ok().and_then(|guard| guard.clone())
    }

    fn list_displays(&self) -> Vec<DisplayInfo> {
        self.displays
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn focused_window_center(&self) -> Option<(i32, i32)> {
        self.focused_window_center
            .lock()
            .ok()
            .and_then(|guard| *guard)
    }

    fn supports_camera(&self) -> bool {
        !self.cameras.is_empty()
    }

    fn list_cameras(&self) -> Vec<DisplayInfo> {
        self.cameras.clone()
    }

    fn create_camera(&self, index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
        let cam = self
            .cameras
            .iter()
            .find(|c| c.index == index)
            .ok_or_else(|| PlatformError::Api(format!("摄像头序号不存在: {index}")))?;
        self.camera_created.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(SyntheticScreenSource::new(cam.width, cam.height)))
    }

    fn create_input(&self) -> Box<dyn InputSink> {
        Box::new(self.input.clone())
    }

    fn create_clipboard(&self) -> Box<dyn ClipboardAccess> {
        Box::new(SharedClipboard(Arc::clone(&self.clipboard)))
    }

    fn create_privacy(&self) -> Box<dyn restdesk_platform::PrivacyShield> {
        Box::new(self.privacy.clone())
    }

    fn create_whiteboard(&self) -> Result<WhiteboardHandle, PlatformError> {
        let sink = RecordingWhiteboardSink(Arc::clone(&self.whiteboard_events));
        Ok(WhiteboardHandle::with_sink(Box::new(sink)))
    }

    fn set_block_input(&self, enabled: bool) -> Result<(), String> {
        self.block_input_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(enabled);
        if let Some(err) = self
            .block_input_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(err);
        }
        self.block_input_active.store(enabled, Ordering::SeqCst);
        Ok(())
    }

    fn supports_virtual_display(&self) -> bool {
        self.virtual_display_supported.load(Ordering::SeqCst)
    }

    fn virtual_display_count(&self) -> u32 {
        self.virtual_display_count.load(Ordering::SeqCst) as u32
    }

    fn toggle_virtual_display(&self, display: i32, on: bool) -> Result<u32, String> {
        self.virtual_display_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((display, on));
        if let Some(err) = self
            .virtual_display_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(err);
        }
        if on {
            let current = self.virtual_display_count.load(Ordering::SeqCst);
            if current >= 4 {
                return Err("最多只能同时插入 4 块虚拟显示器".to_string());
            }
            self.virtual_display_count
                .store(current + 1, Ordering::SeqCst);
        } else if display == -1 {
            self.virtual_display_count.store(0, Ordering::SeqCst);
        } else {
            let current = self.virtual_display_count.load(Ordering::SeqCst);
            if current == 0 {
                return Err("当前没有由本程序管理的虚拟显示器".to_string());
            }
            self.virtual_display_count
                .store(current - 1, Ordering::SeqCst);
        }
        Ok(self.virtual_display_count() as u32)
    }

    fn reset_virtual_displays(&self) -> Result<(), String> {
        self.virtual_display_reset_calls
            .fetch_add(1, Ordering::SeqCst);
        self.virtual_display_count.store(0, Ordering::SeqCst);
        Ok(())
    }

    fn list_windows_sessions(&self) -> Vec<restdesk_protocol::WindowsSession> {
        self.windows_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn current_windows_session_id(&self) -> u32 {
        self.current_windows_sid.load(Ordering::SeqCst) as u32
    }

    fn switch_windows_session(&self, sid: u32) -> Result<(), String> {
        self.switched_windows_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(sid);
        Ok(())
    }

    fn perform_system_action(&self, action: SystemActionKind) -> Result<(), String> {
        self.system_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(action);
        Ok(())
    }

    fn supports_remove_wallpaper(&self) -> bool {
        self.remove_wallpaper_supported.load(Ordering::Relaxed)
    }

    fn remove_wallpaper(&self) -> Result<(), String> {
        self.wallpaper_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(true);
        Ok(())
    }

    fn restore_wallpaper(&self) -> Result<(), String> {
        self.wallpaper_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(false);
        Ok(())
    }

    fn is_service_process(&self) -> bool {
        self.service_process.load(Ordering::Relaxed)
    }

    fn main_window_open(&self) -> bool {
        self.main_window_open.load(Ordering::Relaxed)
    }

    fn supports_audio(&self) -> bool {
        self.audio
    }

    fn create_audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
        if self.audio {
            Ok(Box::new(SyntheticAudioCapture::stereo_48k()))
        } else {
            Err(PlatformError::Unsupported("系统音频采集"))
        }
    }

    fn create_audio_capture_for(
        &self,
        input: &str,
    ) -> Result<Box<dyn AudioCapture>, PlatformError> {
        self.audio_inputs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input.to_string());
        self.create_audio_capture()
    }

    fn create_voice_audio_capture(&self) -> Result<Box<dyn AudioCapture>, PlatformError> {
        self.audio_inputs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push("<voice>".to_string());
        self.create_audio_capture()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use restdesk_protocol::{KeyCode, MouseButton};

    #[test]
    fn 测试后端可记录输入与共享剪贴板() {
        let backend = TestBackend::new(320, 240);
        let screen = backend.create_screen().unwrap();
        assert_eq!(screen.dimensions(), (320, 240));
        assert_eq!(backend.screen_created_count(), 1);

        let mut sink = backend.create_input();
        sink.dispatch(&InputEvent::MouseMove { x: 1, y: 2 });
        sink.dispatch(&InputEvent::Key {
            code: KeyCode::B,
            pressed: true,
            mode: restdesk_protocol::KeyboardMode::Translate,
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
        assert_eq!(
            shared.lock().unwrap().get_text().as_deref(),
            Some("共享剪贴板")
        );
        shared.lock().unwrap().set_text("来自共享句柄");
        assert_eq!(cb.get_text().as_deref(), Some("来自共享句柄"));
        assert_eq!(cb.sequence_number(), 2);
        let _ = MouseButton::Left;
    }

    #[test]
    fn 测试后端的隐私屏记录器与文件剪贴板() {
        let backend = TestBackend::new(64, 48);
        let mut shield = backend.create_privacy();
        let recorder = backend.privacy();
        assert!(!shield.is_enabled());
        assert!(!recorder.is_enabled());
        shield.set_enabled(true).unwrap();
        assert!(shield.is_enabled());
        assert!(recorder.is_enabled());

        // 模拟不支持的系统
        recorder.set_fail_on_enable(true);
        shield.set_enabled(false).unwrap();
        assert!(!recorder.is_enabled());
        assert!(shield.set_enabled(true).is_err());
        assert!(!shield.is_enabled());
        recorder.set_fail_on_enable(false);
        shield.set_enabled(true).unwrap();

        // 文件剪贴板经共享句柄可见
        let files = vec![std::path::PathBuf::from(r"C:\tmp\a.txt")];
        let mut cb = backend.create_clipboard();
        assert!(cb.set_files(&files));
        assert_eq!(backend.clipboard().lock().unwrap().get_files(), files);
        assert_eq!(cb.get_text(), None);
    }
}
