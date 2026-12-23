//! 远程会话视图：显示远端画面、把本机鼠标键盘事件转发给被控端、双向同步剪贴板（文本与文件）、
//! 发送文件、开关隐私屏。
//!
//! 坐标约定：界面上的显示矩形（`img_rect`）按比例适配画布居中；
//! 鼠标位置按比例换算为被控端主屏像素坐标后发送。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, Frame, Margin, Pos2, Rect, RichText, TextureHandle, TextureOptions,
};
use restdesk_client::{ClientEvent, ClientSession, FileTransferUpdate};
use restdesk_platform::{ClipboardAccess, create_clipboard};
use restdesk_protocol::{InputEvent, KeyCode, MouseButton, SessionInfo};

use crate::file_dialog;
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

/// 计算文件列表签名（路径 + 大小 + 修改时间），用于判断剪贴板中的文件是否与上次已同步的一致，
/// 避免同一批文件被反复发送。
pub fn files_signature(files: &[PathBuf]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for path in files {
        path.hash(&mut hasher);
        if let Ok(meta) = std::fs::metadata(path) {
            meta.len().hash(&mut hasher);
            if let Ok(modified) = meta.modified() {
                if let Ok(d) = modified.duration_since(std::time::UNIX_EPOCH) {
                    d.as_nanos().hash(&mut hasher);
                }
            }
        }
    }
    format!("{:016x}", hasher.finish())
}

