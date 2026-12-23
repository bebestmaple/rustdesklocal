//! 远程会话视图：显示远端画面、把本机鼠标键盘事件转发给被控端、双向同步剪贴板文本。
//!
//! 坐标约定：界面上的显示矩形（`img_rect`）按比例适配画布居中；
//! 鼠标位置按比例换算为被控端主屏像素坐标后发送。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, Frame, Margin, Pos2, Rect, RichText, TextureHandle, TextureOptions,
};
use restdesk_client::{ClientEvent, ClientSession};
use restdesk_platform::{ClipboardAccess, create_clipboard};
use restdesk_protocol::{InputEvent, KeyCode, MouseButton, SessionInfo};

use crate::keymap_egui::{map_key, map_pointer_button};
use crate::session_mgr::FramePipeline;
use crate::ui::theme::{self, colors};

/// 会话界面的操作结果（返回给主应用处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    /// 无操作
    None,
    /// 用户主动断开
    Disconnect,
}

// ============================================================
// 纯函数辅助（可单元测试）
// ============================================================

/// 计算把 `frame_w × frame_h` 的画面按比例完整显示在 `canvas` 中并居中时的显示矩形。
pub fn fit_rect(canvas: Rect, frame_w: u32, frame_h: u32) -> Rect {
    let fw = frame_w.max(1) as f32;
    let fh = frame_h.max(1) as f32;
    let scale = (canvas.width() / fw).min(canvas.height() / fh);
    let size = egui::vec2(fw * scale, fh * scale);
    Rect::from_center_size(canvas.center(), size)
}

/// 把界面坐标映射到远端屏幕像素坐标；坐标不在画面内（黑边区域）时返回 `None`。
pub fn map_pos_to_remote(pos: Pos2, img_rect: Rect, frame_w: u32, frame_h: u32) -> Option<(i32, i32)> {
    if frame_w == 0 || frame_h == 0 || img_rect.width() <= 0.0 || img_rect.height() <= 0.0 {
        return None;
    }
    if !img_rect.contains(pos) {
        return None;
    }
    let nx = ((pos.x - img_rect.min.x) / img_rect.width()).clamp(0.0, 0.999_999);
    let ny = ((pos.y - img_rect.min.y) / img_rect.height()).clamp(0.0, 0.999_999);
    let x = (nx * frame_w as f32).floor() as i32;
    let y = (ny * frame_h as f32).floor() as i32;
    Some((x.clamp(0, frame_w as i32 - 1), y.clamp(0, frame_h as i32 - 1)))
}

/// 把任意界面坐标夹紧到远端画面范围内（用于在画面外松开鼠标按键时的释放事件，避免远端“卡键”）。
pub fn clamp_remote_pos(pos: Pos2, img_rect: Rect, frame_w: u32, frame_h: u32) -> (i32, i32) {
    if frame_w == 0 || frame_h == 0 || img_rect.width() <= 0.0 || img_rect.height() <= 0.0 {
        return (0, 0);
    }
    let x = pos.x.clamp(img_rect.min.x, img_rect.max.x);
    let y = pos.y.clamp(img_rect.min.y, img_rect.max.y);
    let nx = ((x - img_rect.min.x) / img_rect.width()).clamp(0.0, 1.0);
    let ny = ((y - img_rect.min.y) / img_rect.height()).clamp(0.0, 1.0);
    let rx = ((nx * frame_w as f32).floor() as i32).clamp(0, frame_w as i32 - 1);
    let ry = ((ny * frame_h as f32).floor() as i32).clamp(0, frame_h as i32 - 1);
    (rx, ry)
}

/// 把 egui 滚轮增量换算为 Windows `WHEEL_DELTA` 的倍数（一格 = 120）。
///
/// - `Line`：滚轮格数（Windows 上 egui 通常给出该单位）
/// - `Point`：逻辑像素，按 30 像素约一格换算
/// - `Page`：翻页数，按每页 3 格换算
pub fn wheel_to_delta(unit: egui::MouseWheelUnit, delta_y: f32) -> i32 {
    let notches = match unit {
        egui::MouseWheelUnit::Line => delta_y,
        egui::MouseWheelUnit::Point => delta_y / 30.0,
        egui::MouseWheelUnit::Page => delta_y * 3.0,
    };
    (notches * 120.0).round() as i32
}

