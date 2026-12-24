//! 远程会话视图：显示远端画面、转发键鼠与 Unicode 文本、双向同步剪贴板（文本/图片/文件）、
//! 上传文件与目录、下载远端文件、切换显示器、调整画质、开关隐私屏与锁定被控端键鼠。
//!
//! 坐标约定：界面上的显示矩形（`img_rect`）按比例适配画布居中；
//! 鼠标位置按比例换算为被控端当前显示器像素坐标后发送。

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, Frame, Margin, Pos2, Rect, RichText, TextureHandle, TextureOptions,
};
use restdesk_client::{ClientEvent, ClientSession, FileTransferUpdate, TransferDirection};
use restdesk_platform::{ClipboardAccess, create_clipboard};
use restdesk_protocol::{
    DirEntryInfo, DirResponse, DisplayInfo, InputEvent, KeyCode, KeyboardMode, MouseButton,
    PrivacyMode, RemoteFileEntry, SessionInfo, merged_display_info,
};

use crate::infra::file_dialog;
use crate::infra::keymap_egui::{map_key, map_pointer_button};
use crate::infra::logger;
use crate::session::manager::{self, FramePipeline};
use crate::session::port_forward::PortForwardBinding;
use crate::ui::theme::{self, colors};

/// 会话界面的操作结果（返回给主应用处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionAction {
    /// 无操作
    None,
    /// 用户主动断开
    Disconnect,
}

/// 画质预设：(名称, 帧率, JPEG 质量, 缩放百分比)。
pub const QUALITY_PRESETS: [(&str, u8, u8, u8); 4] = [
    ("流畅（省带宽）", 15, 55, 50),
    ("均衡", 20, 75, 75),
    ("高清", 30, 88, 100),
    ("原始画质", 30, 95, 100),
];