/// 判断路径是否可发送（普通文件），用于测试与剪贴板同步前的过滤。
pub fn is_sendable_file(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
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
// 文件传输进度行
// ============================================================

/// 工具条中展示的一行文件传输进度/结果。
struct TransferRow {
    update: FileTransferUpdate,
    /// 结束时刻（结束后保留一段时间再自动移除）
    done_at: Option<Instant>,
}

/// 已结束的文件传输行保留时长。
const TRANSFER_ROW_LINGER: Duration = Duration::from_secs(8);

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
    /// 是否请求开启隐私屏（以被控端回发确认的实际状态为准）
    privacy_requested: bool,
    /// 最近一次已同步到被控端剪贴板的文件列表签名（避免同一批文件重复发送）
    last_synced_files: Option<String>,
    /// 正在/最近发送的文件传输进度
    transfers: Vec<TransferRow>,
    /// 工具条上的短暂提示（文案 + 到期时间）
    notice: Option<(String, Instant)>,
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
            privacy_requested: false,
            last_synced_files: None,
            transfers: Vec::new(),
            notice: None,
        }
    }

    /// 在工具条上显示一条短暂提示（4 秒后自动消失）。
    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now() + Duration::from_secs(4)));
    }

    /// 在后台线程中发送多个文件到被控端（普通“发送文件”，不写入被控端剪贴板）。
    fn start_send_files(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        match self.session.send_files(paths, false) {
            Ok(ids) => {
                log::info!("开始发送 {} 个文件到被控端（传输编号 {:?}）", ids.len(), ids);
                self.set_notice(format!("开始发送 {} 个文件…", ids.len()));
            }
            Err(e) => {
                log::warn!("发送文件失败: {e}");
                self.set_notice(format!("发送文件失败：{e}"));
            }
        }
    }

    /// 本机剪贴板发生变化：优先按文件列表处理（复制文件 → 远程粘贴），否则按文本同步。
    fn sync_local_clipboard(&mut self) {
        let files = self.local_clipboard.get_files();
        if !files.is_empty() {
            let sig = files_signature(&files);
            if self.last_synced_files.as_deref() == Some(sig.as_str()) {
                return;
            }
            match self.session.send_files(&files, true) {
                Ok(ids) => {
                    log::info!(
                        "检测到本机复制了 {} 个文件，发送到被控端剪贴板（传输编号 {:?}）",
                        files.len(),
                        ids
                    );
                    self.last_synced_files = Some(sig);
                    self.last_synced_clip = None;
                    self.set_notice(format!(
                        "检测到复制的 {} 个文件，正在发送到被控端剪贴板（Ctrl+V 可粘贴）…",
                        files.len()
                    ));
                }
                Err(e) => {
                    log::warn!("发送剪贴板文件失败: {e}");
                    self.set_notice(format!("发送剪贴板文件失败：{e}"));
                }
            }
            return;
        }
        if let Some(text) = self.local_clipboard.get_text() {
            let is_echo = self.last_synced_clip.as_deref() == Some(text.as_str());
            if !text.is_empty() && !is_echo {
                if let Err(e) = self.session.send_clipboard(&text) {
                    log::debug!("发送剪贴板失败: {e}");
                } else {
                    self.last_synced_clip = Some(text);
                    self.last_synced_files = None;
                }
            }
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
                        // 本机剪贴板已被远端文本覆盖，之后再复制文件应视为新的文件列表
                        self.last_synced_files = None;
                        self.clipboard_flash = Some(Instant::now());
                    }
                }
                Ok(ClientEvent::Privacy(actual)) => {
                    // 以被控端回发的实际状态为准；请求开启却被回发关闭说明系统不支持
                    let requested = self.privacy_requested;
                    self.privacy_requested = actual;
                    if actual {
                        self.set_notice("已开启隐私屏：被控端本地屏幕已遮蔽");
                    } else if requested {
                        self.set_notice("被控端不支持隐私屏（需要 Windows 10 2004 及以上）");
                    } else {
                        self.set_notice("已关闭隐私屏");
                    }
                }
                Ok(ClientEvent::FileTransfer(update)) => {
                    if update.finished {
                        if update.ok {
                            log::info!(
                                "文件已发送到被控端：{} -> {}",
                                update.name,
                                update.remote_path.as_deref().unwrap_or("?")
                            );
                        } else {
                            log::warn!(
                                "文件发送失败：{} -> {}",
                                update.name,
                                update.error.as_deref().unwrap_or("未知错误")
                            );
                        }
                    }
                    let now_row = Instant::now();
                    if let Some(row) = self.transfers.iter_mut().find(|r| r.update.id == update.id) {
                        let finished = update.finished;
                        row.update = update;
                        if finished && row.done_at.is_none() {
                            row.done_at = Some(now_row);
                        }
                    } else {
                        let done_at = if update.finished { Some(now_row) } else { None };
                        self.transfers.push(TransferRow { update, done_at });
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

        // 3. 统计刷新；清理已结束并超过保留时长的文件传输行
        let now = Instant::now();
        self.stats.tick(now);
        self.transfers
            .retain(|row| row.done_at.map_or(true, |t| now.saturating_duration_since(t) < TRANSFER_ROW_LINGER));

        // 4. 本机剪贴板变化 -> 发送到被控端（400ms 防抖；优先文件列表，其次文本）
        if now.saturating_duration_since(self.last_clip_poll) >= Duration::from_millis(400) {
            self.last_clip_poll = now;
            let seq = self.local_clipboard.sequence_number();
            if self.clipboard_sync {
                if seq != self.last_clip_seq {
                    self.last_clip_seq = seq;
                    self.sync_local_clipboard();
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

        // 支持把文件直接拖进窗口发送到被控端
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            let files: Vec<PathBuf> = dropped.into_iter().filter(|p| is_sendable_file(p)).collect();
            if files.is_empty() {
                self.set_notice("拖入的内容中没有可发送的文件");
            } else {
                self.start_send_files(&files);
            }
        }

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
                    if let Some((text, until)) = &self.notice {
                        if Instant::now() < *until {
                            ui.label(RichText::new(text.clone()).color(colors::WARN).small());
                        }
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
                        if ui.button("发送文件").clicked() {
                            let paths = file_dialog::pick_files();
                            self.start_send_files(&paths);
                        }
                        let mut privacy = self.privacy_requested;
                        if ui.checkbox(&mut privacy, "隐私屏").changed() {
                            self.privacy_requested = privacy;
                            if let Err(e) = self.session.send_privacy(privacy) {
                                log::warn!("发送隐私屏指令失败: {e}");
                                self.set_notice(format!("发送隐私屏指令失败：{e}"));
                            }
                        }
                        ui.checkbox(&mut self.clipboard_sync, "剪贴板同步");
                    });
                });

                // 文件传输进度/结果列表（没有传输时隐藏）
                if !self.transfers.is_empty() {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(2.0);
                    for row in &self.transfers {
                        let u = &row.update;
                        ui.horizontal(|ui| {
                            if u.finished {
                                if u.ok {
                                    let dest = u.remote_path.clone().unwrap_or_default();
                                    ui.label(
                                        RichText::new(format!("√ {} 已发送到 {dest}", u.name))
                                            .color(colors::SUCCESS)
                                            .small(),
                                    );
                                } else {
                                    let err = u.error.clone().unwrap_or_else(|| "未知错误".to_string());
                                    ui.label(
                                        RichText::new(format!("× {} 发送失败：{err}", u.name))
                                            .color(colors::DANGER)
                                            .small(),
                                    );
                                }
                            } else {
                                let frac = if u.total == 0 {
                                    1.0
                                } else {
                                    (u.transferred as f32 / u.total as f32).clamp(0.0, 1.0)
                                };
                                ui.label(RichText::new(format!("↑ {}", u.name)).small());
                                ui.add(
                                    egui::ProgressBar::new(frac)
                                        .desired_width(160.0)
                                        .show_percentage(),
                                );
                                ui.label(
                                    theme::muted(format!(
                                        "{}/{}",
                                        theme::format_bytes(u.transferred),
                                        theme::format_bytes(u.total)
                                    ))
                                    .small(),
                                );
                            }
                        });
                    }
                }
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

    #[test]
    fn 文件列表签名稳定且随列表与文件变化() {
        let dir = std::env::temp_dir().join(format!("restdesk-sig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, b"hello").unwrap();
        std::fs::write(&b, b"world").unwrap();

        // 同一列表签名稳定
        let s1 = files_signature(&[a.clone(), b.clone()]);
        assert_eq!(s1, files_signature(&[a.clone(), b.clone()]));
        // 顺序、数量不同则签名不同
        assert_ne!(s1, files_signature(&[b.clone(), a.clone()]));
        assert_ne!(s1, files_signature(&[a.clone()]));
        assert_ne!(files_signature(&[]), s1);
        // 文件内容（大小）变化后签名变化
        std::fs::write(&a, b"hello world, longer content").unwrap();
        assert_ne!(s1, files_signature(&[a.clone(), b.clone()]));
        // 不存在的路径也能计算签名；is_sendable_file 仅接受普通文件
        let ghost = dir.join("不存在.bin");
        assert!(!is_sendable_file(&ghost));
        assert!(is_sendable_file(&a));
        assert!(!is_sendable_file(&dir));
        assert_eq!(files_signature(&[ghost.clone()]), files_signature(&[ghost]));

        let _ = std::fs::remove_dir_all(&dir);
    }
}