/// 修饰键状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModState {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// 计算修饰键状态变化：返回需要发送的 `(键码, 是否按下)` 列表。
pub fn modifier_changes(prev: ModState, cur: ModState) -> Vec<(KeyCode, bool)> {
    let mut out = Vec::new();
    if prev.ctrl != cur.ctrl {
        out.push((KeyCode::ControlLeft, cur.ctrl));
    }
    if prev.shift != cur.shift {
        out.push((KeyCode::ShiftLeft, cur.shift));
    }
    if prev.alt != cur.alt {
        out.push((KeyCode::AltLeft, cur.alt));
    }
    out
}

// ============================================================
// 码率/帧率统计
// ============================================================

#[derive(Debug, Clone)]
struct SessionStats {
    frames_window: u32,
    bytes_window: u64,
    window_start: Instant,
    fps: f32,
    kbps: f32,
    latency_ms: u32,
    total_frames: u64,
    total_bytes: u64,
}

impl SessionStats {
    fn new(now: Instant) -> Self {
        Self {
            frames_window: 0,
            bytes_window: 0,
            window_start: now,
            fps: 0.0,
            kbps: 0.0,
            latency_ms: 0,
            total_frames: 0,
            total_bytes: 0,
        }
    }

    fn on_frame(&mut self, bytes: u64) {
        self.frames_window += 1;
        self.bytes_window += bytes;
        self.total_frames += 1;
        self.total_bytes += bytes;
    }

    /// 每满 1 秒结算一次窗口统计。
    fn tick(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.window_start);
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let secs = elapsed.as_secs_f32();
        self.fps = self.frames_window as f32 / secs;
        self.kbps = (self.bytes_window as f32 * 8.0 / 1000.0) / secs;
        self.frames_window = 0;
        self.bytes_window = 0;
        self.window_start = now;
    }
}

// ============================================================
// 会话视图
// ============================================================

/// 一次远程控制会话的界面状态。
pub struct SessionView {
    session: ClientSession,
    info: SessionInfo,
    pipeline: FramePipeline,
    texture: Option<TextureHandle>,
    /// 当前显示的画面尺寸（远端屏幕像素）
    texture_size: (u32, u32),
    error: Option<String>,
    stats: SessionStats,
    /// 剪贴板双向同步开关
    clipboard_sync: bool,
    local_clipboard: Box<dyn ClipboardAccess>,
    /// 上次观察到的本机剪贴板序列号
    last_clip_seq: u32,
    /// 最近一次已同步的文本（避免两端来回回写）
    last_synced_clip: Option<String>,
    last_clip_poll: Instant,
    /// 最近一次收到远端剪贴板的时刻（用于短暂提示）
    clipboard_flash: Option<Instant>,
    /// 当前在远端处于按下状态的鼠标按键
    held_buttons: HashSet<MouseButton>,
    /// 当前在远端处于按下状态的键盘按键（保证按下与抬起成对发送）
    pressed_keys: HashMap<egui::Key, KeyCode>,
    /// 最近一次同步给远端的修饰键状态
    modifiers: ModState,
    /// 最近一次发送给远端的鼠标坐标（远端像素）
    last_mouse: Option<(i32, i32)>,
    /// 是否处于全屏显示
    fullscreen: bool,
}

impl SessionView {
    /// 基于已连接的会话创建视图，并启动帧解码线程。
    pub fn new(session: ClientSession, ctx: &egui::Context) -> Self {
        let info = session.info().clone();
        let local_clipboard = create_clipboard();
        let last_clip_seq = local_clipboard.sequence_number();
        Self {
            session,
            info,
            pipeline: FramePipeline::start(ctx.clone()),
            texture: None,
            texture_size: (0, 0),
            error: None,
            stats: SessionStats::new(Instant::now()),
            clipboard_sync: true,
            local_clipboard,
            last_clip_seq,
            last_synced_clip: None,
            last_clip_poll: Instant::now(),
            clipboard_flash: None,
            held_buttons: HashSet::new(),
            pressed_keys: HashMap::new(),
            modifiers: ModState::default(),
            last_mouse: None,
            fullscreen: false,
        }
    }