/// 根据当前参数匹配最接近的预设序号；没有完全相等时返回 1（均衡）。
pub fn preset_index(fps: u8, quality: u8, scale: u8) -> usize {
    QUALITY_PRESETS
        .iter()
        .position(|&(_, f, q, s)| f == fps && q == quality && s == scale)
        .unwrap_or(1)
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
pub fn map_pos_to_remote(
    pos: Pos2,
    img_rect: Rect,
    frame_w: u32,
    frame_h: u32,
) -> Option<(i32, i32)> {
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
    Some((
        x.clamp(0, frame_w as i32 - 1),
        y.clamp(0, frame_h as i32 - 1),
    ))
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
pub fn wheel_to_delta(unit: egui::MouseWheelUnit, delta_y: f32) -> i32 {
    let notches = match unit {
        egui::MouseWheelUnit::Line => delta_y,
        egui::MouseWheelUnit::Point => delta_y / 30.0,
        egui::MouseWheelUnit::Page => delta_y * 3.0,
    };
    (notches * 120.0).round() as i32
}

/// 需要同步给远端的修饰键状态（meta 表示 Win 键粘滞状态）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModState {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
}

impl ModState {
    /// 构造同步修饰键的协议事件。
    pub fn to_event(self) -> InputEvent {
        InputEvent::Modifiers {
            ctrl: self.ctrl,
            shift: self.shift,
            alt: self.alt,
            meta: self.meta,
        }
    }
}

/// 判断某个物理按键在“文本直传”开启且未按 Ctrl/Alt/Meta 时是否应交给 `Event::Text`
///（避免既发按键又发 Unicode 文本导致重复输入）。导航键、编辑键与功能键仍走按键事件。
pub fn is_text_input_key(key: egui::Key) -> bool {
    use egui::Key as K;
    if map_key(key).is_none() {
        return false;
    }
    !matches!(
        key,
        K::Escape
            | K::Tab
            | K::Enter
            | K::Backspace
            | K::Delete
            | K::Insert
            | K::Home
            | K::End
            | K::PageUp
            | K::PageDown
            | K::ArrowUp
            | K::ArrowDown
            | K::ArrowLeft
            | K::ArrowRight
            | K::F1
            | K::F2
            | K::F3
            | K::F4
            | K::F5
            | K::F6
            | K::F7
            | K::F8
            | K::F9
            | K::F10
            | K::F11
            | K::F12
            | K::SuperLeft
            | K::SuperRight
    )
}

/// 计算文件列表签名（路径 + 大小 + 修改时间），用于判断剪贴板中的文件是否与上次已同步的一致，
/// 避免同一批文件被反复发送。
pub fn files_signature(files: &[PathBuf]) -> String {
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

/// 图片字节签名（用于避免刚写入的远端图片又被传回远端）。
pub fn image_signature(png: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    png.hash(&mut hasher);
    hasher.finish()
}

/// 富文本剪贴板签名（HTML / RTF / 纯文本回退 / SVG / Excel XML），用于避免已同步的富文本又被传回被控端。
pub fn rich_signature(
    html: Option<&str>,
    rtf: Option<&str>,
    text: Option<&str>,
    svg: Option<&str>,
    excel_xml: Option<&str>,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    html.hash(&mut hasher);
    rtf.hash(&mut hasher);
    text.hash(&mut hasher);
    svg.hash(&mut hasher);
    excel_xml.hash(&mut hasher);
    hasher.finish()
}

/// 判断路径是否可发送（普通文件）。
pub fn is_sendable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
}

/// 判断路径是否可发送（普通文件或目录，目录会递归展开上传）。
pub fn is_sendable_path(path: &Path) -> bool {
    is_sendable_file(path) || path.is_dir()
}

/// 显示器下拉框中的展示文字。
pub fn display_label(d: &DisplayInfo) -> String {
    let name = if d.name.trim().is_empty() {
        format!("显示器 {}", d.index + 1)
    } else {
        d.name.clone()
    };
    let primary = if d.primary { " · 主屏" } else { "" };
    format!("{name}（{}×{}）{primary}", d.width, d.height)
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

/// 被控端剪贴板文件批次。
struct RemoteClipboardState {
    batch: u32,
    files: Vec<RemoteFileEntry>,
}

// ============================================================
// 会话视图
// ============================================================

/// 会话内文字聊天的一行消息。
struct ChatLine {
    /// true 表示本机（主控端）发出
    mine: bool,
    text: String,
}

/// 本地文件列表条目（双栏文件管理器左栏）。
#[derive(Debug, Clone)]
struct LocalEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size: u64,
    modified_ms: Option<u64>,
}

/// 列出本地目录内容：文件夹优先、按名称不区分大小写排序，可选过滤隐藏项。
fn list_local_dir(dir: &Path, show_hidden: bool) -> Result<Vec<LocalEntry>, String> {
    let reader = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    for item in reader.flatten() {
        let path = item.path();
        let name = item.file_name().to_string_lossy().to_string();
        let Ok(meta) = item.metadata() else {
            continue;
        };
        if !show_hidden && is_hidden_entry(&name, &meta) {
            continue;
        }
        let is_dir = meta.is_dir();
        let modified_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64);
        entries.push(LocalEntry {
            name,
            path,
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            modified_ms,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(entries)
}

/// 判断本地条目是否隐藏：以 `.` 开头，或 Windows 下带隐藏属性。
fn is_hidden_entry(name: &str, meta: &std::fs::Metadata) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        return meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0;
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// 当前用户主目录（优先 USERPROFILE，其次 HOME，最后当前目录）。
fn local_home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// 本地路径是否存在且为目录。
fn local_dir_exists(path: &Path) -> bool {
    path.is_dir()
}

/// 独立远程文件管理器的界面状态。
struct RemoteFileManager {
    /// 当前远端目录
    path: String,
    /// 被控端用户主目录
    home: String,
    /// 上级目录（根目录时为 None）
    parent: Option<String>,
    entries: Vec<DirEntryInfo>,
    /// 后退历史
    history: Vec<String>,
    /// 当前选中的远端条目完整路径
    selected: Option<String>,
    /// 是否显示隐藏文件
    show_hidden: bool,
    /// 是否正在输入新建文件夹名称
    new_folder: bool,
    new_folder_name: String,
    /// 是否已进入删除确认状态
    confirm_delete: bool,
    /// 是否正在输入重命名后的新名称
    rename: bool,
    rename_name: String,
    /// 地址栏输入内容
    path_input: String,
    /// 状态栏消息（文案，是否成功）
    status: Option<(String, bool)>,
    /// 当前本地目录（双栏左栏）
    local_dir: PathBuf,
    /// 本地上级目录（磁盘根目录时为 None）
    local_parent: Option<PathBuf>,
    /// 本地目录条目
    local_entries: Vec<LocalEntry>,
    /// 当前选中的本地条目完整路径
    local_selected: Option<PathBuf>,
    /// 本地是否显示隐藏文件
    local_show_hidden: bool,
    /// 本地地址栏输入内容
    local_path_input: String,
    /// 本地栏状态消息（文案，是否成功）
    local_status: Option<(String, bool)>,
}

impl RemoteFileManager {
    fn from_listing(resp: DirResponse) -> Self {
        let mut fm = Self {
            path: String::new(),
            home: resp.home.clone(),
            parent: None,
            entries: Vec::new(),
            history: Vec::new(),
            selected: None,
            show_hidden: false,
            new_folder: false,
            new_folder_name: String::new(),
            confirm_delete: false,
            rename: false,
            rename_name: String::new(),
            path_input: String::new(),
            status: None,
            local_dir: PathBuf::new(),
            local_parent: None,
            local_entries: Vec::new(),
            local_selected: None,
            local_show_hidden: false,
            local_path_input: String::new(),
            local_status: None,
        };
        fm.apply_listing(resp);
        fm.local_go(&local_home_dir());
        fm
    }

    /// 重新加载本地目录；失败时只更新本地栏状态栏。
    fn local_go(&mut self, dir: &Path) {
        match list_local_dir(dir, self.local_show_hidden) {
            Ok(entries) => {
                self.local_dir = dir.to_path_buf();
                self.local_parent = dir.parent().map(Path::to_path_buf);
                self.local_entries = entries;
                self.local_path_input = dir.display().to_string();
                self.local_selected = None;
                self.local_status = None;
            }
            Err(e) => {
                self.local_status = Some((format!("无法读取本地目录：{e}"), false));
            }
        }
    }

    /// 当前选中的本地条目。
    fn selected_local(&self) -> Option<&LocalEntry> {
        let selected = self.local_selected.as_ref()?;
        self.local_entries.iter().find(|e| &e.path == selected)
    }

    /// 设置本地栏状态消息。
    fn set_local_status(&mut self, text: impl Into<String>, ok: bool) {
        self.local_status = Some((text.into(), ok));
    }

    /// 应用一次目录列表响应，重置选择与确认状态。
    fn apply_listing(&mut self, resp: DirResponse) {
        self.path = resp.path.clone();
        if !resp.home.is_empty() {
            self.home = resp.home;
        }
        self.parent = resp.parent;
        self.entries = resp.entries;
        self.path_input = self.path.clone();
        self.selected = None;
        self.confirm_delete = false;
        self.new_folder = false;
        self.rename = false;
        self.rename_name.clear();
    }

    fn set_status(&mut self, text: impl Into<String>, ok: bool) {
        self.status = Some((text.into(), ok));
    }

    /// 根据“显示隐藏文件”开关过滤后的条目。
    fn visible_entries(&self) -> impl Iterator<Item = &DirEntryInfo> {
        self.entries
            .iter()
            .filter(move |e| self.show_hidden || !e.hidden)
    }

    fn selected_entry(&self) -> Option<&DirEntryInfo> {
        let selected = self.selected.as_deref()?;
        self.entries.iter().find(|e| e.path == selected)
    }
}

/// 文件管理器窗口内产生的操作（绘制结束后统一执行，避免借用冲突）。
enum FmAction {
    Back,
    Up,
    Home,
    Refresh,
    Go(String),
    CreateDir,
    AskRename,
    ConfirmRename,
    AskDelete,
    ConfirmDelete,
    Cancel,
    Download(String, bool),
    LocalGo(PathBuf),
    LocalUp,
    LocalHome,
    LocalRefresh,
    LocalUpload,
    LocalPickFiles,
    LocalPickFolder,
}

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
    /// 最近一次已同步的图片签名
    last_synced_image: Option<u64>,
    /// 最近一次已同步的富文本签名（HTML / RTF / 回退文本）
    last_synced_rich: Option<u64>,
    /// 最近一次已同步到剪贴板的文件列表签名
    last_synced_files: Option<String>,
    last_clip_poll: Instant,
    /// 最近一次收到远端剪贴板的时刻（用于短暂提示）
    clipboard_flash: Option<Instant>,
    /// 当前在远端处于按下状态的鼠标按键
    held_buttons: HashSet<MouseButton>,
    /// 当前在远端处于按下状态的键盘按键（保证按下与抬起成对发送）
    pressed_keys: HashMap<egui::Key, KeyCode>,
    /// 最近一次同步给远端的修饰键状态
    modifiers: ModState,
    /// Win 键粘滞开关（开启后在修饰键事件里始终带 meta=true）
    meta_sticky: bool,
    /// 键盘输入模式（1:1 传输 / 翻译模式 / 传统模式）
    keyboard_mode: KeyboardMode,
    /// 最近一次发送给远端的鼠标坐标（远端像素）
    last_mouse: Option<(i32, i32)>,
    /// 是否处于全屏显示
    fullscreen: bool,
    /// 是否请求开启隐私屏（以被控端回发确认的实际状态为准）
    privacy_requested: bool,
    /// 是否同时锁定被控端本机键鼠
    privacy_lock_input: bool,
    /// 被控端回发：本机键鼠是否实际已锁定
    privacy_input_locked: bool,
    /// 被控端回发的隐私屏说明
    privacy_message: Option<String>,
    /// 被控端显示器列表
    displays: Vec<DisplayInfo>,
    /// 当前采集的显示器序号
    current_display: u32,
    /// 当前画质参数
    fps: u8,
    quality: u8,
    scale: u8,
    /// 画质预设匹配序号
    preset: usize,
    /// 自适应画质（根据延迟/帧率自动微调 JPEG 质量）
    adaptive: bool,
    last_adaptive: Instant,
    /// 是否展开画质微调面板
    quality_panel: bool,
    /// 远端剪贴板文件批次
    remote_clipboard: Option<RemoteClipboardState>,
    /// 正在下载并准备写入本机剪贴板的传输编号
    pending_clipboard_dl: HashSet<u32>,
    /// 已完成等待写入本机剪贴板的本地路径
    pending_clipboard_paths: Vec<PathBuf>,
    /// 是否展开“下载远端文件”面板
    download_panel: bool,
    /// “下载远端文件”输入的远端绝对路径
    download_path: String,
    /// 正在/最近发送或下载的文件传输进度
    transfers: Vec<TransferRow>,
    /// 工具条上的短暂提示（文案 + 到期时间）
    notice: Option<(String, Instant)>,
    /// 独立远程文件管理器窗口状态（关闭时为 None）
    file_manager: Option<RemoteFileManager>,
    /// 只读模式：开启后仅观看，不向被控端发送任何键鼠/文本输入（参照 RustDesk Read-only）
    read_only: bool,
    /// 文字聊天窗口是否打开
    chat_open: bool,
    /// 聊天输入框内容
    chat_input: String,
    /// 聊天记录
    chat_log: Vec<ChatLine>,
    /// 聊天窗口关闭时收到的未读消息数
    chat_unread: usize,
    /// 端口转发窗口是否打开
    port_forward_open: bool,
    /// 端口转发输入的远端目标地址（`主机:端口`）
    port_forward_target: String,
    /// 端口转发输入的本地监听端口（留空自动选择）
    port_forward_local_port: String,
    /// 当前生效的本地端口转发
    port_forward_bindings: Vec<PortForwardBinding>,
    /// 端口转发错误提示
    port_forward_error: Option<String>,
}

impl SessionView {
    /// 基于已连接的会话创建视图，并启动帧解码线程。
    pub fn new(
        session: ClientSession,
        ctx: &egui::Context,
        keyboard_mode: KeyboardMode,
        privacy_lock_input: bool,
    ) -> Self {
        let info = session.info().clone();
        let local_clipboard = create_clipboard();
        let last_clip_seq = local_clipboard.sequence_number();
        let mut displays = info.displays.clone();
        if displays.is_empty() {
            displays.push(DisplayInfo {
                index: info.display_index,
                name: "显示器 1".to_string(),
                width: info.screen_width,
                height: info.screen_height,
                origin_x: 0,
                origin_y: 0,
                primary: true,
            });
        }
        // 下拉框末尾追加“全部显示器”合并视图（被控端按虚拟桌面坐标拼接）
        if let Some(merged) = merged_display_info(&displays) {
            displays.push(merged);
        }
        let fps = info.fps.clamp(1, 60);
        let quality = info.quality.clamp(10, 95);
        let current_display = info.display_index;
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
            last_synced_image: None,
            last_synced_rich: None,
            last_synced_files: None,
            last_clip_poll: Instant::now(),
            clipboard_flash: None,
            held_buttons: HashSet::new(),
            pressed_keys: HashMap::new(),
            modifiers: ModState::default(),
            meta_sticky: false,
            keyboard_mode,
            last_mouse: None,
            fullscreen: false,
            privacy_requested: false,
            privacy_lock_input,
            privacy_input_locked: false,
            privacy_message: None,
            current_display,
            displays,
            fps,
            quality,
            scale: 100,
            preset: preset_index(fps, quality, 100),
            adaptive: false,
            last_adaptive: Instant::now(),
            quality_panel: false,
            remote_clipboard: None,
            pending_clipboard_dl: HashSet::new(),
            pending_clipboard_paths: Vec::new(),
            download_panel: false,
            download_path: String::new(),
            transfers: Vec::new(),
            notice: None,
            file_manager: None,
            read_only: false,
            chat_open: false,
            chat_input: String::new(),
            chat_log: Vec::new(),
            chat_unread: 0,
            port_forward_open: false,
            port_forward_target: String::new(),
            port_forward_local_port: String::new(),
            port_forward_bindings: Vec::new(),
            port_forward_error: None,
        }
    }

    /// 在工具条上显示一条短暂提示（4 秒后自动消失）。
    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now() + Duration::from_secs(4)));
    }

    /// 在后台线程中发送多个文件/目录到被控端（普通“发送文件”，不写入被控端剪贴板）。
    fn start_send_files(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        match self.session.send_files(paths, false) {
            Ok(ids) => {
                log::info!(
                    "开始发送 {} 个条目到被控端（传输编号 {:?}）",
                    ids.len(),
                    ids
                );
                self.set_notice(format!("开始发送 {} 个文件/目录…", ids.len()));
            }
            Err(e) => {
                log::warn!("发送文件失败: {e}");
                self.set_notice(format!("发送文件失败：{e}"));
            }
        }
    }

    /// 本机剪贴板发生变化：优先按文件列表处理（复制文件/目录 → 远程粘贴），其次图片，最后文本。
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
                        "检测到本机复制了 {} 个文件/目录，发送到被控端剪贴板（传输编号 {:?}）",
                        files.len(),
                        ids
                    );
                    self.last_synced_files = Some(sig);
                    self.last_synced_clip = None;
                    self.last_synced_image = None;
                    self.last_synced_rich = None;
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
        if let Some(png) = self.local_clipboard.get_image_png() {
            let sig = image_signature(&png);
            if self.last_synced_image == Some(sig) {
                return;
            }
            match image::load_from_memory(&png) {
                Ok(img) => {
                    let (w, h) = (img.width(), img.height());
                    match self.session.send_clipboard_image(w, h, &png) {
                        Ok(()) => {
                            self.last_synced_image = Some(sig);
                            self.last_synced_clip = None;
                            self.last_synced_files = None;
                            self.last_synced_rich = None;
                            self.set_notice(format!("已同步本机剪贴板图片（{w}×{h}）"));
                        }
                        Err(e) => {
                            log::warn!("发送剪贴板图片失败: {e}");
                            self.set_notice(format!("发送剪贴板图片失败：{e}"));
                        }
                    }
                }
                Err(e) => log::debug!("本机剪贴板图片无法解码，跳过同步: {e}"),
            }
            return;
        }
        // 富文本（HTML / RTF / SVG / Excel XML）优先于纯文本，保留字体、颜色、链接、矢量图与表格格式
        let html = self.local_clipboard.get_html();
        let rtf = self.local_clipboard.get_rtf();
        let svg = self.local_clipboard.get_svg();
        let excel_xml = self.local_clipboard.get_excel_xml();
        let fallback_text = self.local_clipboard.get_text();
        if html.is_some() || rtf.is_some() || svg.is_some() || excel_xml.is_some() {
            let sig = rich_signature(
                html.as_deref(),
                rtf.as_deref(),
                fallback_text.as_deref(),
                svg.as_deref(),
                excel_xml.as_deref(),
            );
            if self.last_synced_rich == Some(sig) {
                return;
            }
            match self.session.send_clipboard_rich(
                html.as_deref(),
                rtf.as_deref(),
                fallback_text.as_deref(),
                svg.as_deref(),
                excel_xml.as_deref(),
            ) {
                Ok(()) => {
                    self.last_synced_rich = Some(sig);
                    self.last_synced_clip = fallback_text;
                    self.last_synced_files = None;
                    self.last_synced_image = None;
                    self.clipboard_flash = Some(Instant::now());
                    self.set_notice(if svg.is_some() {
                        "已同步本机剪贴板矢量图（SVG）"
                    } else if excel_xml.is_some() {
                        "已同步本机剪贴板表格（Excel XML）"
                    } else if html.is_some() {
                        "已同步本机剪贴板富文本（HTML）"
                    } else {
                        "已同步本机剪贴板富文本（RTF）"
                    });
                }
                Err(e) => log::debug!("发送富文本剪贴板失败: {e}"),
            }
            return;
        }
        if let Some(text) = fallback_text {
            let is_echo = self.last_synced_clip.as_deref() == Some(text.as_str());
            if !text.is_empty() && !is_echo {
                if let Err(e) = self.session.send_clipboard(&text) {
                    log::debug!("发送剪贴板失败: {e}");
                } else {
                    self.last_synced_clip = Some(text);
                    self.last_synced_files = None;
                    self.last_synced_image = None;
                    self.last_synced_rich = None;
                    self.clipboard_flash = Some(Instant::now());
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

    /// 直接向被控端发送一个输入事件（不受只读模式限制，仅用于释放按键等收尾操作）。
    fn send_raw(&self, event: InputEvent) {
        if let Err(e) = self.session.send_input(&event) {
            log::debug!("发送输入事件失败: {e}");
        }
    }

    /// 向被控端发送一个输入事件（只读模式下丢弃；发送失败只记录调试日志）。
    fn send(&self, event: InputEvent) {
        if self.read_only {
            return;
        }
        self.send_raw(event);
    }

    /// 打开文字聊天窗口并清除未读计数。
    fn open_chat(&mut self) {
        self.chat_open = true;
        self.chat_unread = 0;
    }

    /// 发送聊天输入框中的消息并记录到本地聊天记录。
    fn send_chat_message(&mut self) {
        let text = self.chat_input.clone();
        match self.session.send_chat(&text) {
            Ok(()) => {
                let clean = restdesk_protocol::ChatMsg::sanitize(&text).unwrap_or(text);
                self.chat_log.push(ChatLine {
                    mine: true,
                    text: clean,
                });
                if self.chat_log.len() > 500 {
                    self.chat_log.drain(..self.chat_log.len() - 500);
                }
                self.chat_input.clear();
            }
            Err(e) => self.set_notice(format!("发送聊天消息失败：{e}")),
        }
    }

    /// 绘制文字聊天窗口（参照 RustDesk 会话内文字聊天）。
    fn show_chat_window(&mut self, ctx: &egui::Context) {
        if !self.chat_open {
            return;
        }
        let mut open = true;
        let mut send = false;
        egui::Window::new("文字聊天")
            .open(&mut open)
            .default_size([440.0, 420.0])
            .min_size([320.0, 280.0])
            .resizable(true)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .max_height(310.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.chat_log.is_empty() {
                            ui.label(theme::muted("暂无消息"));
                        }
                        for line in &self.chat_log {
                            let (who, color) = if line.mine {
                                ("我", colors::PRIMARY)
                            } else {
                                ("对方", colors::SUCCESS)
                            };
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(format!("{who}：")).strong().color(color));
                                ui.label(&line.text);
                            });
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.chat_input)
                            .hint_text("输入消息，Enter 发送")
                            .desired_width((ui.available_width() - 70.0).max(160.0)),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.add(theme::primary_button("发送")).clicked() || enter {
                        send = true;
                    }
                });
            });
        if !open {
            self.chat_open = false;
        }
        if send {
            self.send_chat_message();
        }
    }

    /// 绘制端口转发窗口（参照 RustDesk 端口转发）。
    fn show_port_forward_window(&mut self, ctx: &egui::Context) {
        if !self.port_forward_open {
            return;
        }
        let mut open = true;
        let mut start = false;
        let mut stop_indices: Vec<usize> = Vec::new();
        egui::Window::new("端口转发")
            .open(&mut open)
            .default_size([480.0, 320.0])
            .min_size([380.0, 240.0])
            .resizable(true)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("远端目标");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.port_forward_target)
                            .hint_text("IP:端口，如 127.0.0.1:3389")
                            .desired_width(250.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("本地端口");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.port_forward_local_port)
                            .hint_text("留空自动选择")
                            .desired_width(100.0),
                    );
                    if ui.add(theme::primary_button("开始转发")).clicked() {
                        start = true;
                    }
                });
                if let Some(err) = &self.port_forward_error {
                    ui.label(RichText::new(err.clone()).color(colors::DANGER));
                }
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(190.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.port_forward_bindings.is_empty() {
                            ui.label(theme::muted("暂无端口转发"));
                        }
                        for (idx, binding) in self.port_forward_bindings.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(format!(
                                    "127.0.0.1:{} → {}",
                                    binding.local_port(),
                                    binding.target()
                                ));
                                if ui.button("停止").clicked() {
                                    stop_indices.push(idx);
                                }
                            });
                        }
                    });
            });
        if !open {
            self.port_forward_open = false;
        }
        for idx in stop_indices.into_iter().rev() {
            let mut binding = self.port_forward_bindings.remove(idx);
            binding.stop();
        }
        if start {
            self.start_port_forward();
        }
    }

    /// 根据窗口输入启动一条本地端口转发。
    fn start_port_forward(&mut self) {
        let target = self.port_forward_target.trim().to_string();
        if target.is_empty() {
            self.port_forward_error = Some("请输入被控端可达的目标地址（主机:端口）".to_string());
            return;
        }
        let port_text = self.port_forward_local_port.trim();
        let local_port = if port_text.is_empty() {
            0u16
        } else {
            match port_text.parse::<u16>() {
                Ok(p) => p,
                Err(_) => {
                    self.port_forward_error =
                        Some("本地端口必须是 0-65535 之间的整数（留空自动选择）".to_string());
                    return;
                }
            }
        };
        match PortForwardBinding::start(self.session.port_forward(), local_port, target.clone()) {
            Ok(binding) => {
                let port = binding.local_port();
                self.port_forward_bindings.push(binding);
                self.port_forward_error = None;
                self.set_notice(format!("端口转发已启动：127.0.0.1:{port} → {target}"));
            }
            Err(e) => {
                self.port_forward_error = Some(e);
            }
        }
    }

    /// 向被控端请求切换显示器。
    fn request_display(&mut self, index: u32) {
        if index == self.current_display {
            return;
        }
        match self.session.send_display(index) {
            Ok(()) => self.set_notice("正在切换显示器…"),
            Err(e) => {
                log::warn!("切换显示器失败: {e}");
                self.set_notice(format!("切换显示器失败：{e}"));
            }
        }
    }

    /// 把当前画质参数发送给被控端。
    fn apply_quality(&mut self) {
        self.fps = self.fps.clamp(1, 60);
        self.quality = self.quality.clamp(10, 95);
        self.scale = if self.scale == 0 {
            100
        } else {
            self.scale.clamp(25, 100)
        };
        self.preset = preset_index(self.fps, self.quality, self.scale);
        match self
            .session
            .send_quality(self.fps, self.quality, self.scale)
        {
            Ok(()) => self.set_notice(format!(
                "画质已调整：{} fps · 质量 {} · 缩放 {}%",
                self.fps, self.quality, self.scale
            )),
            Err(e) => {
                log::warn!("调整画质失败: {e}");
                self.set_notice(format!("调整画质失败：{e}"));
            }
        }
    }

    /// 发送隐私屏开关请求（同时携带是否锁定被控端本机键鼠）。
    fn request_privacy(&mut self, enabled: bool, lock_input: bool) {
        self.privacy_requested = enabled;
        self.privacy_lock_input = lock_input;
        if let Err(e) = self
            .session
            .send_privacy(enabled, lock_input, PrivacyMode::Auto)
        {
            log::warn!("发送隐私屏指令失败: {e}");
            self.set_notice(format!("发送隐私屏指令失败：{e}"));
        }
    }

    /// 下载指定远端绝对路径到本机接收目录。
    fn download_remote_path(&mut self, path: &str) {
        let save_dir = restdesk_platform::system::default_receive_dir();
        self.download_remote_path_to(path, &save_dir);
    }

    /// 下载指定远端绝对路径到指定本机目录。
    fn download_remote_path_to(&mut self, path: &str, save_dir: &Path) {
        let path = path.trim();
        if path.is_empty() {
            self.set_notice("请输入要下载的远端文件绝对路径");
            return;
        }
        match self
            .session
            .pull_remote_file(0, 0, Some(path.to_string()), save_dir, false)
        {
            Ok(id) => {
                log::info!(
                    "开始下载远端文件 {path}（传输编号 {id}）到 {}",
                    save_dir.display()
                );
                self.download_panel = false;
                self.set_notice(format!("开始下载远端文件：{path}"));
            }
            Err(e) => {
                log::warn!("下载远端文件失败: {e}");
                self.set_notice(format!("下载远端文件失败：{e}"));
            }
        }
    }

    /// 打开独立远程文件管理器窗口（首次打开时请求被控端主目录）。
    fn open_file_manager(&mut self) {
        if self.file_manager.is_some() {
            return;
        }
        match self.session.remote_home() {
            Ok(resp) => {
                log::info!("已打开远程文件管理器：{}", resp.path);
                self.file_manager = Some(RemoteFileManager::from_listing(resp));
            }
            Err(e) => {
                log::warn!("打开远程文件管理器失败: {e}");
                self.set_notice(format!("打开远程文件管理器失败：{e}"));
            }
        }
    }

    /// 加载指定远端目录；成功时替换列表，失败时仅更新窗口状态栏。
    fn fm_load(&mut self, path: &str, push_history: bool) {
        let previous = self.file_manager.as_ref().map(|f| f.path.clone());
        match self.session.list_remote_dir(path) {
            Ok(resp) => {
                if let Some(fm) = self.file_manager.as_mut() {
                    if push_history {
                        if let Some(prev) = previous {
                            if !prev.is_empty() && prev != resp.path {
                                fm.history.push(prev);
                            }
                        }
                    }
                    fm.apply_listing(resp);
                    fm.status = None;
                }
            }
            Err(e) => {
                log::warn!("打开远程目录失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("打开目录失败：{e}"), false);
                }
            }
        }
    }

    /// 返回上一级目录。
    fn fm_up(&mut self) {
        let Some(parent) = self.file_manager.as_ref().and_then(|f| f.parent.clone()) else {
            return;
        };
        self.fm_load(&parent, true);
    }

    /// 返回被控端主目录。
    fn fm_home(&mut self) {
        let previous = self.file_manager.as_ref().map(|f| f.path.clone());
        match self.session.remote_home() {
            Ok(resp) => {
                if let Some(fm) = self.file_manager.as_mut() {
                    if let Some(prev) = previous {
                        if !prev.is_empty() && prev != resp.path {
                            fm.history.push(prev);
                        }
                    }
                    fm.apply_listing(resp);
                    fm.status = None;
                }
            }
            Err(e) => {
                log::warn!("返回远程主目录失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("返回主目录失败：{e}"), false);
                }
            }
        }
    }

    /// 后退到历史目录。
    fn fm_back(&mut self) {
        let Some(target) = self
            .file_manager
            .as_ref()
            .and_then(|f| f.history.last().cloned())
        else {
            return;
        };
        match self.session.list_remote_dir(&target) {
            Ok(resp) => {
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.history.pop();
                    fm.apply_listing(resp);
                    fm.status = None;
                }
            }
            Err(e) => {
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("返回上级失败：{e}"), false);
                }
            }
        }
    }

    /// 刷新当前目录。
    fn fm_refresh(&mut self) {
        let Some(path) = self.file_manager.as_ref().map(|f| f.path.clone()) else {
            return;
        };
        self.fm_load(&path, false);
    }

    /// 在当前远端目录下新建文件夹。
    fn fm_create_dir(&mut self, name: &str) {
        let Some((current, target)) = self.file_manager.as_ref().map(|f| {
            (
                f.path.clone(),
                Path::new(&f.path)
                    .join(name.trim())
                    .to_string_lossy()
                    .to_string(),
            )
        }) else {
            return;
        };
        let name = name.trim().to_string();
        if name.is_empty() {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.set_status("请输入文件夹名称", false);
            }
            return;
        }
        match self.session.create_remote_dir(&target) {
            Ok(_) => {
                log::info!("已在被控端创建目录：{target}");
                self.fm_refresh_to(&current);
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.new_folder = false;
                    fm.new_folder_name.clear();
                    fm.selected = Some(target);
                    fm.set_status(format!("已创建文件夹：{name}"), true);
                }
            }
            Err(e) => {
                log::warn!("新建远端文件夹失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("新建文件夹失败：{e}"), false);
                }
            }
        }
    }

    /// 刷新指定目录但不清空调用方随后要设置的状态栏。
    fn fm_refresh_to(&mut self, path: &str) {
        if let Ok(resp) = self.session.list_remote_dir(path) {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.apply_listing(resp);
            }
        }
    }

    /// 重命名当前选中的远端条目。
    fn fm_rename_selected(&mut self, new_name: &str) {
        let Some((path, old_name, current)) = self.file_manager.as_ref().and_then(|f| {
            f.selected_entry()
                .map(|e| (e.path.clone(), e.name.clone(), f.path.clone()))
        }) else {
            return;
        };
        let name = new_name.trim().to_string();
        if name.is_empty() {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.set_status("请输入新名称", false);
            }
            return;
        }
        if name == old_name {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.rename = false;
                fm.rename_name.clear();
            }
            return;
        }
        match self.session.rename_remote_path(&path, &name) {
            Ok(resp) => {
                log::info!("已将远端条目重命名：{path} -> {name}");
                self.fm_refresh_to(&current);
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.rename = false;
                    fm.rename_name.clear();
                    fm.selected = Some(resp.path);
                    fm.set_status(format!("已重命名为：{name}"), true);
                }
            }
            Err(e) => {
                log::warn!("重命名远端条目失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("重命名失败：{e}"), false);
                }
            }
        }
    }

    /// 删除当前选中的远端文件或目录（界面已完成二次确认）。
    fn fm_delete_selected(&mut self) {
        let Some((path, name, current)) = self.file_manager.as_ref().and_then(|f| {
            f.selected_entry()
                .map(|e| (e.path.clone(), e.name.clone(), f.path.clone()))
        }) else {
            return;
        };
        match self.session.delete_remote_path(&path) {
            Ok(_) => {
                log::info!("已删除被控端条目：{path}");
                self.fm_refresh_to(&current);
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.confirm_delete = false;
                    fm.set_status(format!("已删除：{name}"), true);
                }
            }
            Err(e) => {
                log::warn!("删除远端条目失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.confirm_delete = false;
                    fm.set_status(format!("删除失败：{e}"), false);
                }
            }
        }
    }

    /// 文件管理器下载的保存目录：优先使用左栏当前本地目录，否则回退到接收目录。
    fn fm_download_target_dir(&self) -> PathBuf {
        self.file_manager
            .as_ref()
            .filter(|fm| !fm.local_dir.as_os_str().is_empty() && fm.local_dir.is_dir())
            .map(|fm| fm.local_dir.clone())
            .unwrap_or_else(restdesk_platform::system::default_receive_dir)
    }

    /// 从文件管理器下载选中文件到本机当前目录。
    fn fm_download(&mut self, path: &str) {
        let save_dir = self.fm_download_target_dir();
        self.download_remote_path_to(path, &save_dir);
        if let Some(fm) = self.file_manager.as_mut() {
            fm.set_status(format!("已开始下载到 {}", save_dir.display()), true);
            fm.local_go(&save_dir);
            fm.set_local_status(format!("已开始下载：{path}"), true);
        }
    }

    /// 从文件管理器下载选中的远端目录到本机接收目录（保留目录结构）。
    ///
    /// 先递归列出远端目录，再逐个文件发起下载；限制目录数与文件数，避免误选超大目录卡住界面。
    fn fm_download_dir(&mut self, path: &str) {
        const MAX_DIRS: usize = 64;
        const MAX_FILES: usize = 300;
        let root_name = Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(restdesk_protocol::filename::sanitize_file_name)
            .unwrap_or_else(|| "remote_dir".to_string());
        let save_root = self.fm_download_target_dir().join(root_name);
        let mut stack = vec![(path.to_string(), save_root.clone())];
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        let mut dirs = 0usize;
        let mut error: Option<String> = None;
        while let Some((remote, local)) = stack.pop() {
            if dirs >= MAX_DIRS || files.len() >= MAX_FILES {
                error = Some(format!(
                    "目录过大，已限制为最多 {MAX_DIRS} 个目录 / {MAX_FILES} 个文件"
                ));
                break;
            }
            dirs += 1;
            let resp = match self.session.list_remote_dir(&remote) {
                Ok(resp) => resp,
                Err(e) => {
                    error = Some(format!("列出目录失败：{e}"));
                    break;
                }
            };
            if let Err(e) = std::fs::create_dir_all(&local) {
                error = Some(format!("创建本机目录失败：{e}"));
                break;
            }
            for entry in resp.entries {
                let Some(safe_name) = restdesk_protocol::filename::sanitize_file_name(&entry.name)
                else {
                    continue;
                };
                let child_local = local.join(safe_name);
                if entry.is_dir {
                    stack.push((entry.path, child_local));
                } else if files.len() < MAX_FILES {
                    files.push((entry.path, local.clone()));
                } else {
                    error = Some(format!(
                        "文件数量超过上限 {MAX_FILES}，仅下载前 {MAX_FILES} 个文件"
                    ));
                    break;
                }
            }
        }
        let mut started = 0usize;
        let mut failed = 0usize;
        for (remote, local_dir) in &files {
            match self
                .session
                .pull_remote_file(0, 0, Some(remote.clone()), local_dir, false)
            {
                Ok(_) => started += 1,
                Err(e) => {
                    log::warn!("下载目录内文件失败 {remote}: {e}");
                    failed += 1;
                }
            }
        }
        let msg = match (&error, failed) {
            (Some(err), _) => format!("已开始下载 {started} 个文件（{err}）"),
            (None, 0) => format!("已开始下载 {started} 个文件到 {}", save_root.display()),
            (None, _) => format!("已开始下载 {started} 个文件，{failed} 个提交失败"),
        };
        self.set_notice(msg.clone());
        if let Some(fm) = self.file_manager.as_mut() {
            fm.set_status(msg, failed == 0 && error.is_none());
        }
        if failed == 0 && error.is_none() {
            self.fm_local_refresh();
        }
    }

    /// 从文件管理器选择本地文件上传到被控端当前所在目录。
    fn fm_send_local(&mut self) {
        let paths = file_dialog::pick_files();
        if paths.is_empty() {
            return;
        }
        self.fm_upload_paths(&paths);
    }

    /// 选择本地文件夹上传到被控端当前所在目录。
    fn fm_send_local_folder(&mut self) {
        let paths = file_dialog::pick_folder();
        if paths.is_empty() {
            return;
        }
        self.fm_upload_paths(&paths);
    }

    /// 上传左栏选中的本地条目到被控端当前目录。
    fn fm_upload_selected(&mut self) {
        let Some(path) = self
            .file_manager
            .as_ref()
            .and_then(|fm| fm.selected_local().map(|e| e.path.clone()))
        else {
            return;
        };
        self.fm_upload_paths(&[path]);
    }

    /// 把若干本地路径上传到被控端当前目录。
    fn fm_upload_paths(&mut self, paths: &[PathBuf]) {
        let Some(current) = self.file_manager.as_ref().map(|f| f.path.clone()) else {
            return;
        };
        match self.session.send_files_to(paths, &current, false) {
            Ok(ids) => {
                log::info!(
                    "开始上传 {} 个条目到被控端目录 {current}（传输编号 {:?}）",
                    ids.len(),
                    ids
                );
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("已上传 {} 个条目到当前目录", ids.len()), true);
                }
            }
            Err(e) => {
                log::warn!("上传文件到远端目录失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("上传失败：{e}"), false);
                }
            }
        }
    }

    /// 刷新本地栏当前目录。
    fn fm_local_refresh(&mut self) {
        if let Some(fm) = self.file_manager.as_mut() {
            let dir = if fm.local_dir.as_os_str().is_empty() {
                local_home_dir()
            } else {
                fm.local_dir.clone()
            };
            fm.local_go(&dir);
        }
    }

    /// 本地栏切换到指定目录。
    fn fm_local_go(&mut self, dir: &Path) {
        if !local_dir_exists(dir) {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.set_local_status(format!("目录不存在：{}", dir.display()), false);
            }
            return;
        }
        if let Some(fm) = self.file_manager.as_mut() {
            fm.local_go(dir);
        }
    }

    /// 本地栏返回上级目录。
    fn fm_local_up(&mut self) {
        let Some(parent) = self
            .file_manager
            .as_ref()
            .and_then(|fm| fm.local_parent.clone())
        else {
            return;
        };
        self.fm_local_go(&parent);
    }

    /// 本地栏回到用户主目录。
    fn fm_local_home(&mut self) {
        self.fm_local_go(&local_home_dir());
    }

    /// 绘制独立远程文件管理器窗口。
    fn show_file_manager(&mut self, ctx: &egui::Context) {
        let Some(mut fm) = self.file_manager.take() else {
            return;
        };
        let mut open = true;
        let mut actions: Vec<FmAction> = Vec::new();
        egui::Window::new("文件管理器")
            .open(&mut open)
            .default_size([1040.0, 620.0])
            .min_size([760.0, 420.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                // 第一行：历史导航、主页、刷新与地址栏
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(!fm.history.is_empty(), egui::Button::new("← 返回"))
                        .clicked()
                    {
                        actions.push(FmAction::Back);
                    }
                    if ui
                        .add_enabled(fm.parent.is_some(), egui::Button::new("↑ 上级"))
                        .clicked()
                    {
                        actions.push(FmAction::Up);
                    }
                    if ui.button("🏠 主目录").clicked() {
                        actions.push(FmAction::Home);
                    }
                    if ui.button("刷新").clicked() {
                        actions.push(FmAction::Refresh);
                    }
                    ui.separator();
                    ui.label(theme::muted("路径"));
                    let path_edit = ui.add(
                        egui::TextEdit::singleline(&mut fm.path_input)
                            .hint_text("被控端绝对路径")
                            .desired_width(360.0),
                    );
                    let enter =
                        path_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("跳转").clicked() || enter {
                        let path = fm.path_input.trim().to_string();
                        if !path.is_empty() && path != fm.path {
                            actions.push(FmAction::Go(path));
                        }
                    }
                });

                // 第二行：文件操作
                ui.horizontal_wrapped(|ui| {
                    if ui.button("新建文件夹").clicked() {
                        fm.new_folder = !fm.new_folder;
                        fm.new_folder_name.clear();
                        fm.confirm_delete = false;
                        fm.rename = false;
                    }
                    let selected = fm.selected_entry().map(|e| (e.path.clone(), e.is_dir));
                    if ui
                        .add_enabled(selected.is_some(), egui::Button::new("重命名"))
                        .clicked()
                    {
                        actions.push(FmAction::AskRename);
                    }
                    if !fm.confirm_delete {
                        if ui
                            .add_enabled(selected.is_some(), egui::Button::new("删除"))
                            .on_hover_text("删除选中的文件或文件夹")
                            .clicked()
                        {
                            actions.push(FmAction::AskDelete);
                        }
                    } else {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("确认删除").color(Color32::WHITE))
                                    .fill(colors::DANGER),
                            )
                            .clicked()
                        {
                            actions.push(FmAction::ConfirmDelete);
                        }
                        if ui.button("取消").clicked() {
                            actions.push(FmAction::Cancel);
                        }
                    }
                    if ui
                        .add_enabled(selected.is_some(), egui::Button::new("下载"))
                        .on_hover_text("保存到左栏当前本地目录")
                        .clicked()
                    {
                        if let Some((path, is_dir)) = selected {
                            actions.push(FmAction::Download(path, is_dir));
                        }
                    }
                    ui.separator();
                    ui.checkbox(&mut fm.show_hidden, "显示隐藏文件");
                });

                // 重命名输入行
                if fm.rename {
                    ui.horizontal(|ui| {
                        ui.label(theme::muted("新名称"));
                        let name_edit = ui.add(
                            egui::TextEdit::singleline(&mut fm.rename_name).desired_width(220.0),
                        );
                        let enter =
                            name_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.add(theme::primary_button("重命名")).clicked() || enter {
                            actions.push(FmAction::ConfirmRename);
                        }
                        if ui.button("取消").clicked() {
                            actions.push(FmAction::Cancel);
                        }
                    });
                }

                // 删除二次确认提示
                if fm.confirm_delete {
                    if let Some(entry) = fm.selected_entry() {
                        let warn = if entry.is_dir {
                            format!(
                                "确认递归删除目录“{}”及其全部内容？此操作不可撤销。",
                                entry.name
                            )
                        } else {
                            format!("确认删除文件“{}”？此操作不可撤销。", entry.name)
                        };
                        ui.label(RichText::new(warn).color(colors::DANGER));
                    }
                }

                // 新建文件夹输入行
                if fm.new_folder {
                    ui.horizontal(|ui| {
                        ui.label(theme::muted("文件夹名称"));
                        let name_edit = ui.add(
                            egui::TextEdit::singleline(&mut fm.new_folder_name)
                                .hint_text("例如 资料")
                                .desired_width(220.0),
                        );
                        let enter =
                            name_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.add(theme::primary_button("创建")).clicked() || enter {
                            actions.push(FmAction::CreateDir);
                        }
                        if ui.button("取消").clicked() {
                            actions.push(FmAction::Cancel);
                        }
                    });
                }

                // 状态栏
                if let Some((text, ok)) = &fm.status {
                    let color = if *ok { colors::SUCCESS } else { colors::DANGER };
                    ui.label(RichText::new(text).color(color).small());
                }

                ui.separator();

                // 双栏：左侧本机目录，右侧被控端目录（参照 RustDesk 文件管理器）
                ui.separator();
                ui.columns(2, |cols| {
                    // ---------- 左栏：本地 ----------
                    let ui = &mut cols[0];
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(fm.local_parent.is_some(), egui::Button::new("↑"))
                            .on_hover_text("上级目录")
                            .clicked()
                        {
                            actions.push(FmAction::LocalUp);
                        }
                        if ui.button("🏠").on_hover_text("主目录").clicked() {
                            actions.push(FmAction::LocalHome);
                        }
                        if ui.button("刷新").clicked() {
                            actions.push(FmAction::LocalRefresh);
                        }
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut fm.local_path_input)
                                .hint_text("本地路径")
                                .desired_width(ui.available_width()),
                        );
                        if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            let path = PathBuf::from(fm.local_path_input.trim());
                            if !path.as_os_str().is_empty() {
                                actions.push(FmAction::LocalGo(path));
                            }
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                fm.local_selected.is_some(),
                                egui::Button::new("上传选中 →"),
                            )
                            .clicked()
                        {
                            actions.push(FmAction::LocalUpload);
                        }
                        if ui.button("上传文件…").clicked() {
                            actions.push(FmAction::LocalPickFiles);
                        }
                        if ui.button("上传文件夹…").clicked() {
                            actions.push(FmAction::LocalPickFolder);
                        }
                        if ui.checkbox(&mut fm.local_show_hidden, "隐藏文件").changed() {
                            actions.push(FmAction::LocalRefresh);
                        }
                    });
                    if let Some((text, ok)) = &fm.local_status {
                        let color = if *ok { colors::SUCCESS } else { colors::DANGER };
                        ui.label(RichText::new(text).color(color).small());
                    }
                    egui::ScrollArea::vertical()
                        .id_salt("restdesk-local-file-scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("restdesk-local-file-grid")
                                .num_columns(2)
                                .striped(true)
                                .min_col_width(60.0)
                                .show(ui, |ui| {
                                    ui.strong("本地");
                                    ui.strong("大小");
                                    ui.end_row();
                                    if fm.local_parent.is_some() {
                                        if ui.selectable_label(false, "📁 ..").clicked() {
                                            actions.push(FmAction::LocalUp);
                                        }
                                        ui.label("--");
                                        ui.end_row();
                                    }
                                    let rows = fm.local_entries.clone();
                                    if rows.is_empty() {
                                        ui.label(theme::muted("（空目录）"));
                                        ui.label("");
                                        ui.end_row();
                                    }
                                    for entry in &rows {
                                        let is_selected = fm.local_selected.as_deref()
                                            == Some(entry.path.as_path());
                                        let icon = if entry.is_dir { "📁" } else { "📄" };
                                        let resp = ui
                                            .selectable_label(
                                                is_selected,
                                                format!("{icon} {}", entry.name),
                                            )
                                            .on_hover_text(format!(
                                                "{}\n修改时间：{}",
                                                entry.path.display(),
                                                entry
                                                    .modified_ms
                                                    .map(logger::format_file_time_ms)
                                                    .unwrap_or_else(|| "--".to_string())
                                            ));
                                        if resp.clicked() {
                                            fm.local_selected = Some(entry.path.clone());
                                        }
                                        if resp.double_clicked() && entry.is_dir {
                                            actions.push(FmAction::LocalGo(entry.path.clone()));
                                        }
                                        let size = if entry.is_dir {
                                            "--".to_string()
                                        } else {
                                            theme::format_bytes(entry.size)
                                        };
                                        ui.label(RichText::new(size).small());
                                        ui.end_row();
                                    }
                                });
                        });

                    // ---------- 右栏：被控端 ----------
                    let ui = &mut cols[1];
                    ui.horizontal(|ui| {
                        ui.strong("被控端");
                        ui.label(theme::muted(&fm.path));
                    });
                    egui::ScrollArea::vertical()
                        .id_salt("restdesk-remote-file-scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("restdesk-remote-file-grid")
                                .num_columns(3)
                                .striped(true)
                                .min_col_width(55.0)
                                .show(ui, |ui| {
                                    ui.strong("名称");
                                    ui.strong("修改时间");
                                    ui.strong("大小");
                                    ui.end_row();

                                    // “..” 返回上级条目
                                    if fm.parent.is_some() {
                                        if ui.selectable_label(false, "📁 ..").clicked() {
                                            actions.push(FmAction::Up);
                                        }
                                        ui.label("--");
                                        ui.label("--");
                                        ui.end_row();
                                    }

                                    let selected_path = fm.selected.clone();
                                    // 先复制可见条目，避免循环内修改选中状态时与不可变借用冲突
                                    let rows: Vec<DirEntryInfo> =
                                        fm.visible_entries().cloned().collect();
                                    if rows.is_empty() {
                                        ui.label(theme::muted("（空目录）"));
                                        ui.label("");
                                        ui.label("");
                                        ui.end_row();
                                    }
                                    for entry in &rows {
                                        let is_selected =
                                            selected_path.as_deref() == Some(entry.path.as_str());
                                        let icon = if entry.is_dir { "📁" } else { "📄" };
                                        let label = format!("{icon} {}", entry.name);
                                        let resp = ui
                                            .selectable_label(is_selected, label)
                                            .on_hover_text(&entry.path);
                                        if resp.clicked() {
                                            fm.selected = Some(entry.path.clone());
                                            fm.confirm_delete = false;
                                            fm.rename = false;
                                        }
                                        if resp.double_clicked() && entry.is_dir {
                                            actions.push(FmAction::Go(entry.path.clone()));
                                        }
                                        let modified =
                                            logger::format_file_time_ms(entry.modified_ms);
                                        ui.label(RichText::new(modified).small());
                                        let size = if entry.is_dir {
                                            "--".to_string()
                                        } else {
                                            theme::format_bytes(entry.size)
                                        };
                                        ui.label(RichText::new(size).small());
                                        ui.end_row();
                                    }
                                });
                        });
                });
            });

        if open {
            self.file_manager = Some(fm);
        }
        // 统一执行窗口内产生的操作
        for action in actions {
            if !open {
                break;
            }
            match action {
                FmAction::Back => self.fm_back(),
                FmAction::Up => self.fm_up(),
                FmAction::Home => self.fm_home(),
                FmAction::Refresh => self.fm_refresh(),
                FmAction::Go(path) => self.fm_load(&path, true),
                FmAction::CreateDir => {
                    let name = self
                        .file_manager
                        .as_ref()
                        .map(|f| f.new_folder_name.clone())
                        .unwrap_or_default();
                    self.fm_create_dir(&name);
                }
                FmAction::AskRename => {
                    if let Some(fm) = self.file_manager.as_mut() {
                        if let Some(entry_name) =
                            fm.selected_entry().map(|entry| entry.name.clone())
                        {
                            fm.rename = true;
                            fm.rename_name = entry_name;
                            fm.confirm_delete = false;
                            fm.new_folder = false;
                        }
                    }
                }
                FmAction::ConfirmRename => {
                    let name = self
                        .file_manager
                        .as_ref()
                        .map(|f| f.rename_name.clone())
                        .unwrap_or_default();
                    self.fm_rename_selected(&name);
                }
                FmAction::AskDelete => {
                    if let Some(fm) = self.file_manager.as_mut() {
                        fm.confirm_delete = true;
                        fm.new_folder = false;
                        fm.rename = false;
                    }
                }
                FmAction::ConfirmDelete => self.fm_delete_selected(),
                FmAction::Cancel => {
                    if let Some(fm) = self.file_manager.as_mut() {
                        fm.confirm_delete = false;
                        fm.new_folder = false;
                        fm.new_folder_name.clear();
                        fm.rename = false;
                        fm.rename_name.clear();
                    }
                }
                FmAction::Download(path, is_dir) => {
                    if is_dir {
                        self.fm_download_dir(&path);
                    } else {
                        self.fm_download(&path);
                    }
                }
                FmAction::LocalGo(dir) => self.fm_local_go(&dir),
                FmAction::LocalUp => self.fm_local_up(),
                FmAction::LocalHome => self.fm_local_home(),
                FmAction::LocalRefresh => self.fm_local_refresh(),
                FmAction::LocalUpload => self.fm_upload_selected(),
                FmAction::LocalPickFiles => self.fm_send_local(),
                FmAction::LocalPickFolder => self.fm_send_local_folder(),
            }
        }
    }

    /// 下载远端剪贴板批次中的单个文件到本机接收目录。
    fn pull_remote_clipboard_one(&mut self, batch: u32, index: u32) {
        let save_dir = restdesk_platform::system::default_receive_dir();
        match self
            .session
            .pull_remote_file(batch, index, None, &save_dir, false)
        {
            Ok(id) => {
                log::info!("开始下载远端剪贴板文件（批次 {batch} 第 {index} 项，传输编号 {id}）");
                self.set_notice(format!("开始下载远端文件（传输编号 {id}）…"));
            }
            Err(e) => {
                log::warn!("下载远端剪贴板文件失败: {e}");
                self.set_notice(format!("下载远端文件失败：{e}"));
            }
        }
    }

    /// 下载当前远端剪贴板中的全部文件到本机接收目录，完成后写入本机剪贴板。
    fn download_remote_clipboard_all(&mut self) {
        let Some(rc) = &self.remote_clipboard else {
            self.set_notice("远端剪贴板当前没有文件列表");
            return;
        };
        let batch = rc.batch;
        let files: Vec<RemoteFileEntry> = rc.files.clone();
        let save_dir = restdesk_platform::system::default_receive_dir();
        let mut ids = HashSet::new();
        let mut failed = 0usize;
        for (idx, entry) in files.iter().enumerate() {
            if entry.name.ends_with('/') || entry.name.ends_with('\\') {
                continue;
            }
            match self
                .session
                .pull_remote_file(batch, idx as u32, None, &save_dir, true)
            {
                Ok(id) => {
                    ids.insert(id);
                }
                Err(e) => {
                    failed += 1;
                    log::warn!("拉取远端剪贴板文件 {} 失败: {e}", entry.name);
                }
            }
        }
        if ids.is_empty() {
            self.set_notice("远端剪贴板中没有可下载的文件");
            return;
        }
        self.pending_clipboard_dl = ids.clone();
        self.pending_clipboard_paths.clear();
        self.set_notice(if failed == 0 {
            format!("正在从远端剪贴板下载 {} 个文件…", ids.len())
        } else {
            format!("正在下载 {} 个文件（{} 个拉取失败）…", ids.len(), failed)
        });
    }

    /// 后台轮询：消费会话事件、刷新纹理、结算统计、同步剪贴板、自适应画质。
    pub fn poll(&mut self, ctx: &egui::Context) {
        // 1. 消费会话事件
        loop {
            match self.session.events().try_recv() {
                Ok(ClientEvent::Frame(frame)) => {
                    self.stats.on_frame(frame.jpeg.len() as u64);
                    self.pipeline.submit(frame);
                }
                Ok(ClientEvent::Chat(text)) => {
                    self.chat_log.push(ChatLine {
                        mine: false,
                        text: text.clone(),
                    });
                    if self.chat_log.len() > 500 {
                        self.chat_log.drain(..self.chat_log.len() - 500);
                    }
                    if self.chat_open {
                        self.chat_unread = 0;
                    } else {
                        self.chat_unread += 1;
                    }
                    self.set_notice("收到被控端发来的聊天消息");
                }
                Ok(ClientEvent::Clipboard(text)) => {
                    if self.clipboard_sync {
                        let ok = self.local_clipboard.set_text(&text);
                        if ok {
                            self.last_clip_seq = self.local_clipboard.sequence_number();
                        }
                        self.last_synced_clip = Some(text);
                        self.last_synced_files = None;
                        self.last_synced_image = None;
                        self.last_synced_rich = None;
                        self.clipboard_flash = Some(Instant::now());
                    }
                }
                Ok(ClientEvent::ClipboardRich {
                    html,
                    rtf,
                    text,
                    svg,
                    excel_xml,
                }) => {
                    if self.clipboard_sync {
                        let ok = self.local_clipboard.set_rich_ext(
                            html.as_deref(),
                            rtf.as_deref(),
                            text.as_deref(),
                            svg.as_deref(),
                            excel_xml.as_deref(),
                        );
                        if ok {
                            self.last_clip_seq = self.local_clipboard.sequence_number();
                        }
                        self.last_synced_rich = Some(rich_signature(
                            html.as_deref(),
                            rtf.as_deref(),
                            text.as_deref(),
                            svg.as_deref(),
                            excel_xml.as_deref(),
                        ));
                        self.last_synced_clip = text;
                        self.last_synced_files = None;
                        self.last_synced_image = None;
                        self.record_clipboard_seq();
                        self.clipboard_flash = Some(Instant::now());
                        self.set_notice(if svg.is_some() {
                            "已同步被控端剪贴板矢量图（SVG）"
                        } else if excel_xml.is_some() {
                            "已同步被控端剪贴板表格（Excel XML）"
                        } else if html.is_some() {
                            "已同步被控端剪贴板富文本（HTML）"
                        } else {
                            "已同步被控端剪贴板富文本（RTF）"
                        });
                    }
                }
                Ok(ClientEvent::ClipboardImage { width, height, png }) => {
                    if self.clipboard_sync {
                        let ok = self.local_clipboard.set_image_png(&png);
                        if ok {
                            self.last_clip_seq = self.local_clipboard.sequence_number();
                        }
                        self.last_synced_image = Some(image_signature(&png));
                        self.last_synced_clip = None;
                        self.last_synced_files = None;
                        self.last_synced_rich = None;
                        self.record_clipboard_seq();
                        self.clipboard_flash = Some(Instant::now());
                        self.set_notice(format!("已同步被控端剪贴板图片（{width}×{height}）"));
                    }
                }
                Ok(ClientEvent::RemoteClipboardFiles { batch, files }) => {
                    if files.is_empty() {
                        self.remote_clipboard = None;
                    } else {
                        let n = files.len();
                        self.remote_clipboard = Some(RemoteClipboardState { batch, files });
                        self.set_notice(format!(
                            "被控端剪贴板有 {n} 个文件，点击“下载远端剪贴板文件”保存并写入本机剪贴板"
                        ));
                    }
                }
                Ok(ClientEvent::PrivacyState {
                    enabled,
                    input_locked,
                    message,
                }) => {
                    let requested = self.privacy_requested;
                    self.privacy_requested = enabled;
                    self.privacy_input_locked = input_locked;
                    self.privacy_message = if message.trim().is_empty() {
                        None
                    } else {
                        Some(message.clone())
                    };
                    if enabled {
                        if input_locked {
                            self.set_notice(
                                "已开启隐私屏并锁定被控端本机键鼠（被控端按 Ctrl+P 可解除）",
                            );
                        } else {
                            self.set_notice("已开启隐私屏：被控端本地屏幕已遮蔽");
                        }
                    } else if requested {
                        self.set_notice(if message.is_empty() {
                            "被控端不支持隐私屏（需要 Windows 10 2004 及以上）".to_string()
                        } else {
                            format!("隐私屏未开启：{message}")
                        });
                    } else {
                        self.set_notice("已关闭隐私屏");
                    }
                }
                Ok(ClientEvent::Privacy(actual)) => {
                    // 兼容旧事件：以被控端回发的实际状态为准
                    self.privacy_requested = actual;
                    if !actual {
                        self.privacy_input_locked = false;
                    }
                }
                Ok(ClientEvent::Display(info)) => {
                    self.current_display = info.index;
                    if let Some(existing) = self.displays.iter_mut().find(|d| d.index == info.index)
                    {
                        *existing = info.clone();
                    } else {
                        self.displays.push(info.clone());
                        self.displays
                            .sort_by_key(|d| (d.index, d.origin_x, d.origin_y));
                    }
                    // 切换显示器后旧画面尺寸不再适用，等待新显示器的首帧
                    self.texture = None;
                    self.texture_size = (0, 0);
                    self.last_mouse = None;
                    self.set_notice(format!("已切换显示器：{}", display_label(&info)));
                }
                Ok(ClientEvent::FileTransfer(update)) => {
                    if update.finished {
                        match (update.ok, update.direction) {
                            (true, TransferDirection::Upload) => log::info!(
                                "文件已发送到被控端：{} -> {}",
                                update.name,
                                update.remote_path.as_deref().unwrap_or("?")
                            ),
                            (true, TransferDirection::Download) => log::info!(
                                "已下载远端文件：{} -> {}",
                                update.name,
                                update
                                    .local_path
                                    .as_deref()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| "?".to_string())
                            ),
                            (false, _) => log::warn!(
                                "文件传输失败：{}（{}）",
                                update.name,
                                update.error.as_deref().unwrap_or("未知错误")
                            ),
                        }
                    }
                    // 远端剪贴板文件下载完成后统一写入本机剪贴板
                    if update.finished
                        && update.direction == TransferDirection::Download
                        && self.pending_clipboard_dl.remove(&update.id)
                    {
                        if update.ok {
                            if let Some(p) = &update.local_path {
                                self.pending_clipboard_paths.push(p.clone());
                            }
                        }
                        if self.pending_clipboard_dl.is_empty()
                            && !self.pending_clipboard_paths.is_empty()
                        {
                            let paths = std::mem::take(&mut self.pending_clipboard_paths);
                            if self.local_clipboard.set_files(&paths) {
                                self.record_clipboard_seq();
                                self.last_synced_files = Some(files_signature(&paths));
                                self.last_synced_clip = None;
                                self.last_synced_image = None;
                                self.last_synced_rich = None;
                            }
                            self.set_notice(format!(
                                "已从远端剪贴板保存 {} 个文件到本机并写入剪贴板",
                                paths.len()
                            ));
                        }
                    }
                    let now_row = Instant::now();
                    if let Some(row) = self.transfers.iter_mut().find(|r| r.update.id == update.id)
                    {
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
                    self.texture = Some(ctx.load_texture(
                        "restdesk-remote-frame",
                        decoded.image,
                        TextureOptions::LINEAR,
                    ));
                }
            }
        }

        // 3. 统计刷新；清理已结束并超过保留时长的文件传输行
        let now = Instant::now();
        self.stats.tick(now);
        self.transfers.retain(|row| {
            row.done_at.map_or(true, |t| {
                now.saturating_duration_since(t) < TRANSFER_ROW_LINGER
            })
        });

        // 4. 自适应画质：延迟偏高或帧率明显偏低时降低 JPEG 质量，网络良好时逐步恢复
        if self.adaptive
            && now.saturating_duration_since(self.last_adaptive) >= Duration::from_secs(3)
        {
            self.last_adaptive = now;
            let slow = self.stats.latency_ms > 150
                || (self.stats.fps > 0.0 && self.stats.fps < self.fps as f32 * 0.5);
            let good = self.stats.latency_ms > 0 && self.stats.latency_ms < 60;
            let old = self.quality;
            if slow && self.quality > 30 {
                self.quality = self.quality.saturating_sub(5).max(30);
            } else if good && self.quality < 92 {
                self.quality = (self.quality + 5).min(92);
            }
            if self.quality != old {
                self.preset = preset_index(self.fps, self.quality, self.scale);
                let _ = self
                    .session
                    .send_quality(self.fps, self.quality, self.scale);
            }
        }

        // 5. 本机剪贴板变化 -> 发送到被控端（400ms 防抖；优先文件列表，其次图片，最后文本）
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

        // 6. 画面静止时也保持定时重绘（刷新统计、自适应画质与剪贴板轮询）
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    /// 记录当前本机剪贴板序列号（刚由本端写入远端内容后调用，避免回传回声）。
    fn record_clipboard_seq(&mut self) {
        self.last_clip_seq = self.local_clipboard.sequence_number();
    }

    /// 切换全屏（通知窗口层）。
    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    /// 保存当前远端画面为 PNG 截图（参照 RustDesk 的截图/另存为）。
    fn save_screenshot(&mut self) {
        let Some(jpeg) = self.pipeline.latest_jpeg() else {
            self.set_notice("暂无远端画面可截图");
            return;
        };
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let default_name = format!("RustDeskLocal-{secs}.png");
        let Some(path) = file_dialog::pick_save_png(&default_name) else {
            return;
        };
        match manager::save_jpeg_as_png(&jpeg, &path) {
            Ok(()) => self.set_notice(format!("截图已保存：{}", path.display())),
            Err(e) => self.set_notice(format!("保存截图失败：{e}")),
        }
    }

    /// 把当前修饰键状态同步给远端（只在状态变化时发送，包含 Win 键粘滞状态）。
    fn sync_modifiers(&mut self, ctx: &egui::Context) {
        let m = ctx.input(|i| i.modifiers);
        let cur = ModState {
            ctrl: m.ctrl,
            shift: m.shift,
            alt: m.alt,
            meta: self.meta_sticky,
        };
        if cur != self.modifiers {
            self.send(cur.to_event());
            self.modifiers = cur;
        }
    }

    /// 画面失去键盘焦点时释放所有按下的键、鼠标按键与修饰键，避免远端“卡键”。
    fn release_all(&mut self) {
        if self.pressed_keys.is_empty()
            && self.held_buttons.is_empty()
            && self.modifiers == ModState::default()
        {
            return;
        }
        let keys: Vec<KeyCode> = self.pressed_keys.drain().map(|(_, code)| code).collect();
        for code in keys {
            // 释放按键时沿用当前键盘模式（避免切换模式后远端卡键，切换时也会先释放）
            self.send_raw(InputEvent::Key {
                code,
                pressed: false,
                mode: self.keyboard_mode,
            });
        }
        if self.modifiers != ModState::default() {
            self.send_raw(ModState::default().to_event());
        }
        self.modifiers = ModState::default();
        let (x, y) = self.last_mouse.unwrap_or((0, 0));
        let buttons: Vec<MouseButton> = self.held_buttons.drain().collect();
        for button in buttons {
            self.send_raw(InputEvent::MouseButton {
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

        // 支持把文件或目录直接拖进窗口发送到被控端
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            let files: Vec<PathBuf> = dropped
                .into_iter()
                .filter(|p| is_sendable_path(p))
                .collect();
            if files.is_empty() {
                self.set_notice("拖入的内容中没有可发送的文件或目录");
            } else {
                self.start_send_files(&files);
            }
        }

        // 工具条内的操作先暂存，绘制结束后统一执行，避免同时可变借用多个字段
        let mut quality_changed = false;
        let mut display_changed: Option<u32> = None;
        let mut privacy_change: Option<(bool, bool)> = None;
        let mut toggle_sticky_meta = false;
        let mut pull_one: Option<(u32, u32)> = None;
        let mut open_file_manager = false;

        // ---------- 顶部工具条 ----------
        egui::Panel::top("restdesk-session-toolbar")
            .frame(
                Frame::NONE
                    .fill(colors::PANEL)
                    .inner_margin(Margin::symmetric(14, 8))
                    .stroke(egui::Stroke::new(1.0, colors::BORDER)),
            )
            .show(ui, |ui| {
                // 第一行：连接状态、设备信息、显示器、画质、性能统计与断开/全屏
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("● 已连接").color(colors::SUCCESS).strong());
                    ui.label(
                        RichText::new(format!(
                            "{}  ·  设备码 {}",
                            self.info.hostname, self.info.device_id
                        ))
                        .strong(),
                    );
                    let enc_text = if self.session.is_encrypted() {
                        "帧级加密"
                    } else {
                        "明文传输"
                    };
                    let enc_color = if self.session.is_encrypted() {
                        colors::SUCCESS
                    } else {
                        colors::WARN
                    };
                    ui.label(RichText::new(enc_text).color(enc_color).small());
                    ui.separator();

                    // 显示器下拉框
                    let displays = self.displays.clone();
                    let cur_label = displays
                        .iter()
                        .find(|d| d.index == self.current_display)
                        .map(display_label)
                        .unwrap_or_else(|| format!("显示器 {}", self.current_display + 1));
                    let mut sel = self.current_display;
                    egui::ComboBox::from_id_salt("restdesk-display-combo")
                        .selected_text(cur_label)
                        .width(210.0)
                        .show_ui(ui, |ui| {
                            for d in &displays {
                                ui.selectable_value(&mut sel, d.index, display_label(d));
                            }
                        });
                    if sel != self.current_display {
                        display_changed = Some(sel);
                    }

                    // 画质预设下拉框
                    let mut preset = self.preset;
                    egui::ComboBox::from_id_salt("restdesk-quality-preset")
                        .selected_text(QUALITY_PRESETS[preset.min(QUALITY_PRESETS.len() - 1)].0)
                        .width(130.0)
                        .show_ui(ui, |ui| {
                            for (i, &(name, _, _, _)) in QUALITY_PRESETS.iter().enumerate() {
                                if ui.selectable_value(&mut preset, i, name).clicked() {
                                    let (_, f, q, s) = QUALITY_PRESETS[i];
                                    self.fps = f;
                                    self.quality = q;
                                    self.scale = s;
                                    quality_changed = true;
                                }
                            }
                        });
                    self.preset = preset;
                    if ui
                        .selectable_label(self.quality_panel, "画质微调")
                        .clicked()
                    {
                        self.quality_panel = !self.quality_panel;
                    }
                    let mut adaptive = self.adaptive;
                    if ui.checkbox(&mut adaptive, "自适应").changed() {
                        self.adaptive = adaptive;
                        self.last_adaptive = Instant::now();
                    }

                    ui.separator();
                    ui.label(theme::muted(format!(
                        "{}×{}",
                        self.texture_size.0, self.texture_size.1
                    )));
                    ui.label(theme::muted(format!("{}×{}", self.fps, self.quality)));
                    ui.label(theme::muted(format!("缩放 {}%", self.scale)));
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
                        let full_label = if self.fullscreen {
                            "退出全屏 (F11)"
                        } else {
                            "全屏 (F11)"
                        };
                        if ui.button(full_label).clicked() {
                            self.toggle_fullscreen(ui.ctx());
                        }
                        if ui.button("截图").clicked() {
                            self.save_screenshot();
                        }
                    });
                });

                // 第二行：隐私屏、剪贴板、文本直传、Win 键与文件传输入口
                ui.horizontal_wrapped(|ui| {
                    let mut privacy = self.privacy_requested;
                    let mut lock_input = self.privacy_lock_input;
                    let privacy_resp = ui.checkbox(&mut privacy, "隐私屏");
                    if privacy_resp.changed() {
                        privacy_change = Some((privacy, lock_input && privacy));
                    }
                    let lock_resp = ui.add_enabled(
                        privacy,
                        egui::Checkbox::new(&mut lock_input, "锁定被控端键鼠"),
                    );
                    if lock_resp.changed() {
                        privacy_change = Some((privacy, lock_input));
                    }
                    if self.privacy_input_locked {
                        ui.label(
                            RichText::new("被控端键鼠已锁定（Ctrl+P 解除）")
                                .color(colors::WARN)
                                .small(),
                        );
                    } else if let Some(msg) = &self.privacy_message {
                        if self.privacy_requested {
                            ui.label(theme::muted(msg.clone()).small());
                        }
                    }
                    ui.separator();
                    ui.checkbox(&mut self.clipboard_sync, "剪贴板同步");
                    let mut mode_changed = false;
                    egui::ComboBox::from_id_salt("restdesk-session-kb-mode")
                        .selected_text(self.keyboard_mode.zh_name())
                        .width(96.0)
                        .show_ui(ui, |ui| {
                            for mode in KeyboardMode::ALL {
                                if ui
                                    .selectable_value(&mut self.keyboard_mode, mode, mode.zh_name())
                                    .changed()
                                {
                                    mode_changed = true;
                                }
                            }
                        });
                    theme::help_icon(
                        ui,
                        "键盘模式：1:1 传输按被控端布局映射物理键位；翻译模式直接发送本机生成的 Unicode 字符；传统模式发送虚拟键码。",
                    );
                    if mode_changed {
                        self.release_all();
                        self.last_mouse = None;
                    }
                    if ui
                        .selectable_label(self.meta_sticky, "Win 键")
                        .on_hover_text(
                            "粘滞 Win 键：开启后组合键会带上 Win 键，例如 Win+R；再次点击关闭",
                        )
                        .clicked()
                    {
                        toggle_sticky_meta = true;
                    }
                    ui.separator();
                    let ro = ui
                        .checkbox(&mut self.read_only, "只读")
                        .on_hover_text("仅观看，不发送键鼠与文本输入");
                    if ro.changed() {
                        // 切换模式时释放远端可能残留的按键状态，避免卡键
                        self.release_all();
                        self.last_mouse = None;
                        if self.read_only {
                            self.set_notice("已进入只读模式：仅观看，不发送键鼠输入");
                        } else {
                            self.set_notice("已退出只读模式：可正常控制被控端");
                        }
                    }
                    let chat_label = if self.chat_unread > 0 {
                        format!("聊天 ({})", self.chat_unread)
                    } else {
                        "聊天".to_string()
                    };
                    if ui.button(chat_label).clicked() {
                        self.open_chat();
                    }
                    ui.separator();
                    if ui.button("发送文件").clicked() {
                        let paths = file_dialog::pick_files();
                        self.start_send_files(&paths);
                    }
                    if ui.button("发送目录").clicked() {
                        let paths = file_dialog::pick_folder();
                        self.start_send_files(&paths);
                    }
                    if ui
                        .button("文件管理器")
                        .on_hover_text("文件管理器")
                        .clicked()
                    {
                        open_file_manager = true;
                    }
                    if ui.button("端口转发").on_hover_text("端口转发").clicked() {
                        self.port_forward_open = true;
                    }
                    let path_label = if self.download_panel {
                        "收起远端下载"
                    } else {
                        "下载远端文件"
                    };
                    if ui.button(path_label).clicked() {
                        self.download_panel = !self.download_panel;
                    }
                    let remote_count = self
                        .remote_clipboard
                        .as_ref()
                        .map(|r| r.files.len())
                        .unwrap_or(0);
                    let pull_label = format!("下载远端剪贴板文件 ({remote_count})");
                    if ui
                        .add_enabled(remote_count > 0, egui::Button::new(pull_label))
                        .clicked()
                    {
                        self.download_remote_clipboard_all();
                    }
                });

                // 画质微调面板（按需展开）
                if self.quality_panel {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(theme::muted("帧率"));
                        ui.add(egui::Slider::new(&mut self.fps, 5..=60).suffix(" fps"));
                        ui.label(theme::muted("JPEG 质量"));
                        ui.add(egui::Slider::new(&mut self.quality, 10..=95));
                        ui.label(theme::muted("缩放"));
                        ui.add(egui::Slider::new(&mut self.scale, 25..=100).suffix("%"));
                        if ui.add(theme::primary_button("应用画质")).clicked() {
                            quality_changed = true;
                        }
                    });
                }

                // 下载远端文件面板（按需展开）
                if self.download_panel {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(theme::muted("远端文件路径："));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.download_path)
                                .hint_text("例如 C:\\Users\\Public\\报告.pdf")
                                .desired_width(340.0),
                        );
                        if ui.add(theme::primary_button("下载到本机")).clicked() {
                            let p = self.download_path.clone();
                            self.download_remote_path(&p);
                        }
                        ui.label(
                            theme::muted(format!(
                                "保存到：{}",
                                restdesk_platform::system::default_receive_dir().display()
                            ))
                            .small(),
                        );
                    });
                }

                // 远端剪贴板文件列表（最多展示前 20 项）
                if let Some(rc) = &self.remote_clipboard {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("远端剪贴板文件（批次 {}）", rc.batch))
                                .strong()
                                .small(),
                        );
                        for (i, f) in rc.files.iter().take(20).enumerate() {
                            if f.name.ends_with('/') || f.name.ends_with('\\') {
                                ui.label(theme::muted(format!("{}（目录）", f.name)).small());
                            } else {
                                ui.label(
                                    theme::muted(format!(
                                        "{} ({})",
                                        f.name,
                                        theme::format_bytes(f.size)
                                    ))
                                    .small(),
                                );
                                if ui.small_button("下载").clicked() {
                                    pull_one = Some((rc.batch, i as u32));
                                }
                            }
                        }
                    });
                }

                // 文件传输进度/结果列表（没有传输时隐藏）
                if !self.transfers.is_empty() {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.add_space(2.0);
                    let mut cancel_id: Option<u32> = None;
                    for row in &self.transfers {
                        let u = &row.update;
                        let arrow = match u.direction {
                            TransferDirection::Upload => "↑",
                            TransferDirection::Download => "↓",
                        };
                        ui.horizontal(|ui| {
                            if u.finished {
                                if u.ok {
                                    let dest = match u.direction {
                                        TransferDirection::Upload => {
                                            u.remote_path.clone().unwrap_or_default()
                                        }
                                        TransferDirection::Download => u
                                            .local_path
                                            .as_deref()
                                            .map(|p| p.display().to_string())
                                            .unwrap_or_default(),
                                    };
                                    let verb = match u.direction {
                                        TransferDirection::Upload => "已发送到",
                                        TransferDirection::Download => "已保存到",
                                    };
                                    ui.label(
                                        RichText::new(format!("√ {} {} {dest}", u.name, verb))
                                            .color(colors::SUCCESS)
                                            .small(),
                                    );
                                } else {
                                    let err =
                                        u.error.clone().unwrap_or_else(|| "未知错误".to_string());
                                    ui.label(
                                        RichText::new(format!("× {} 传输失败：{err}", u.name))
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
                                ui.label(RichText::new(format!("{arrow} {}", u.name)).small());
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
                                if ui.small_button("取消").clicked() {
                                    cancel_id = Some(u.id);
                                }
                            }
                        });
                    }
                    if let Some(id) = cancel_id {
                        match self.session.cancel_transfer(id) {
                            Ok(()) => self.set_notice(format!("已请求取消传输 #{id}")),
                            Err(e) => self.set_notice(format!("取消传输失败：{e}")),
                        }
                    }
                }
            });

        // 应用工具条中暂存的操作
        if let Some((enabled, lock)) = privacy_change {
            self.request_privacy(enabled, lock);
        }
        if toggle_sticky_meta {
            self.meta_sticky = !self.meta_sticky;
            self.set_notice(if self.meta_sticky {
                "Win 键已粘滞：点击远端画面后按其它键即可组成 Win 组合键"
            } else {
                "Win 键粘滞已关闭"
            });
        }
        if let Some(index) = display_changed {
            self.request_display(index);
        }
        if quality_changed {
            self.apply_quality();
        }
        if let Some((batch, index)) = pull_one {
            self.pull_remote_clipboard_one(batch, index);
        }
        if open_file_manager {
            self.open_file_manager();
        }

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
                let hover = response
                    .hover_pos()
                    .or_else(|| response.interact_pointer_pos());
                if let Some(pos) = hover {
                    if let Some((rx, ry)) = map_pos_to_remote(pos, img_rect, fw, fh) {
                        if self.last_mouse != Some((rx, ry)) {
                            self.last_mouse = Some((rx, ry));
                            self.send(InputEvent::MouseMove { x: rx, y: ry });
                        }
                    }
                }

                // 鼠标按键 / 滚轮 / 键盘 / 文本事件
                let (events, mods) = ui.ctx().input(|i| (i.events.clone(), i.modifiers));
                let text_passthrough = self.keyboard_mode == KeyboardMode::Translate
                    && !mods.ctrl
                    && !mods.alt
                    && !self.meta_sticky;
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
                                        self.send(InputEvent::MouseWheel {
                                            delta: d,
                                            x: rx,
                                            y: ry,
                                        });
                                    }
                                }
                            }
                        }
                        egui::Event::Text(text) => {
                            // Unicode / 输入法文本直传：绕开主控端键盘布局与输入法，直接注入字符
                            if has_focus
                                && self.keyboard_mode == KeyboardMode::Translate
                                && !text.is_empty()
                                && !mods.ctrl
                                && !mods.alt
                                && !self.meta_sticky
                            {
                                self.send(InputEvent::Text { text });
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
                            // 全屏时 Esc 退出全屏，不转发到远端
                            if key == egui::Key::Escape && pressed && self.fullscreen && !repeat {
                                self.toggle_fullscreen(ui.ctx());
                                continue;
                            }
                            if !has_focus || repeat {
                                continue;
                            }
                            if pressed {
                                // 文本直传开启且未按 Ctrl/Alt 时，可打印字符交给 Event::Text，避免重复输入
                                if text_passthrough && is_text_input_key(key) {
                                    continue;
                                }
                                if let Some(code) = map_key(key) {
                                    self.pressed_keys.insert(key, code);
                                    self.send(InputEvent::Key {
                                        code,
                                        pressed: true,
                                        mode: self.keyboard_mode,
                                    });
                                }
                            } else if let Some(code) = self.pressed_keys.remove(&key) {
                                self.send(InputEvent::Key {
                                    code,
                                    pressed: false,
                                    mode: self.keyboard_mode,
                                });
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
                    let hint = if self.read_only {
                        "只读模式：仅观看画面，不发送键鼠输入 · F11 全屏".to_string()
                    } else {
                        format!(
                            "已接管键鼠 · 键盘模式: {} · Win 键: {} · F11 全屏",
                            self.keyboard_mode.zh_name(),
                            if self.meta_sticky { "粘滞" } else { "关" }
                        )
                    };
                    painter.text(
                        Pos2::new(canvas_rect.center().x, canvas_rect.max.y - 12.0),
                        egui::Align2::CENTER_BOTTOM,
                        hint,
                        egui::FontId::proportional(12.0),
                        Color32::from_rgba_unmultiplied(148, 163, 184, 150),
                    );
                }
            });

        // 独立远程文件管理器窗口（打开时显示在远程画面之上）
        self.show_file_manager(ui.ctx());
        // 文字聊天窗口
        self.show_chat_window(ui.ctx());
        self.show_port_forward_window(ui.ctx());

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
        let r = fit_rect(canvas(), 1920, 1080);
        assert!((r.width() - 800.0).abs() < 0.01);
        assert!((r.height() - 450.0).abs() < 0.01);
        assert!((r.center().x - 400.0).abs() < 0.01);
        assert!((r.center().y - 300.0).abs() < 0.01);
        let r = fit_rect(canvas(), 600, 1200);
        assert!((r.height() - 600.0).abs() < 0.01);
        assert!((r.width() - 300.0).abs() < 0.01);
        let r = fit_rect(canvas(), 0, 0);
        assert!(r.width().is_finite() && r.height().is_finite());
    }

    #[test]
    fn 坐标映射到远端像素() {
        let img = fit_rect(canvas(), 1920, 1080);
        assert_eq!(
            map_pos_to_remote(pos2(img.min.x, img.min.y), img, 1920, 1080),
            Some((0, 0))
        );
        let p = pos2(img.max.x - 0.01, img.max.y - 0.01);
        assert_eq!(map_pos_to_remote(p, img, 1920, 1080), Some((1919, 1079)));
        let c = img.center();
        assert_eq!(map_pos_to_remote(c, img, 1920, 1080), Some((960, 540)));
        assert_eq!(map_pos_to_remote(pos2(10.0, 10.0), img, 1920, 1080), None);
        assert_eq!(map_pos_to_remote(img.center(), img, 0, 1080), None);
    }

    #[test]
    fn 画面外位置夹紧到边缘() {
        let img = fit_rect(canvas(), 1920, 1080);
        assert_eq!(
            clamp_remote_pos(pos2(-500.0, -500.0), img, 1920, 1080),
            (0, 0)
        );
        assert_eq!(
            clamp_remote_pos(pos2(9999.0, 9999.0), img, 1920, 1080),
            (1919, 1079)
        );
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
    fn 修饰键事件包含四个修饰键状态() {
        let s = ModState {
            ctrl: true,
            shift: true,
            alt: false,
            meta: true,
        };
        assert_eq!(
            s.to_event(),
            InputEvent::Modifiers {
                ctrl: true,
                shift: true,
                alt: false,
                meta: true
            }
        );
        assert_eq!(
            ModState::default().to_event(),
            InputEvent::Modifiers {
                ctrl: false,
                shift: false,
                alt: false,
                meta: false
            }
        );
    }

    #[test]
    fn 画质预设匹配与回退() {
        assert_eq!(preset_index(15, 55, 50), 0);
        assert_eq!(preset_index(20, 75, 75), 1);
        assert_eq!(preset_index(30, 88, 100), 2);
        assert_eq!(preset_index(30, 95, 100), 3);
        // 未知组合回退到均衡
        assert_eq!(preset_index(42, 63, 81), 1);
    }

    #[test]
    fn 显示器标签包含尺寸与主屏标记() {
        let mut d = DisplayInfo {
            index: 0,
            name: "\\\\.\\DISPLAY1".into(),
            width: 1920,
            height: 1080,
            origin_x: 0,
            origin_y: 0,
            primary: true,
        };
        let s = display_label(&d);
        assert!(s.contains("1920×1080"));
        assert!(s.contains("主屏"));
        d.primary = false;
        d.name.clear();
        let s = display_label(&d);
        assert!(s.contains("显示器 1"));
        assert!(!s.contains("主屏"));
    }

    #[test]
    fn 图片签名随内容变化() {
        assert_eq!(image_signature(b"abc"), image_signature(b"abc"));
        assert_ne!(image_signature(b"abc"), image_signature(b"abd"));
        assert_ne!(image_signature(b""), image_signature(b"a"));
    }

    #[test]
    fn 显示器标签支持全部显示器且富文本签名敏感() {
        let merged = DisplayInfo {
            index: restdesk_protocol::ALL_DISPLAYS_INDEX,
            name: "全部显示器".into(),
            width: 4480,
            height: 1640,
            origin_x: -1920,
            origin_y: 0,
            primary: false,
        };
        let s = display_label(&merged);
        assert!(s.contains("全部显示器"));
        assert!(s.contains("4480×1640"));
        assert!(!s.contains("主屏"));

        let base = rich_signature(Some("<b>x</b>"), Some(r"{\rtf1 x}"), Some("x"), None, None);
        assert_eq!(
            base,
            rich_signature(Some("<b>x</b>"), Some(r"{\rtf1 x}"), Some("x"), None, None)
        );
        assert_ne!(
            base,
            rich_signature(Some("<b>y</b>"), Some(r"{\rtf1 x}"), Some("x"), None, None)
        );
        assert_ne!(
            base,
            rich_signature(Some("<b>x</b>"), None, Some("x"), None, None)
        );
        assert_ne!(
            base,
            rich_signature(Some("<b>x</b>"), Some(r"{\rtf1 x}"), Some("y"), None, None)
        );
        // SVG 与 Excel XML 参与签名
        assert_ne!(
            base,
            rich_signature(
                Some("<b>x</b>"),
                Some(r"{\rtf1 x}"),
                Some("x"),
                Some("<svg/>"),
                None
            )
        );
        assert_ne!(
            base,
            rich_signature(
                Some("<b>x</b>"),
                Some(r"{\rtf1 x}"),
                Some("x"),
                None,
                Some("<Workbook/>")
            )
        );
    }

    #[test]
    fn 会话统计按秒结算帧率与码率() {
        let t0 = Instant::now();
        let mut stats = SessionStats::new(t0);
        stats.on_frame(10_000);
        stats.tick(t0 + Duration::from_millis(500));
        assert_eq!(stats.fps, 0.0);
        assert_eq!(stats.total_frames, 1);

        stats.on_frame(10_000);
        stats.tick(t0 + Duration::from_secs(1));
        assert!((stats.fps - 2.0).abs() < 1e-3);
        assert!((stats.kbps - 160.0).abs() < 1e-2);
        assert_eq!(stats.total_frames, 2);
        assert_eq!(stats.total_bytes, 20_000);

        stats.on_frame(5_000);
        stats.tick(t0 + Duration::from_secs(3));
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

        let s1 = files_signature(&[a.clone(), b.clone()]);
        assert_eq!(s1, files_signature(&[a.clone(), b.clone()]));
        assert_ne!(s1, files_signature(&[b.clone(), a.clone()]));
        assert_ne!(s1, files_signature(&[a.clone()]));
        assert_ne!(files_signature(&[]), s1);
        std::fs::write(&a, b"hello world, longer content").unwrap();
        assert_ne!(s1, files_signature(&[a.clone(), b.clone()]));
        let ghost = dir.join("不存在.bin");
        assert!(!is_sendable_file(&ghost));
        assert!(is_sendable_file(&a));
        assert!(!is_sendable_file(&dir));
        // 目录可以整体发送（递归展开），存在的路径均可作为拖拽/发送入口
        assert!(is_sendable_path(&dir));
        assert!(is_sendable_path(&a));
        assert!(!is_sendable_path(&ghost));
        assert_eq!(files_signature(&[ghost.clone()]), files_signature(&[ghost]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 远程文件管理器状态过滤隐藏项并重置选择() {
        let resp = DirResponse {
            id: 1,
            ok: true,
            path: r"C:\Users\test".into(),
            home: r"C:\Users\test".into(),
            parent: None,
            entries: vec![
                DirEntryInfo {
                    name: "docs".into(),
                    path: r"C:\Users\test\docs".into(),
                    is_dir: true,
                    size: 0,
                    modified_ms: 0,
                    hidden: false,
                },
                DirEntryInfo {
                    name: ".secret".into(),
                    path: r"C:\Users\test\.secret".into(),
                    is_dir: false,
                    size: 3,
                    modified_ms: 1_709_210_096_000,
                    hidden: true,
                },
            ],
            error: None,
        };
        let mut fm = RemoteFileManager::from_listing(resp);
        assert_eq!(fm.visible_entries().count(), 1);
        fm.show_hidden = true;
        assert_eq!(fm.visible_entries().count(), 2);
        fm.selected = Some(r"C:\Users\test\docs".into());
        assert!(fm.selected_entry().unwrap().is_dir);
        fm.confirm_delete = true;
        fm.new_folder = true;
        // 重新加载列表后选择、确认删除与新建输入状态被重置
        fm.apply_listing(DirResponse {
            id: 2,
            ok: true,
            path: r"C:\Users\test\docs".into(),
            home: r"C:\Users\test".into(),
            parent: Some(r"C:\Users\test".into()),
            entries: Vec::new(),
            error: None,
        });
        assert_eq!(fm.path, r"C:\Users\test\docs");
        assert_eq!(fm.path_input, fm.path);
        assert_eq!(fm.parent.as_deref(), Some(r"C:\Users\test"));
        assert!(fm.selected.is_none());
        assert!(!fm.confirm_delete && !fm.new_folder);
        assert!(fm.entries.is_empty());
    }

    #[test]
    fn 本地目录列表文件夹优先并支持隐藏过滤() {
        let base = std::env::temp_dir().join(format!(
            "restdesk-local-list-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(base.join("b_dir")).unwrap();
        std::fs::create_dir_all(base.join("a_dir")).unwrap();
        std::fs::write(base.join("z.txt"), b"hello").unwrap();
        std::fs::write(base.join(".hidden"), b"secret").unwrap();

        let visible = list_local_dir(&base, false).unwrap();
        let names: Vec<&str> = visible.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["a_dir", "b_dir", "z.txt"]);
        assert!(visible[0].is_dir && visible[1].is_dir && !visible[2].is_dir);
        assert_eq!(visible[2].size, 5);

        let all = list_local_dir(&base, true).unwrap();
        assert!(all.iter().any(|e| e.name == ".hidden"));
        assert!(list_local_dir(&base.join("not-exist"), false).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }
}