    /// 取走会话异常结束原因（若已断开则返回 `Some`）。
    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    /// 被控端主机名（用于顶部导航显示“正在控制 XXX”）。
    pub fn host_name(&self) -> &str {
        &self.info.hostname
    }

    /// 向被控端发送一个输入事件（发送失败只记录调试日志，由读线程负责上报断线）。
    fn send(&self, event: InputEvent) {
        if let Err(e) = self.session.send_input(&event) {
            log::debug!("发送输入事件失败: {e}");
        }
    }

    /// 后台轮询：消费会话事件、刷新纹理、结算统计、同步剪贴板。
    pub fn poll(&mut self, ctx: &egui::Context) {
        // 1. 消费会话事件
        loop {
            match self.session.events().try_recv() {
                Ok(ClientEvent::Frame(frame)) => {
                    self.stats.on_frame(frame.jpeg.len() as u64);
                    self.pipeline.submit(frame);
                }
                Ok(ClientEvent::Clipboard(text)) => {
                    if self.clipboard_sync {
                        let ok = self.local_clipboard.set_text(&text);
                        if ok {
                            // 记下序列号，防止本机轮询把刚写入的远端文本再发回去
                            self.last_clip_seq = self.local_clipboard.sequence_number();
                        }
                        self.last_synced_clip = Some(text);
                        self.clipboard_flash = Some(Instant::now());
                    }
                }
                Ok(ClientEvent::Latency(ms)) => self.stats.latency_ms = ms,
                Ok(ClientEvent::Disconnected(reason)) => {
                    if self.error.is_none() {
                        self.error = Some(reason);
                    }
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    if self.error.is_none() && !self.session.is_connected() {
                        self.error = Some("连接已断开".to_string());
                    }
                    break;
                }
            }
        }

        // 2. 取最新解码帧并上传纹理
        if let Some(decoded) = self.pipeline.take_latest() {
            self.texture_size = (decoded.width, decoded.height);
            match &mut self.texture {
                Some(tex) => tex.set(decoded.image, TextureOptions::LINEAR),
                None => {
                    self.texture =
                        Some(ctx.load_texture("restdesk-remote-frame", decoded.image, TextureOptions::LINEAR));
                }
            }
        }

        // 3. 统计刷新
        let now = Instant::now();
        self.stats.tick(now);

        // 4. 本机剪贴板变化 -> 发送到被控端（400ms 防抖）
        if now.saturating_duration_since(self.last_clip_poll) >= Duration::from_millis(400) {
            self.last_clip_poll = now;
            let seq = self.local_clipboard.sequence_number();
            if self.clipboard_sync {
                if seq != self.last_clip_seq {
                    self.last_clip_seq = seq;
                    if let Some(text) = self.local_clipboard.get_text() {
                        let is_echo = self.last_synced_clip.as_deref() == Some(text.as_str());
                        if !text.is_empty() && !is_echo {
                            if let Err(e) = self.session.send_clipboard(&text) {
                                log::debug!("发送剪贴板失败: {e}");
                            } else {
                                self.last_synced_clip = Some(text);
                            }
                        }
                    }
                }
            } else {
                // 关闭同步期间只跟随序列号，避免重新开启时误发旧内容
                self.last_clip_seq = seq;
            }
        }

        // 5. 画面静止时也保持定时重绘（刷新统计与剪贴板轮询）
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    /// 切换全屏（通知窗口层）。
    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    /// 把当前修饰键状态同步给远端（只在状态变化时发送）。
    fn sync_modifiers(&mut self, ctx: &egui::Context) {
        let m = ctx.input(|i| i.modifiers);
        let cur = ModState {
            ctrl: m.ctrl,
            shift: m.shift,
            alt: m.alt,
        };
        for (code, pressed) in modifier_changes(self.modifiers, cur) {
            self.send(InputEvent::Key { code, pressed });
        }
        self.modifiers = cur;
    }

    /// 画面失去键盘焦点时释放所有按下的键和鼠标按键，避免远端“卡键”。
    fn release_all(&mut self) {
        if self.pressed_keys.is_empty()
            && self.held_buttons.is_empty()
            && self.modifiers == ModState::default()
        {
            return;
        }
        // 先收集再发送，避免迭代器借用 self 与发送方法冲突
        let keys: Vec<KeyCode> = self.pressed_keys.drain().map(|(_, code)| code).collect();
        for code in keys {
            self.send(InputEvent::Key { code, pressed: false });
        }
        for (code, pressed) in modifier_changes(self.modifiers, ModState::default()) {
            if !pressed {
                self.send(InputEvent::Key { code, pressed: false });
            }
        }
        self.modifiers = ModState::default();
        let (x, y) = self.last_mouse.unwrap_or((0, 0));
        let buttons: Vec<MouseButton> = self.held_buttons.drain().collect();
        for button in buttons {
            self.send(InputEvent::MouseButton {
                button,
                pressed: false,
                x,
                y,
            });
        }
    }

    /// 绘制会话界面（工具条 + 远程画面），返回用户操作。
    pub fn show(&mut self, ui: &mut egui::Ui) -> SessionAction {
        let mut action = SessionAction::None;

        // ---------- 顶部工具条 ----------
        egui::Panel::top("restdesk-session-toolbar")
            .frame(
                Frame::NONE
                    .fill(colors::PANEL)
                    .inner_margin(Margin::symmetric(16, 8))
                    .stroke(egui::Stroke::new(1.0, colors::BORDER)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("● 已连接").color(colors::SUCCESS).strong());
                    ui.label(
                        RichText::new(format!("{}  ·  设备码 {}", self.info.hostname, self.info.device_id))
                            .strong(),
                    );
                    ui.separator();
                    ui.label(theme::muted(format!("{}×{}", self.texture_size.0, self.texture_size.1)));
                    ui.label(theme::muted(format!("{:.0} fps", self.stats.fps)));
                    ui.label(theme::muted(format!("{:.0} kbps", self.stats.kbps)));
                    ui.label(theme::muted(format!("延迟 {} ms", self.stats.latency_ms)));
                    if self
                        .clipboard_flash
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
                    {
                        ui.label(RichText::new("剪贴板已同步").color(colors::SUCCESS).small());
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(theme::danger_button("断开连接")).clicked() {
                            self.session.close();
                            action = SessionAction::Disconnect;
                        }
                        let full_label = if self.fullscreen { "退出全屏 (F11)" } else { "全屏 (F11)" };
                        if ui.button(full_label).clicked() {
                            self.toggle_fullscreen(ui.ctx());
                        }
                        ui.checkbox(&mut self.clipboard_sync, "剪贴板同步");
                    });
                });
            });

        // ---------- 中央远程画面 ----------
        let tex_id = self.texture.as_ref().map(|t| t.id());
        let (fw, fh) = self.texture_size;
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(colors::CANVAS))
            .show(ui, |ui| {
                let avail = ui.available_size();
                let (response, painter) = ui.allocate_painter(avail, egui::Sense::click_and_drag());
                let canvas_rect = response.rect;
                painter.rect_filled(canvas_rect, 0.0, colors::CANVAS);

                let Some(tex_id) = tex_id else {
                    painter.text(
                        canvas_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "正在等待远程画面…",
                        egui::FontId::proportional(18.0),
                        colors::MUTED,
                    );
                    return;
                };
                let img_rect = fit_rect(canvas_rect, fw, fh);
                painter.image(
                    tex_id,
                    img_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );

                // 点击画面后获取键盘焦点（有焦点才转发键盘事件）
                if response.clicked() || response.is_pointer_button_down_on() {
                    response.request_focus();
                }
                let has_focus = response.has_focus();

                // 鼠标移动
                let hover = response.hover_pos().or_else(|| response.interact_pointer_pos());
                if let Some(pos) = hover {
                    if let Some((rx, ry)) = map_pos_to_remote(pos, img_rect, fw, fh) {
                        if self.last_mouse != Some((rx, ry)) {
                            self.last_mouse = Some((rx, ry));
                            self.send(InputEvent::MouseMove { x: rx, y: ry });
                        }
                    }
                }

                // 鼠标按键 / 滚轮 / 键盘事件
                let events = ui.ctx().input(|i| i.events.clone());
                for event in events {
                    match event {
                        egui::Event::PointerButton {
                            pos,
                            button,
                            pressed,
                            ..
                        } => {
                            let Some(mb) = map_pointer_button(button) else {
                                continue;
                            };
                            if pressed {
                                if let Some((rx, ry)) = map_pos_to_remote(pos, img_rect, fw, fh) {
                                    self.held_buttons.insert(mb);
                                    self.last_mouse = Some((rx, ry));
                                    self.send(InputEvent::MouseButton {
                                        button: mb,
                                        pressed: true,
                                        x: rx,
                                        y: ry,
                                    });
                                }
                            } else if self.held_buttons.remove(&mb) {
                                // 抬起：即使指针已移出画面也必须在远端释放按键，坐标夹紧到画面边缘
                                let (rx, ry) = clamp_remote_pos(pos, img_rect, fw, fh);
                                self.last_mouse = Some((rx, ry));
                                self.send(InputEvent::MouseButton {
                                    button: mb,
                                    pressed: false,
                                    x: rx,
                                    y: ry,
                                });
                            }
                        }
                        egui::Event::MouseWheel { unit, delta, .. } => {
                            if response.hovered() || has_focus {
                                let d = wheel_to_delta(unit, delta.y);
                                if d != 0 {
                                    let pos = self.last_mouse.or_else(|| {
                                        response
                                            .hover_pos()
                                            .and_then(|p| map_pos_to_remote(p, img_rect, fw, fh))
                                    });
                                    if let Some((rx, ry)) = pos {
                                        self.send(InputEvent::MouseWheel { delta: d, x: rx, y: ry });
                                    }
                                }
                            }
                        }
                        egui::Event::Key {
                            key,
                            pressed,
                            repeat,
                            ..
                        } => {
                            // F11 由主控端本地处理（切换全屏），不转发到远端
                            if key == egui::Key::F11 && pressed && !repeat {
                                self.toggle_fullscreen(ui.ctx());
                                continue;
                            }
                            if !has_focus || repeat {
                                continue;
                            }
                            if pressed {
                                if let Some(code) = map_key(key) {
                                    self.pressed_keys.insert(key, code);
                                    self.send(InputEvent::Key { code, pressed: true });
                                }
                            } else if let Some(code) = self.pressed_keys.remove(&key) {
                                self.send(InputEvent::Key { code, pressed: false });
                            }
                        }
                        _ => {}
                    }
                }

                // 修饰键同步；焦点不在画面时释放全部按键，避免远端“卡键”
                if has_focus {
                    self.sync_modifiers(ui.ctx());
                } else {
                    self.release_all();
                }

                if has_focus {
                    painter.text(
                        Pos2::new(canvas_rect.center().x, canvas_rect.max.y - 12.0),
                        egui::Align2::CENTER_BOTTOM,
                        "已接管键鼠 · 按 F11 切换全屏",
                        egui::FontId::proportional(12.0),
                        Color32::from_rgba_unmultiplied(148, 163, 184, 150),
                    );
                }
            });

        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    fn canvas() -> Rect {
        Rect::from_min_size(pos2(0.0, 0.0), egui::vec2(800.0, 600.0))
    }

    #[test]
    fn 画面等比适配并居中() {
        // 宽屏画面：左右不留黑边，上下留黑边
        let r = fit_rect(canvas(), 1920, 1080);
        assert!((r.width() - 800.0).abs() < 0.01);
        assert!((r.height() - 450.0).abs() < 0.01);
        assert!((r.center().x - 400.0).abs() < 0.01);
        assert!((r.center().y - 300.0).abs() < 0.01);
        // 竖屏画面：上下撑满，左右留黑边
        let r = fit_rect(canvas(), 600, 1200);
        assert!((r.height() - 600.0).abs() < 0.01);
        assert!((r.width() - 300.0).abs() < 0.01);
        // 零尺寸不崩溃
        let r = fit_rect(canvas(), 0, 0);
        assert!(r.width().is_finite() && r.height().is_finite());
    }

    #[test]
    fn 坐标映射到远端像素() {
        let img = fit_rect(canvas(), 1920, 1080); // 800x450，位于 y=75..525
        // 左上角
        assert_eq!(map_pos_to_remote(pos2(img.min.x, img.min.y), img, 1920, 1080), Some((0, 0)));
        // 右下角像素（贴着右边界）
        let p = pos2(img.max.x - 0.01, img.max.y - 0.01);
        assert_eq!(map_pos_to_remote(p, img, 1920, 1080), Some((1919, 1079)));
        // 中心
        let c = img.center();
        assert_eq!(map_pos_to_remote(c, img, 1920, 1080), Some((960, 540)));
        // 画面外的黑边区域返回 None
        assert_eq!(map_pos_to_remote(pos2(10.0, 10.0), img, 1920, 1080), None);
        // 0 尺寸画面返回 None
        assert_eq!(map_pos_to_remote(img.center(), img, 0, 1080), None);
    }

    #[test]
    fn 画面外位置夹紧到边缘() {
        let img = fit_rect(canvas(), 1920, 1080);
        assert_eq!(clamp_remote_pos(pos2(-500.0, -500.0), img, 1920, 1080), (0, 0));
        assert_eq!(clamp_remote_pos(pos2(9999.0, 9999.0), img, 1920, 1080), (1919, 1079));
        // 零尺寸返回 (0, 0)
        assert_eq!(clamp_remote_pos(pos2(1.0, 1.0), img, 0, 0), (0, 0));
    }

    #[test]
    fn 滚轮增量换算为_wheel_delta_倍数() {
        assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Line, 1.0), 120);
        assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Line, -1.0), -120);
        assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Line, 3.0), 360);
        assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Point, 30.0), 120);
        assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Point, 15.0), 60);
        assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Page, -1.0), -360);
        assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Point, 0.5), 2);
    }

    #[test]
    fn 修饰键状态差异计算() {
        let none = ModState::default();
        let ctrl = ModState { ctrl: true, ..Default::default() };
        let ctrl_shift = ModState { ctrl: true, shift: true, ..Default::default() };

        assert!(modifier_changes(none, none).is_empty());
        assert_eq!(modifier_changes(none, ctrl), vec![(KeyCode::ControlLeft, true)]);
        assert_eq!(modifier_changes(ctrl, ctrl_shift), vec![(KeyCode::ShiftLeft, true)]);
        assert_eq!(
            modifier_changes(ctrl_shift, none),
            vec![(KeyCode::ControlLeft, false), (KeyCode::ShiftLeft, false)]
        );
        let alt = ModState { alt: true, ..Default::default() };
        assert_eq!(modifier_changes(none, alt), vec![(KeyCode::AltLeft, true)]);
    }

    #[test]
    fn 会话统计按秒结算帧率与码率() {
        let t0 = Instant::now();
        let mut stats = SessionStats::new(t0);
        // 不足 1 秒不结算
        stats.on_frame(10_000);
        stats.tick(t0 + Duration::from_millis(500));
        assert_eq!(stats.fps, 0.0);
        assert_eq!(stats.total_frames, 1);

        // 满 1 秒：2 帧共 20000 字节 -> 2 fps，160 kbps
        stats.on_frame(10_000);
        stats.tick(t0 + Duration::from_secs(1));
        assert!((stats.fps - 2.0).abs() < 1e-3);
        assert!((stats.kbps - 160.0).abs() < 1e-2);
        assert_eq!(stats.total_frames, 2);
        assert_eq!(stats.total_bytes, 20_000);

        // 下一个窗口重新计数
        stats.on_frame(5_000);
        stats.tick(t0 + Duration::from_secs(3)); // 经过 2 秒
        assert!((stats.fps - 0.5).abs() < 1e-3);
        assert!((stats.kbps - 20.0).abs() < 1e-2);
        assert_eq!(stats.total_frames, 3);
    }
}