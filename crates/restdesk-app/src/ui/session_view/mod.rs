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
use restdesk_client::{
    AudioPlayer, ClientEvent, ClientSession, FileTransferUpdate, MultiClipboardsContent,
    TransferDirection,
};
use restdesk_platform::{ClipboardAccess, create_clipboard};
use restdesk_protocol::{
    BlockInputState, ClipboardEntry, ClipboardFormat, DirEntryInfo, DirResponse, DisplayInfo,
    InputEvent, KeyCode, KeyboardMode, MouseButton, PrivacyMode, RemoteFileEntry, SessionInfo,
    SystemActionKind, TerminalResponseMsg, VideoCodecKind, VideoCodecPreference,
    merged_display_info,
};

use crate::config::{
    PortForwardRule, RemoteScrollStyle, RemoteViewStyle, TerminalClipboardWritePermission,
    ToolbarEdge,
};
use crate::infra::file_dialog;
use crate::infra::keymap_egui::{map_key, map_pointer_button};
use crate::infra::logger;
use crate::session::manager::{self, FramePipeline};
use crate::session::port_forward::{PortForwardAuthTemplate, PortForwardBinding, PortForwardEntry};
use crate::shortcuts::{ShortcutAction, ShortcutConfig};
use crate::ui::theme::{self, colors};

mod clipboard;
mod controls;
mod file_manager;
mod file_manager_ui;
mod file_transfer;
mod file_transfer_ui;
mod individual;
mod port_forward;
mod shortcuts;
mod terminal;
mod toolbar;
mod view;

/// 会话界面的操作结果（返回给主应用处理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionAction {
    /// 无操作
    #[default]
    None,
    /// 用户主动断开
    Disconnect,
    /// 用户确认切换控制端（由主应用登记 UUID 并发送请求）
    SwitchSides,
    /// 会话内调整了视频编解码器偏好（立即生效，并由主应用同步到设置配置）
    VideoCodecPreference(VideoCodecPreference),
    /// 会话内调整了硬件编解码开关（立即生效，并由主应用同步到设置配置）
    HardwareCodec(bool),
    /// 会话内切换了 4:4:4 真彩色（立即生效，并由主应用同步到设置配置）
    I444(bool),
    /// 手动折叠/展开远程工具栏（由主应用按对端持久化）
    CollapseToolbar(bool),
    /// 拖动结束后的工具栏停靠边缘与沿边位置（千分比，由主应用按对端持久化）
    ToolbarDock(ToolbarEdge, u16),
    /// 切换整条工具栏显隐（由主应用按对端持久化）
    ToolbarVisible(bool),
    /// 切换工具栏固定状态（固定后不自动折叠，由主应用持久化）
    ToolbarPinned(bool),
    /// 终端 OSC 52 剪贴板写入授权选择（true=允许，false=拒绝；由主应用持久化到设置）
    TerminalClipboardWrite(bool),
    /// 会话内切换显示样式（由主应用按对端持久化）
    ViewStyle(crate::config::RemoteViewStyle),
    /// 会话内切换滚动方式（由主应用按对端持久化）
    ScrollStyle(crate::config::RemoteScrollStyle),
    /// 会话内修改边缘滚动触发厚度（像素，由主应用按对端持久化）
    EdgeScrollThickness(u16),
    /// 会话内修改自定义显示比例百分比，并切换到自定义比例样式（由主应用按对端持久化）
    CustomScalePercent(u16),
    /// 快捷键关闭当前会话标签（独立窗口会话则关闭该独立窗口）
    CloseTab,
    /// 快捷键切换到下一个主窗口标签页
    SwitchTabNext,
    /// 快捷键切换到上一个主窗口标签页
    SwitchTabPrev,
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

/// RustDesk 滚动条厚度常量 `kScrollbarThickness`。
pub const REMOTE_SCROLLBAR_THICKNESS: f32 = 12.0;

/// 自定义显示比例范围与滑块映射常量（参照 RustDesk `consts.dart`）。
/// 100% 位于滑块轨道 1/3 处：前 1/3 映射 5%..=100%，后 2/3 映射 100%..=1000%。
pub const CUSTOM_SCALE_MIN_PERCENT: u16 = 5;
pub const CUSTOM_SCALE_PIVOT_PERCENT: u16 = 100;
pub const CUSTOM_SCALE_MAX_PERCENT: u16 = 1000;
pub const CUSTOM_SCALE_PIVOT_POS: f32 = 1.0 / 3.0;
pub const CUSTOM_SCALE_DETENT_EPSILON: f32 = 0.006;

/// 把自定义显示比例限制在 5..=1000。
pub fn clamp_custom_scale_percent(percent: i32) -> u16 {
    percent.clamp(
        CUSTOM_SCALE_MIN_PERCENT as i32,
        CUSTOM_SCALE_MAX_PERCENT as i32,
    ) as u16
}

/// 滑块位置（0..=1）映射为自定义显示比例，靠近 1/3 轨道时吸附到 100%。
pub fn custom_scale_pos_to_percent(pos: f32) -> u16 {
    let raw = if pos.is_finite() {
        pos.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let min = CUSTOM_SCALE_MIN_PERCENT as f32;
    let pivot = CUSTOM_SCALE_PIVOT_PERCENT as f32;
    if (raw - CUSTOM_SCALE_PIVOT_POS).abs() <= CUSTOM_SCALE_DETENT_EPSILON {
        return CUSTOM_SCALE_PIVOT_PERCENT;
    }
    let max = CUSTOM_SCALE_MAX_PERCENT as f32;
    let percent = if raw <= CUSTOM_SCALE_PIVOT_POS {
        min + (raw / CUSTOM_SCALE_PIVOT_POS) * (pivot - min)
    } else {
        pivot + ((raw - CUSTOM_SCALE_PIVOT_POS) / (1.0 - CUSTOM_SCALE_PIVOT_POS)) * (max - pivot)
    };
    clamp_custom_scale_percent(percent.round() as i32)
}

/// 自定义显示比例映射为滑块位置（0..=1），100% 位于 1/3 处。
pub fn custom_scale_percent_to_pos(percent: u16) -> f32 {
    let p = clamp_custom_scale_percent(percent as i32) as f32;
    let min = CUSTOM_SCALE_MIN_PERCENT as f32;
    let pivot = CUSTOM_SCALE_PIVOT_PERCENT as f32;
    let max = CUSTOM_SCALE_MAX_PERCENT as f32;
    if p <= pivot {
        (p - min) / (pivot - min) * CUSTOM_SCALE_PIVOT_POS
    } else {
        CUSTOM_SCALE_PIVOT_POS + (p - pivot) / (max - pivot) * (1.0 - CUSTOM_SCALE_PIVOT_POS)
    }
}

/// 计算远程画面在画布中的显示矩形与可滚动范围。
///
/// - 自适应样式按比例缩放并居中；
/// - 原始样式按远端像素与本机物理像素 1:1 显示（逻辑尺寸除以 `pixels_per_point`）；
/// - 自定义比例样式按百分比缩放（物理像素 = 远端像素 × 百分比 / 100）；
/// - 原始/自定义样式溢出且滚动方式为滚动条或边缘滚动时，从左上角按 `scroll` 偏移裁切显示；
/// - 自动模式或未溢出时居中显示。
pub fn layout_remote_image(
    canvas: Rect,
    frame_w: u32,
    frame_h: u32,
    view_style: RemoteViewStyle,
    custom_scale_percent: u16,
    scroll_style: RemoteScrollStyle,
    pixels_per_point: f32,
    scroll: egui::Vec2,
) -> (Rect, egui::Vec2) {
    let fw = frame_w.max(1) as f32;
    let fh = frame_h.max(1) as f32;
    let size = match view_style {
        RemoteViewStyle::Adaptive => {
            let scale = (canvas.width() / fw).min(canvas.height() / fh);
            egui::vec2(fw * scale, fh * scale)
        }
        RemoteViewStyle::Original | RemoteViewStyle::Custom => {
            let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
                pixels_per_point.max(0.25)
            } else {
                1.0
            };
            let scale = match view_style {
                RemoteViewStyle::Custom => {
                    clamp_custom_scale_percent(custom_scale_percent as i32) as f32 / 100.0
                }
                _ => 1.0,
            };
            egui::vec2(fw * scale / ppp, fh * scale / ppp)
        }
    };
    let max_scroll = egui::vec2(
        (size.x - canvas.width()).max(0.0),
        (size.y - canvas.height()).max(0.0),
    );
    let centered = size.x <= canvas.width() + 0.01 && size.y <= canvas.height() + 0.01;
    if view_style == RemoteViewStyle::Adaptive
        || scroll_style == RemoteScrollStyle::Auto
        || centered
    {
        return (Rect::from_center_size(canvas.center(), size), max_scroll);
    }
    let offset = egui::vec2(
        scroll.x.clamp(0.0, max_scroll.x),
        scroll.y.clamp(0.0, max_scroll.y),
    );
    (Rect::from_min_size(canvas.min - offset, size), max_scroll)
}

/// 计算滚动条轨道与滑块矩形：`(垂直轨道, 垂直滑块, 水平轨道, 水平滑块)`。
pub fn remote_scrollbar_layout(
    canvas: Rect,
    max_scroll: egui::Vec2,
    scroll: egui::Vec2,
) -> Option<(Rect, Rect, Rect, Rect)> {
    if max_scroll.x <= 0.5 && max_scroll.y <= 0.5 {
        return None;
    }
    let t = REMOTE_SCROLLBAR_THICKNESS;
    let mut out: Option<(Rect, Rect, Rect, Rect)> = None;
    if max_scroll.y > 0.5 && canvas.height() > t {
        let track = Rect::from_min_max(
            Pos2::new(canvas.max.x - t, canvas.min.y),
            Pos2::new(canvas.max.x, canvas.max.y),
        );
        let content_h = canvas.height() + max_scroll.y;
        let thumb_h = (canvas.height() * canvas.height() / content_h)
            .clamp(24.0, canvas.height())
            .min(track.height());
        let frac = (scroll.y / max_scroll.y).clamp(0.0, 1.0);
        let top = track.top() + frac * (track.height() - thumb_h);
        let thumb = Rect::from_min_max(
            Pos2::new(track.left() + 2.0, top),
            Pos2::new(track.right() - 2.0, top + thumb_h),
        );
        let (_, _, h_track, h_thumb) =
            out.unwrap_or((Rect::NOTHING, Rect::NOTHING, Rect::NOTHING, Rect::NOTHING));
        out = Some((track, thumb, h_track, h_thumb));
    }
    if max_scroll.x > 0.5 && canvas.width() > t {
        let right = if max_scroll.y > 0.5 && canvas.height() > t {
            canvas.max.x - t
        } else {
            canvas.max.x
        };
        let track = Rect::from_min_max(
            Pos2::new(canvas.min.x, canvas.max.y - t),
            Pos2::new(right, canvas.max.y),
        );
        let content_w = canvas.width() + max_scroll.x;
        let thumb_w = (canvas.width() * canvas.width() / content_w)
            .clamp(24.0, canvas.width())
            .min(track.width());
        let frac = (scroll.x / max_scroll.x).clamp(0.0, 1.0);
        let left = track.left() + frac * (track.width() - thumb_w);
        let thumb = Rect::from_min_max(
            Pos2::new(left, track.top() + 2.0),
            Pos2::new(left + thumb_w, track.bottom() - 2.0),
        );
        let (v_track, v_thumb, _, _) =
            out.unwrap_or((Rect::NOTHING, Rect::NOTHING, Rect::NOTHING, Rect::NOTHING));
        out = Some((v_track, v_thumb, track, thumb));
    }
    out
}

/// 绘制滚动条轨道与滑块（参照 RustDesk `kScrollbarThickness` 叠加滚动条）。
pub(super) fn draw_remote_scrollbars(
    painter: &egui::Painter,
    bar_layouts: Option<(Rect, Rect, Rect, Rect)>,
) {
    let Some((v_track, v_thumb, h_track, h_thumb)) = bar_layouts else {
        return;
    };
    let track_color = Color32::from_rgba_unmultiplied(0, 0, 0, 90);
    let thumb_color = Color32::from_rgba_unmultiplied(190, 194, 202, 220);
    if v_track != Rect::NOTHING {
        painter.rect_filled(v_track, 0.0, track_color);
        painter.rect_filled(v_thumb, 4.0, thumb_color);
    }
    if h_track != Rect::NOTHING {
        painter.rect_filled(h_track, 0.0, track_color);
        painter.rect_filled(h_thumb, 4.0, thumb_color);
    }
}

/// 计算指针靠近画布边缘时的滚动增量（参照 RustDesk 边缘滚动回退节流：每 16.7ms 约移动超出深度 10%）。
pub fn edge_scroll_delta(pointer: Pos2, canvas: Rect, thickness: f32, dt_secs: f32) -> egui::Vec2 {
    let tick = (dt_secs / (1.0 / 60.0)).clamp(0.0, 5.0);
    let mut dx = 0.0;
    if pointer.x < canvas.min.x + thickness {
        dx = pointer.x - (canvas.min.x + thickness);
    } else if pointer.x > canvas.max.x - thickness {
        dx = pointer.x - (canvas.max.x - thickness);
    }
    let mut dy = 0.0;
    if pointer.y < canvas.min.y + thickness {
        dy = pointer.y - (canvas.min.y + thickness);
    } else if pointer.y > canvas.max.y - thickness {
        dy = pointer.y - (canvas.max.y - thickness);
    }
    egui::vec2(dx, dy) * (0.1 * tick)
}

/// 把界面坐标映射到远端屏幕像素坐标；坐标不在画面内（黑边区域）时返回 `None`。
#[cfg(test)]
pub fn map_pos_to_remote(
    pos: Pos2,
    img_rect: Rect,
    frame_w: u32,
    frame_h: u32,
) -> Option<(i32, i32)> {
    map_pos_to_view(pos, img_rect, frame_w, frame_h, 0, 0)
}

/// 把界面坐标映射到某个显示区域的远端像素坐标，并加上该区域在采集画面中的偏移。
///
/// `view_w × view_h` 是该区域在远端虚拟桌面中的像素尺寸（不受传输缩放比例影响），
/// `offset_x/offset_y` 是该区域左上角在当前采集画面坐标系中的位置（全部显示器合并视图下用于定位单个显示器）。
pub fn map_pos_to_view(
    pos: Pos2,
    img_rect: Rect,
    view_w: u32,
    view_h: u32,
    offset_x: i32,
    offset_y: i32,
) -> Option<(i32, i32)> {
    if view_w == 0 || view_h == 0 || img_rect.width() <= 0.0 || img_rect.height() <= 0.0 {
        return None;
    }
    if !img_rect.contains(pos) {
        return None;
    }
    let nx = ((pos.x - img_rect.min.x) / img_rect.width()).clamp(0.0, 0.999_999);
    let ny = ((pos.y - img_rect.min.y) / img_rect.height()).clamp(0.0, 0.999_999);
    let x = (nx * view_w as f32).floor() as i32;
    let y = (ny * view_h as f32).floor() as i32;
    Some((
        offset_x + x.clamp(0, view_w as i32 - 1),
        offset_y + y.clamp(0, view_h as i32 - 1),
    ))
}

/// 把任意界面坐标夹紧到远端画面范围内（用于在画面外松开鼠标按键时的释放事件，避免远端“卡键”）。
#[cfg(test)]
pub fn clamp_remote_pos(pos: Pos2, img_rect: Rect, frame_w: u32, frame_h: u32) -> (i32, i32) {
    clamp_pos_to_view(pos, img_rect, frame_w, frame_h, 0, 0)
}

/// 把任意界面坐标夹紧到某个显示区域的远端像素坐标，并加上该区域在采集画面中的偏移。
pub fn clamp_pos_to_view(
    pos: Pos2,
    img_rect: Rect,
    view_w: u32,
    view_h: u32,
    offset_x: i32,
    offset_y: i32,
) -> (i32, i32) {
    if view_w == 0 || view_h == 0 || img_rect.width() <= 0.0 || img_rect.height() <= 0.0 {
        return (offset_x, offset_y);
    }
    let x = pos.x.clamp(img_rect.min.x, img_rect.max.x);
    let y = pos.y.clamp(img_rect.min.y, img_rect.max.y);
    let nx = ((x - img_rect.min.x) / img_rect.width()).clamp(0.0, 1.0);
    let ny = ((y - img_rect.min.y) / img_rect.height()).clamp(0.0, 1.0);
    let rx = ((nx * view_w as f32).floor() as i32).clamp(0, view_w as i32 - 1);
    let ry = ((ny * view_h as f32).floor() as i32).clamp(0, view_h as i32 - 1);
    (offset_x + rx, offset_y + ry)
}

/// 单个显示器在“全部显示器”合并画面中的裁剪区域（远端像素坐标，相对合并画面左上角）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayCrop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// 画布绘制与输入映射所需的视图参数。
#[derive(Debug, Clone, Copy)]
pub(super) struct RemoteCanvasView {
    /// 画面纹理上要显示的区域（归一化 UV）
    pub uv: Rect,
    /// 视图在远端屏幕像素坐标系中的宽高
    pub view_w: u32,
    pub view_h: u32,
    /// 视图左上角在当前采集画面坐标系中的偏移
    pub offset_x: i32,
    pub offset_y: i32,
}

impl RemoteCanvasView {
    fn full(frame_w: u32, frame_h: u32) -> Self {
        Self {
            uv: Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
            view_w: frame_w.max(1),
            view_h: frame_h.max(1),
            offset_x: 0,
            offset_y: 0,
        }
    }
}

/// 计算指定显示器在合并画面中的裁剪区域；显示器或合并信息缺失、坐标越界时返回 `None`。
pub fn display_crop_in_merged(displays: &[DisplayInfo], display_index: u32) -> Option<DisplayCrop> {
    let display = displays.iter().find(|d| d.index == display_index)?;
    let merged = displays
        .iter()
        .find(|d| d.index == restdesk_protocol::ALL_DISPLAYS_INDEX)?;
    if merged.width == 0 || merged.height == 0 || display.width == 0 || display.height == 0 {
        return None;
    }
    let dx = i64::from(display.origin_x) - i64::from(merged.origin_x);
    let dy = i64::from(display.origin_y) - i64::from(merged.origin_y);
    if dx < 0 || dy < 0 || dx >= i64::from(merged.width) || dy >= i64::from(merged.height) {
        return None;
    }
    let x = dx as u32;
    let y = dy as u32;
    // 与合并画面求交，避免显示器布局变化期间裁剪区域超出纹理
    let width = display.width.min(merged.width - x);
    let height = display.height.min(merged.height - y);
    if width == 0 || height == 0 {
        return None;
    }
    Some(DisplayCrop {
        x,
        y,
        width,
        height,
    })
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

/// 反转鼠标滚轮方向（参照 RustDesk `reverse-mouse-wheel`：发送前把滚轮增量取反）。
pub fn reverse_wheel_delta(delta: i32, reverse: bool) -> i32 {
    if reverse { -delta } else { delta }
}

/// 交换鼠标左右键（参照 RustDesk `swap-left-right-mouse`：仅互换主键与次键，中键不变）。
pub fn swap_mouse_button(button: MouseButton, swap: bool) -> MouseButton {
    if !swap {
        return button;
    }
    match button {
        MouseButton::Left => MouseButton::Right,
        MouseButton::Right => MouseButton::Left,
        MouseButton::Middle => MouseButton::Middle,
    }
}

/// 需要同步给远端的修饰键状态（meta 表示 Win 键粘滞状态）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModState {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
    /// 当前 Alt 是否来自右侧 AltGr 键
    pub alt_right: bool,
}

impl ModState {
    /// 构造同步修饰键的协议事件。
    pub fn to_event(self) -> InputEvent {
        InputEvent::Modifiers {
            ctrl: self.ctrl,
            shift: self.shift,
            alt: self.alt,
            meta: self.meta,
            alt_right: self.alt_right,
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

/// 多格式剪贴板签名：覆盖一次 MultiClipboards 携带的全部格式，避免任一种格式变化漏同步或已同步内容回声。
pub fn multi_clipboard_signature(
    text: Option<&str>,
    html: Option<&str>,
    rtf: Option<&str>,
    svg: Option<&str>,
    excel_xml: Option<&str>,
    image_png: Option<&[u8]>,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    html.hash(&mut hasher);
    rtf.hash(&mut hasher);
    svg.hash(&mut hasher);
    excel_xml.hash(&mut hasher);
    image_png.hash(&mut hasher);
    hasher.finish()
}

/// 多格式剪贴板中实际携带的格式名称列表（按固定顺序）。
pub fn clipboard_format_labels(
    text: Option<&str>,
    html: Option<&str>,
    rtf: Option<&str>,
    svg: Option<&str>,
    excel_xml: Option<&str>,
    has_image: bool,
) -> Vec<&'static str> {
    let mut labels = Vec::new();
    if text.is_some() {
        labels.push("文本");
    }
    if rtf.is_some() {
        labels.push("RTF");
    }
    if html.is_some() {
        labels.push("HTML");
    }
    if has_image {
        labels.push("图片");
    }
    if svg.is_some() {
        labels.push("SVG");
    }
    if excel_xml.is_some() {
        labels.push("Excel 表格");
    }
    labels
}

/// 生成剪贴板同步提示：单格式沿用原有简短文案，多格式明确列出同时同步的格式。
pub fn clipboard_sync_notice(prefix: &str, content: &MultiClipboardsContent) -> String {
    let labels = clipboard_format_labels(
        content.text.as_deref(),
        content.html.as_deref(),
        content.rtf.as_deref(),
        content.svg.as_deref(),
        content.excel_xml.as_deref(),
        content.has_image(),
    );
    if labels.len() > 1 {
        return format!(
            "已同步{prefix}剪贴板（同时 {} 种格式：{}）",
            labels.len(),
            labels.join("、")
        );
    }
    match labels.first().copied() {
        Some("图片") => format!(
            "已同步{prefix}剪贴板图片（{}×{}）",
            content.image_width, content.image_height
        ),
        Some("SVG") => format!("已同步{prefix}剪贴板矢量图（SVG）"),
        Some("Excel 表格") => format!("已同步{prefix}剪贴板表格（Excel XML）"),
        Some("HTML") => format!("已同步{prefix}剪贴板富文本（HTML）"),
        Some("RTF") => format!("已同步{prefix}剪贴板富文本（RTF）"),
        Some(label) => format!("已同步{prefix}剪贴板{label}"),
        None => String::new(),
    }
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

/// 摄像头下拉框/提示使用的标签。
pub(super) fn camera_label(d: &DisplayInfo) -> String {
    let name = if d.name.trim().is_empty() {
        format!("摄像头 {}", d.index + 1)
    } else {
        d.name.clone()
    };
    format!("{name}（{}×{}）", d.width, d.height)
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
// 画质监测格式化（参照 RustDesk QualityMonitor 浮层）
// ============================================================

/// 将统计窗口的千比特每秒换算为 RustDesk 画质监测显示的 `kB/s`（1 kB = 1024 B，保留两位小数）。
fn format_quality_speed(kbps: f32) -> String {
    format!("{:.2}kB/s", kbps / 8.0 * 1000.0 / 1024.0)
}

/// 延迟显示：未收到探针时为 `-`；帧率为 0（四舍五入后）时延迟显示为 0，与 RustDesk 一致。
fn format_quality_delay(delay_ms: Option<u32>, fps: f32) -> String {
    match delay_ms {
        None => "-".to_string(),
        Some(_) if fps.round() < 1.0 => "0ms".to_string(),
        Some(ms) => format!("{ms}ms"),
    }
}

/// 目标码率显示：未收到探针时为 `-`，否则为 `<kbps>kb`（数值单位与 RustDesk 浮层一致）。
fn format_quality_target_bitrate(kbps: Option<u32>) -> String {
    match kbps {
        None => "-".to_string(),
        Some(v) => format!("{v}kb"),
    }
}

/// 色度采样显示（参照 RustDesk 画质监测）：JPEG 与 4:2:0 帧显示 `4:2:0`，4:4:4 真彩色帧显示 `4:4:4`，JPEG 显示 `-`。
fn quality_chroma(codec: VideoCodecKind, chroma_444: bool) -> &'static str {
    match codec {
        VideoCodecKind::Jpeg => "-",
        _ if chroma_444 => "4:4:4",
        _ => "4:2:0",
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

/// 主控端缓存的远端光标形状（按形状 id 复用纹理，参照 RustDesk CursorData 缓存）。
pub(super) struct RemoteCursorShape {
    pub texture: TextureHandle,
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
}

/// 一次远程控制会话的界面状态。
pub struct SessionView {
    session: ClientSession,
    /// 会话实例唯一 id，用于隔离多会话下的纹理与独立显示器窗口标识
    instance_id: u64,
    info: SessionInfo,
    pipeline: FramePipeline,
    texture: Option<TextureHandle>,
    /// 当前显示的画面尺寸（远端屏幕像素）
    texture_size: (u32, u32),
    error: Option<String>,
    stats: SessionStats,
    /// 剪贴板双向同步开关（用户首选项；实际同步还需被控端授予剪贴板权限）
    clipboard_sync: bool,
    /// 被控端是否允许桌面会话剪贴板同步（对应 RustDesk 工具条 `perms.clipboard` 显示门槛）
    clipboard_allowed: bool,
    /// 是否允许通过剪贴板复制/粘贴文件（参照 RustDesk `enable-file-copy-paste`，默认开启）
    file_copy_paste: bool,
    /// 被控端是否授予文件传输权限（剪贴板文件复制粘贴需同时具备该权限）
    file_transfer_allowed: bool,
    local_clipboard: Box<dyn ClipboardAccess>,
    /// 上次观察到的本机剪贴板序列号
    last_clip_seq: u32,
    /// 最近一次已同步的多格式剪贴板签名（MultiClipboards 全部格式）
    last_synced_multi: Option<u64>,
    /// 最近一次已同步到剪贴板的文件列表签名
    last_synced_files: Option<String>,
    last_clip_poll: Instant,
    /// 最近一次收到远端剪贴板的时刻（用于短暂提示）
    clipboard_flash: Option<Instant>,
    /// 本会话收到的远端剪贴板内容，供主应用按“会话间同步剪贴板”选项转发给其他会话
    pending_clipboard_broadcasts: Vec<MultiClipboardsContent>,
    /// 远端鼠标光标位置与可见性（虚拟桌面绝对坐标，参照 RustDesk CursorPosition）
    remote_cursor: Option<(i32, i32, bool)>,
    /// 当前使用的远端光标形状 id
    remote_cursor_shape_id: Option<u64>,
    /// 已缓存的光标形状纹理（按内容 id 去重）
    remote_cursor_shapes: HashMap<u64, RemoteCursorShape>,
    /// 会话内显示远端光标开关（快捷键 toggle_show_remote_cursor 切换）
    show_remote_cursor: bool,
    /// 远端光标是否随画面缩放（参照 RustDesk `zoom-cursor`，默认关闭保持本机大小）
    zoom_cursor: bool,
    /// 是否显示画质监测浮层（参照 RustDesk `show-quality-monitor`）
    show_quality_monitor: bool,
    /// 被控端延迟探针回传的最近延迟（毫秒）
    quality_delay_ms: Option<u32>,
    /// 被控端延迟探针回传的目标码率（kbps）
    quality_target_bitrate_kbps: Option<u32>,
    /// 跟随远端光标所在显示器（参照 RustDesk `follow-remote-cursor`）
    follow_remote_cursor: bool,
    /// 跟随远端前台窗口所在显示器（参照 RustDesk `follow-remote-window`）
    follow_remote_window: bool,
    /// 交换鼠标左右键（参照 RustDesk `swap-left-right-mouse`，工具条“鼠标”菜单与快捷键切换）
    swap_left_right_mouse: bool,
    /// 反转鼠标滚轮方向（参照 RustDesk `reverse mouse wheel`，工具条“鼠标”菜单与快捷键切换）
    reverse_mouse_wheel: bool,
    /// 本机模态窗口（如新建连接对话框）打开时暂停向远端转发键鼠输入
    input_blocked: bool,
    /// 是否在被控端本机屏幕显示“我的光标”白板覆盖层（快捷键 toggle_show_my_cursor 切换）
    show_my_cursor: bool,
    /// 远程会话快捷键配置（连接建立时的本地配置快照）
    shortcuts: ShortcutConfig,
    /// 已触发的快捷键物理键：吞掉自动重复与抬起，避免转发到远端
    fired_shortcut_keys: HashSet<egui::Key>,
    /// 快捷键触发后已释放远端修饰键，在修饰键全部松开前不再同步
    suppress_shortcut_modifiers: bool,
    /// 每个会话窗口在远端处于按下状态的鼠标按键（按窗口隔离，避免多窗口互相干扰）
    held_buttons: HashMap<u64, HashSet<MouseButton>>,
    /// 当前在远端处于按下状态的键盘按键（保证按下与抬起成对发送）
    pressed_keys: HashMap<egui::Key, KeyCode>,
    /// 本机 Windows 扩展键（多媒体/浏览器/额外 OEM）的按下状态，用于边沿检测
    pressed_extra_keys: HashMap<u32, KeyCode>,
    /// 最近一次同步给远端的修饰键状态
    modifiers: ModState,
    /// Win 键粘滞开关（开启后在修饰键事件里始终带 meta=true）
    meta_sticky: bool,
    /// 键盘输入模式（1:1 传输 / 翻译模式 / 传统模式）
    keyboard_mode: KeyboardMode,
    /// 每个会话窗口最近一次发送给远端的鼠标坐标（远端像素）
    last_mouse: HashMap<u64, (i32, i32)>,
    /// 当前持有键盘输入的窗口标识（主窗口为 0，独立显示器窗口为显示器序号 + 1）
    input_owner: Option<u64>,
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
    /// 被控端是否允许阻止本机用户输入（需键鼠控制与阻止用户输入权限同时开启）
    block_input_allowed: bool,
    /// 当前是否已阻止被控端本机用户输入（以被控端 BackNotification 回执为准）
    block_input_active: bool,
    /// 被控端是否支持远程切换虚拟显示器（仅 Windows 后台服务模式）
    virtual_display_supported: bool,
    /// 被控端当前活动的虚拟显示器数量（参照 RustDesk `amyuni_virtual_displays`）
    virtual_display_count: u32,
    /// 被控端显示器列表
    displays: Vec<DisplayInfo>,
    /// 当前采集的显示器序号
    current_display: u32,
    /// 主窗口当前显示内容的显示器序号（独立窗口模式下可为单个显示器或“全部显示器”）
    main_display: u32,
    /// 是否启用“在独立窗口中显示每个显示器”（参照 RustDesk）
    displays_as_individual_windows: bool,
    /// 主工具栏是否显示显示器循环切换按钮（参照 RustDesk `allow-monitor-switch-main-toolbar`）
    allow_monitor_switch_main_toolbar: bool,
    /// 是否允许工具栏停靠到任意边缘（参照 RustDesk `allow-multi-edge-toolbar-dock`）
    allow_multi_edge_toolbar_dock: bool,
    /// 折叠后的最小化工具栏是否显示显示器切换按钮（参照 RustDesk `allow-monitor-switch-min-toolbar`）
    allow_monitor_switch_min_toolbar: bool,
    /// 当前工具栏是否折叠（仅保留拖动与展开把手）
    collapse_toolbar: bool,
    /// 整个工具栏是否隐藏（可通过标签页右键菜单或快捷键恢复）
    toolbar_visible: bool,
    /// 工具栏是否固定（固定后指针在画面内不自动折叠）
    toolbar_pinned: bool,
    /// 当前停靠边缘（参照 RustDesk `remote-menubar-edge`）
    toolbar_edge: ToolbarEdge,
    /// 当前沿停靠边缘的位置比例 0..=1（参照 RustDesk `remote-menubar-frac`）
    toolbar_fraction: f32,
    /// 是否正在拖动工具栏把手
    toolbar_dragging: bool,
    /// 拖动期间预览的目标停靠边缘（参照 RustDesk `_previewEdge`）
    toolbar_preview_edge: Option<ToolbarEdge>,
    /// 拖动期间预览的沿边位置比例（参照 RustDesk `_previewFraction`）
    toolbar_preview_fraction: Option<f32>,
    /// 拖动开始时指针相对工具栏长轴的抓取偏移（像素）
    toolbar_drag_grab: Option<f32>,
    /// 上一帧浮动工具栏实际矩形（用于拖动抓取偏移与画布输入屏蔽）
    toolbar_rect: Option<Rect>,
    /// 上一帧工具栏尺寸（用于左/右停靠时按比例定位）
    toolbar_last_size: egui::Vec2,
    /// 指针停留在远程画面上满 5 秒后自动折叠工具栏的截止时间（未固定时）
    toolbar_auto_hide_deadline: Option<Instant>,
    /// 定制版本 `hard_config.toml` 中的 `hide-toolbar-*` 隐藏项
    hide_toolbar: crate::hard_config::HideToolbarOptions,
    /// 当前远程画面图像区域（用于判断指针是否停留在画面上）
    remote_image_rect: Option<Rect>,
    /// 会话内快捷键触发、需要交给主应用持久化的动作（例如固定工具栏）
    pending_persist_action: Option<SessionAction>,
    /// 已打开的独立显示器窗口（显示器序号）
    detached_displays: Vec<u32>,
    /// 处于全屏状态的独立显示器窗口
    detached_fullscreen: HashSet<u32>,
    /// 用于在会话销毁时关闭剩余独立窗口
    egui_ctx: egui::Context,
    /// 会话所在的独立顶层窗口（`None` 表示位于主窗口标签页中）
    own_viewport_id: Option<egui::ViewportId>,
    /// 当前画质参数
    fps: u8,
    quality: u8,
    scale: u8,
    /// 当前显示样式（参照 RustDesk `view-style`）
    view_style: RemoteViewStyle,
    /// 自定义显示比例百分比（5..=1000，参照 RustDesk `custom_scale_percent`）
    custom_scale_percent: u16,
    /// 当前滚动方式（参照 RustDesk `scroll-style`）
    scroll_style: RemoteScrollStyle,
    /// 边缘滚动触发厚度（像素，参照 RustDesk `edge-scroll-edge-thickness`）
    edge_scroll_edge_thickness: u16,
    /// 各会话窗口在原始比例溢出时的滚动偏移（窗口标识 -> 像素偏移）
    scroll_offsets: HashMap<u64, egui::Vec2>,
    /// 各会话窗口的边缘滚动是否已进入激活状态（指针进入内区后激活，离开画布重置）
    edge_scroll_active: HashMap<u64, bool>,
    /// 当前画面在画布中是否溢出（原始比例且大于画布，用于控制滚动方式选项可用性）
    image_overflow: bool,
    /// 画质预设匹配序号
    preset: usize,
    /// 是否展开画质微调面板
    quality_panel: bool,
    /// 会话内视频编解码器偏好（参照 RustDesk 的 `codec-preference`，工具条即时切换）
    video_codec_preference: VideoCodecPreference,
    /// 当前会话是否允许会话内切换视频编码（连接开启了视频编解码协商）
    video_codec_switchable: bool,
    /// 当前实际生效的视频编码格式
    current_video_codec: VideoCodecKind,
    /// 当前是否允许硬件 H.264/H.265 编解码（可在会话工具条热切换）
    hardware_codec_enabled: bool,
    /// 是否请求 4:4:4 真彩色（参照 RustDesk `i444` 选项，仅 VP9/AV1 软件编码生效）
    prefer_i444: bool,
    /// 最近一帧实际解码的色度是否为 4:4:4（画质监测按实际帧显示）
    current_chroma_444: bool,
    /// 远端剪贴板文件批次
    remote_clipboard: Option<RemoteClipboardState>,
    /// 正在下载并准备写入本机剪贴板的传输编号
    pending_clipboard_dl: HashSet<u32>,
    /// 正在下载的传输编号对应的顶层根路径（用于完成后只把顶层条目写入本机剪贴板）
    pending_clipboard_roots: HashMap<u32, PathBuf>,
    /// 已完成等待写入本机剪贴板的顶层路径
    pending_clipboard_paths: Vec<PathBuf>,
    /// 本次批量下载中任一子项失败的顶层路径
    pending_clipboard_failed: HashSet<PathBuf>,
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
    /// 会话结束后是否锁定被控端（参照 RustDesk lock-after-session-end）
    lock_after_session_end: bool,
    /// 文字聊天窗口是否打开
    chat_open: bool,
    /// 聊天输入框内容
    chat_input: String,
    /// 聊天记录
    chat_log: Vec<ChatLine>,
    /// 聊天窗口关闭时收到的未读消息数
    chat_unread: usize,
    /// 端口转发会话登录时绑定的远端目标（`主机:端口`，只读）
    port_forward_target: String,
    /// 端口转发映射持久化键（设备码，缺失时为远端地址）
    port_forward_peer_id: String,
    /// 创建跨目标映射独立登录会话的连接参数模板（不保存动态验证码）
    port_forward_auth: Option<PortForwardAuthTemplate>,
    /// 当前映射列表（每条含规则、监听与独立登录会话/连接状态）
    port_forward_entries: Vec<PortForwardEntry>,
    /// 映射新增或移除后待主应用写回配置的标志
    port_forward_rules_dirty: bool,
    /// 端口转发输入的本地监听端口
    port_forward_local_port: String,
    /// 端口转发输入的被控端目标主机（留空为 localhost）
    port_forward_remote_host: String,
    /// 端口转发输入的被控端目标端口
    port_forward_remote_port: String,
    /// RDP 转发临时回环监听（与普通映射分开保存）
    rdp_binding: Option<PortForwardBinding>,
    /// 端口转发错误提示
    port_forward_error: Option<String>,
    /// 等待确认的高风险远程系统动作（目前仅远程重启需要二次确认）
    system_action_confirm: Option<SystemActionKind>,
    /// 是否显示“切换控制端”确认框
    switch_confirm: bool,
    /// 是否收到对方下发的切回控制端请求
    switch_back_requested: bool,
    /// 远程声音播放线程（收到音频格式后才打开本机输出设备）
    audio: AudioPlayer,
    /// 用户是否开启远程声音（工具栏“声音”开关）
    audio_enabled: bool,
    /// 被控端是否授予远程音频权限
    audio_allowed: bool,
    /// 是否已建立语音通话（参照 RustDesk Voice Call）
    voice_calling: bool,
    /// 是否正在等待被控端接听语音通话
    voice_pending: bool,
    /// 是否正在录制本会话
    recording: bool,
    /// 被控端是否授予会话录制权限
    recording_allowed: bool,
    /// 是否为查看摄像头会话（参照 RustDesk View Camera）
    view_camera: bool,
    /// 是否为独立文件传输会话（参照 RustDesk File Transfer）
    file_transfer: bool,
    /// 是否为远程终端会话（参照 RustDesk Terminal）
    terminal: bool,
    /// 是否为独立端口转发会话（参照 RustDesk Port Forward）
    port_forward: bool,
    /// 是否为 RDP 转发会话（参照 RustDesk RDP 连接，复用端口转发通道并启动 mstsc）
    rdp: bool,
    /// RDP 登录用户名（仅内存保存，用于“新建 RDP”再次启动）
    rdp_username: String,
    /// RDP 登录密码（仅内存保存，用于“新建 RDP”再次启动）
    rdp_password: String,
    /// 远程终端是否断线后保留（对应 RustDesk terminal_persistent）
    terminal_persistent: bool,
    /// 远程终端多个标签页与当前活动终端状态
    terminal_ui: terminal::TerminalUi,
    /// 终端应用通过 OSC 52 写入剪贴板的本地授权状态（参照 RustDesk `allow-terminal-clipboard-write`）
    terminal_clipboard_write: TerminalClipboardWritePermission,
    /// 本会话录像保存目录（来自设置页 `video-save-directory` 配置，空值回退默认目录）
    recording_dir: PathBuf,
}

impl SessionView {
    /// 基于已连接的会话创建视图，并启动帧解码线程。
    pub fn new(
        session: ClientSession,
        ctx: &egui::Context,
        keyboard_mode: KeyboardMode,
        privacy_lock_input: bool,
        recording_dir: PathBuf,
        displays_as_individual_windows: bool,
        allow_monitor_switch_main_toolbar: bool,
        shortcuts: ShortcutConfig,
        terminal_clipboard_write: TerminalClipboardWritePermission,
        initial_port_forward_rules: Vec<PortForwardRule>,
        port_forward_auth: Option<PortForwardAuthTemplate>,
        instance_id: u64,
    ) -> Self {
        let info = session.info().clone();
        let view_camera = session.is_view_camera();
        let file_transfer = session.is_file_transfer();
        let terminal = session.is_terminal();
        let port_forward = session.is_port_forward();
        let rdp = session.is_rdp();
        let port_forward_target = session.port_forward_target().unwrap_or("").to_string();
        let port_forward_peer_id = if port_forward && !rdp {
            crate::config::AppConfig::port_forward_peer_key(&info.device_id, session.remote_addr())
        } else {
            String::new()
        };
        // 参照 RustDesk PeerConfig.port_forwards：允许映射到被控端任意可达目标，
        // 登录目标相同的映射复用主会话，其它目标各建独立登录会话。
        let initial_port_forward_rules = if port_forward && !rdp {
            crate::config::normalize_port_forward_rules(initial_port_forward_rules)
        } else {
            Vec::new()
        };
        let initial_remote_port =
            restdesk_protocol::port_forward::parse_target(&port_forward_target)
                .map(|(_, port)| port.to_string())
                .unwrap_or_default();
        let terminal_persistent = session.terminal_persistent();
        let local_clipboard = create_clipboard();
        let last_clip_seq = local_clipboard.sequence_number();
        let mut displays = info.displays.clone();
        if displays.is_empty() && !file_transfer && !terminal && !port_forward {
            displays.push(DisplayInfo {
                index: info.display_index,
                name: if view_camera {
                    "摄像头 1".to_string()
                } else {
                    "显示器 1".to_string()
                },
                width: info.screen_width,
                height: info.screen_height,
                origin_x: 0,
                origin_y: 0,
                primary: true,
            });
        }
        // 下拉框末尾追加“全部显示器”合并视图（摄像头与文件传输会话不提供合并视图）
        if !view_camera
            && !file_transfer
            && !terminal
            && !port_forward
            && let Some(merged) = merged_display_info(&displays)
        {
            displays.push(merged);
        }
        let fps = info.fps.clamp(1, 60);
        let quality = info.quality.clamp(10, 95);
        let current_display = info.display_index;
        let session_permissions = session.permissions();
        let desktop_session = !view_camera && !file_transfer && !terminal && !port_forward;
        let clipboard_allowed = desktop_session && session_permissions.clipboard;
        let clipboard_sync = clipboard_allowed;
        let file_transfer_allowed = desktop_session && session_permissions.file_transfer;
        // 远程音频默认与被控端授权一致：授予权限时默认播放系统声音；摄像头、文件传输与终端会话不启用
        let audio_allowed = !view_camera
            && !file_transfer
            && !terminal
            && !port_forward
            && session_permissions.audio;
        let audio_enabled = audio_allowed;
        let recording_allowed =
            !file_transfer && !terminal && !port_forward && session_permissions.recording;
        let block_input_allowed = !view_camera
            && !file_transfer
            && !terminal
            && !port_forward
            && session_permissions.keyboard_mouse
            && session_permissions.block_input;
        // 参照 RustDesk `showVirtualDisplayMenu`：仅被控端支持（后台服务模式）、桌面会话才显示
        let virtual_display_supported = !view_camera
            && !file_transfer
            && !terminal
            && !port_forward
            && session.virtual_display_supported();
        let virtual_display_count = if virtual_display_supported {
            session.virtual_display_initial_count()
        } else {
            0
        };
        let video_codec_preference = session.video_codec_preference();
        let video_codec_switchable = session.video_codecs_enabled();
        let current_video_codec = session.video_codec();
        let hardware_codec_enabled = session.hardware_codec_enabled();
        let prefer_i444 = session.prefer_i444();
        let mut view = Self {
            session,
            instance_id,
            info,
            pipeline: FramePipeline::start(ctx.clone()),
            texture: None,
            texture_size: (0, 0),
            error: None,
            stats: SessionStats::new(Instant::now()),
            clipboard_sync,
            clipboard_allowed,
            file_copy_paste: true,
            file_transfer_allowed,
            local_clipboard,
            last_clip_seq,
            last_synced_multi: None,
            last_synced_files: None,
            last_clip_poll: Instant::now(),
            clipboard_flash: None,
            pending_clipboard_broadcasts: Vec::new(),
            remote_cursor: None,
            remote_cursor_shape_id: None,
            remote_cursor_shapes: HashMap::new(),
            show_remote_cursor: true,
            zoom_cursor: false,
            show_quality_monitor: false,
            quality_delay_ms: None,
            quality_target_bitrate_kbps: None,
            follow_remote_cursor: false,
            follow_remote_window: false,
            swap_left_right_mouse: false,
            reverse_mouse_wheel: false,
            input_blocked: false,
            show_my_cursor: false,
            shortcuts,
            fired_shortcut_keys: HashSet::new(),
            suppress_shortcut_modifiers: false,
            held_buttons: HashMap::new(),
            pressed_keys: HashMap::new(),
            pressed_extra_keys: HashMap::new(),
            modifiers: ModState::default(),
            meta_sticky: false,
            keyboard_mode,
            last_mouse: HashMap::new(),
            input_owner: None,
            fullscreen: false,
            privacy_requested: false,
            privacy_lock_input,
            privacy_input_locked: false,
            privacy_message: None,
            block_input_allowed,
            block_input_active: false,
            virtual_display_supported,
            virtual_display_count,
            current_display,
            main_display: current_display,
            displays_as_individual_windows,
            allow_monitor_switch_main_toolbar,
            allow_multi_edge_toolbar_dock: false,
            allow_monitor_switch_min_toolbar: false,
            collapse_toolbar: false,
            toolbar_visible: true,
            toolbar_pinned: false,
            toolbar_edge: ToolbarEdge::Top,
            toolbar_fraction: 0.5,
            toolbar_dragging: false,
            toolbar_preview_edge: None,
            toolbar_preview_fraction: None,
            toolbar_drag_grab: None,
            toolbar_rect: None,
            toolbar_last_size: egui::Vec2::new(360.0, 40.0),
            toolbar_auto_hide_deadline: None,
            hide_toolbar: crate::hard_config::hide_toolbar_options(),
            remote_image_rect: None,
            pending_persist_action: None,
            detached_displays: Vec::new(),
            detached_fullscreen: HashSet::new(),
            egui_ctx: ctx.clone(),
            own_viewport_id: None,
            displays,
            fps,
            quality,
            scale: 100,
            view_style: RemoteViewStyle::Adaptive,
            custom_scale_percent: 100,
            scroll_style: RemoteScrollStyle::Auto,
            edge_scroll_edge_thickness: crate::config::DEFAULT_EDGE_SCROLL_THICKNESS,
            scroll_offsets: HashMap::new(),
            edge_scroll_active: HashMap::new(),
            image_overflow: false,
            preset: preset_index(fps, quality, 100),
            quality_panel: false,
            video_codec_preference,
            video_codec_switchable,
            current_video_codec,
            hardware_codec_enabled,
            prefer_i444,
            current_chroma_444: false,
            remote_clipboard: None,
            pending_clipboard_dl: HashSet::new(),
            pending_clipboard_roots: HashMap::new(),
            pending_clipboard_paths: Vec::new(),
            pending_clipboard_failed: HashSet::new(),
            download_panel: false,
            download_path: String::new(),
            transfers: Vec::new(),
            notice: None,
            file_manager: None,
            read_only: false,
            lock_after_session_end: false,
            chat_open: false,
            chat_input: String::new(),
            chat_log: Vec::new(),
            chat_unread: 0,
            port_forward_target,
            port_forward_peer_id,
            port_forward_auth,
            port_forward_entries: Vec::new(),
            port_forward_rules_dirty: false,
            port_forward_local_port: String::new(),
            port_forward_remote_host: "localhost".to_string(),
            port_forward_remote_port: initial_remote_port,
            rdp_binding: None,
            port_forward_error: None,
            system_action_confirm: None,
            switch_confirm: false,
            switch_back_requested: false,
            audio: AudioPlayer::new(),
            audio_enabled,
            audio_allowed,
            voice_calling: false,
            voice_pending: false,
            recording: false,
            recording_allowed,
            view_camera,
            file_transfer,
            terminal,
            port_forward,
            rdp,
            rdp_username: String::new(),
            rdp_password: String::new(),
            terminal_persistent,
            terminal_ui: terminal::TerminalUi::new(),
            terminal_clipboard_write,
            recording_dir,
        };
        if file_transfer {
            view.open_file_manager();
        }
        if terminal {
            view.open_terminal_tab();
        }
        if port_forward && !rdp {
            // 参照 RustDesk PeerConfig.port_forwards：连接成功后自动重建上次保存的本地映射。
            // 启动失败的规则保留在列表中并显示错误，下次重连继续尝试。
            for rule in initial_port_forward_rules {
                view.start_port_forward_rule(rule, false);
            }
        }
        view
    }

    /// 同步终端 OSC 52 剪贴板写入授权策略（设置页保存或会话内授权后调用）。
    pub fn set_terminal_clipboard_write_policy(
        &mut self,
        policy: TerminalClipboardWritePermission,
    ) {
        if self.terminal_clipboard_write == policy {
            return;
        }
        self.terminal_clipboard_write = policy;
        self.terminal_ui.clear_clipboard_requests();
    }

    /// 同步主工具栏显示器切换按钮选项（设置页保存后调用）。
    pub fn set_allow_monitor_switch_main_toolbar(&mut self, enabled: bool) {
        self.allow_monitor_switch_main_toolbar = enabled;
    }

    /// 同步是否允许工具栏停靠到任意边缘；关闭时参照 RustDesk 重置回顶部边缘。
    pub fn set_allow_multi_edge_toolbar_dock(&mut self, enabled: bool) {
        self.allow_multi_edge_toolbar_dock = enabled;
        if !enabled {
            self.toolbar_edge = ToolbarEdge::Top;
        }
    }

    /// 应用某个对端的显示样式、滚动方式与边缘滚动厚度。
    pub fn apply_display_config(
        &mut self,
        view_style: RemoteViewStyle,
        custom_scale_percent: u16,
        scroll_style: RemoteScrollStyle,
        edge_scroll_edge_thickness: u16,
    ) {
        self.view_style = view_style;
        self.custom_scale_percent = clamp_custom_scale_percent(custom_scale_percent as i32);
        self.scroll_style = scroll_style;
        self.edge_scroll_edge_thickness = edge_scroll_edge_thickness.clamp(
            crate::config::EDGE_SCROLL_THICKNESS_MIN,
            crate::config::EDGE_SCROLL_THICKNESS_MAX,
        );
        self.reset_remote_scroll();
    }

    /// 切换显示样式并返回需要按对端持久化的动作；缩放变化后滚动位置回到左上角。
    pub(super) fn set_view_style(&mut self, style: RemoteViewStyle) -> SessionAction {
        if style == self.view_style {
            return SessionAction::None;
        }
        self.view_style = style;
        self.reset_remote_scroll();
        SessionAction::ViewStyle(style)
    }

    /// 切换滚动方式并返回需要按对端持久化的动作。
    pub(super) fn set_scroll_style(&mut self, style: RemoteScrollStyle) -> SessionAction {
        if style == self.scroll_style {
            return SessionAction::None;
        }
        self.scroll_style = style;
        self.reset_remote_scroll();
        SessionAction::ScrollStyle(style)
    }

    /// 修改自定义显示比例；参照 RustDesk `_applyScale`，修改时若当前不是自定义比例则同时切换过去。
    /// 已在自定义比例下调整百分比时保留现有滚动偏移（仅样式变化才重置滚动）。
    pub(super) fn set_custom_scale_percent(&mut self, percent: u16) -> SessionAction {
        let percent = clamp_custom_scale_percent(percent as i32);
        if percent == self.custom_scale_percent && self.view_style == RemoteViewStyle::Custom {
            return SessionAction::None;
        }
        let style_changed = self.view_style != RemoteViewStyle::Custom;
        self.custom_scale_percent = percent;
        self.view_style = RemoteViewStyle::Custom;
        if style_changed {
            self.reset_remote_scroll();
        }
        SessionAction::CustomScalePercent(percent)
    }

    /// 修改边缘滚动触发厚度（像素）并返回需要按对端持久化的动作。
    pub(super) fn set_edge_scroll_edge_thickness(&mut self, thickness: u16) -> SessionAction {
        let thickness = thickness.clamp(
            crate::config::EDGE_SCROLL_THICKNESS_MIN,
            crate::config::EDGE_SCROLL_THICKNESS_MAX,
        );
        if thickness == self.edge_scroll_edge_thickness {
            return SessionAction::None;
        }
        self.edge_scroll_edge_thickness = thickness;
        SessionAction::EdgeScrollThickness(thickness)
    }

    /// 重置所有窗口的滚动偏移与边缘滚动激活状态。
    pub(super) fn reset_remote_scroll(&mut self) {
        self.scroll_offsets.clear();
        self.edge_scroll_active.clear();
    }

    /// 同步最小化工具栏显示器切换按钮选项。
    pub fn set_allow_monitor_switch_min_toolbar(&mut self, enabled: bool) {
        self.allow_monitor_switch_min_toolbar = enabled;
    }

    /// 应用某个对端的工具栏状态（折叠、固定、停靠边缘与位置、整条显隐）。
    pub fn apply_toolbar_config(
        &mut self,
        collapse: bool,
        pinned: bool,
        edge: ToolbarEdge,
        fraction_milli: u16,
        multi_edge_enabled: bool,
        visible: bool,
    ) {
        self.collapse_toolbar = collapse;
        self.toolbar_pinned = pinned;
        self.allow_multi_edge_toolbar_dock = multi_edge_enabled;
        self.toolbar_edge = if multi_edge_enabled {
            edge
        } else {
            ToolbarEdge::Top
        };
        self.toolbar_fraction = toolbar::fraction_from_milli(fraction_milli);
        self.toolbar_visible = visible;
        if !visible {
            self.toolbar_dragging = false;
            self.toolbar_preview_edge = None;
            self.toolbar_preview_fraction = None;
            self.toolbar_drag_grab = None;
        }
    }

    /// 整个工具栏当前是否可见。
    pub fn toolbar_visible(&self) -> bool {
        self.toolbar_visible
    }

    /// 切换整个工具栏显隐（标签页右键菜单/快捷键触发），返回切换后的可见状态。
    pub fn toggle_toolbar_visible(&mut self) -> bool {
        self.toolbar_visible = !self.toolbar_visible;
        if !self.toolbar_visible {
            self.toolbar_auto_hide_deadline = None;
        }
        self.toolbar_visible
    }

    /// 手动折叠/展开工具栏，返回需由主应用持久化的折叠状态。
    pub(super) fn set_collapsed(&mut self, collapsed: bool) -> SessionAction {
        self.collapse_toolbar = collapsed;
        self.toolbar_auto_hide_deadline = None;
        SessionAction::CollapseToolbar(collapsed)
    }

    /// 切换工具栏固定状态，返回需持久化的状态。
    pub(super) fn toggle_toolbar_pinned(&mut self) -> SessionAction {
        self.toolbar_pinned = !self.toolbar_pinned;
        if self.toolbar_pinned {
            self.toolbar_auto_hide_deadline = None;
        }
        SessionAction::ToolbarPinned(self.toolbar_pinned)
    }

    /// 在工具条上显示一条短暂提示（4 秒后自动消失）。
    pub(super) fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), Instant::now() + Duration::from_secs(4)));
    }

    /// 向被控端发送远程系统动作（Ctrl+Alt+Del / 锁定 / 重启）。
    pub(super) fn send_system_action(&mut self, action: SystemActionKind) {
        match self.session.send_system_action(action) {
            Ok(()) => self.set_notice(format!("已发送：{}", action.label())),
            Err(e) => self.set_notice(format!("{} 发送失败：{e}", action.label())),
        }
    }

    /// 把“会话结束后锁定”当前有效状态同步给被控端（只读模式下强制关闭，与 RustDesk 一致）。
    pub(super) fn sync_lock_after_session_end(&mut self) {
        let enabled = self.lock_after_session_end && !self.read_only;
        if let Err(e) = self.session.send_lock_after_session_end(enabled) {
            log::warn!("同步会话结束后锁定选项失败: {e}");
            self.set_notice(format!("设置会话结束后锁定失败：{e}"));
        }
    }

    /// 切换远程声音：通知被控端启停系统声音采集，并在关闭时清空本机待播放缓冲。
    pub(super) fn toggle_audio(&mut self) {
        if !self.audio_allowed {
            return;
        }
        let next = !self.audio_enabled;
        match self.session.send_audio_control(next) {
            Ok(()) => {
                self.audio_enabled = next;
                if !next {
                    self.audio.clear();
                }
            }
            Err(e) => self.set_notice(format!("切换声音失败：{e}")),
        }
    }

    /// 切换语音通话：未通话时发送请求，通话中/等待接听时挂断。
    pub(super) fn toggle_voice_call(&mut self) {
        if !self.audio_allowed {
            return;
        }
        if self.voice_calling || self.voice_pending {
            match self.session.stop_voice_call() {
                Ok(()) => {
                    self.voice_calling = false;
                    self.voice_pending = false;
                    self.set_notice("已挂断语音通话");
                }
                Err(e) => self.set_notice(format!("挂断语音通话失败：{e}")),
            }
        } else {
            match self.session.start_voice_call() {
                Ok(()) => {
                    self.voice_pending = true;
                    self.set_notice("正在请求语音通话…");
                }
                Err(e) => self.set_notice(format!("发起语音通话失败：{e}")),
            }
        }
    }

    /// 传出会话连接成功后按配置自动开始本地录制；被控端未授予录制权限时静默跳过。
    pub fn auto_start_recording(&mut self) {
        if !self.recording && self.recording_allowed {
            self.toggle_recording();
        }
    }

    /// 切换会话录制：开始前需被控端授予录制权限，录像保存在本机配置的录像目录。
    pub(super) fn toggle_recording(&mut self) {
        if self.recording {
            match self.session.stop_recording() {
                Ok(summary) if summary.files.is_empty() && summary.frames == 0 => {
                    self.set_notice("已停止录制（未录制到画面）");
                }
                Ok(summary) if summary.files.is_empty() => {
                    // 参照 RustDesk：不足 1 秒的录像收尾时自动删除
                    self.set_notice("已停止录制（录像不足 1 秒，未保存）");
                }
                Ok(summary) if summary.files.len() == 1 => {
                    self.set_notice(format!("录像已保存：{}", summary.files[0].display()));
                }
                Ok(summary) => {
                    let dir = summary.files[0]
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default();
                    self.set_notice(format!(
                        "录像已保存（{} 个文件）：{}",
                        summary.files.len(),
                        dir
                    ));
                }
                Err(e) => self.set_notice(format!("停止录制失败：{e}")),
            }
            self.recording = self.session.is_recording();
            return;
        }
        if !self.recording_allowed {
            return;
        }
        match self.session.start_recording_in(&self.recording_dir) {
            Ok(()) => {
                self.recording = true;
                self.set_notice(format!("开始录制：{}", self.recording_dir.display()));
            }
            Err(e) => self.set_notice(format!("开始录制失败：{e}")),
        }
    }

    /// 被控端设备码。
    pub fn device_id(&self) -> &str {
        &self.info.device_id
    }

    /// 当前连接使用的远端地址（IP:端口）。
    pub fn remote_addr(&self) -> &str {
        self.session.remote_addr()
    }

    /// 当前连接的会话类型（桌面、文件传输、摄像头、终端、端口转发或 RDP）。
    pub fn conn_type(&self) -> restdesk_protocol::ConnType {
        self.info.conn_type
    }

    /// 远程终端会话重连信息：`(被控端地址, 持久终端服务编号)`；
    /// 非远程终端、非持久模式或尚未分配编号时返回 None。
    pub fn terminal_reconnect_info(&self) -> Option<(String, String)> {
        if !self.terminal {
            return None;
        }
        let service_id = self.session.terminal_service_id();
        let service_id =
            terminal::terminal_service_to_persist(self.terminal_persistent, &service_id)?;
        Some((
            self.session.remote_addr().to_string(),
            service_id.to_string(),
        ))
    }

    /// 选择要共享的 Windows 登录会话（参照 RustDesk `Misc.selected_sid`）。
    pub(crate) fn send_selected_sid(&self, sid: u32) -> Result<(), String> {
        self.session.send_selected_sid(sid)
    }

    /// 发送切换控制端请求（携带一次性 UUID 与本机控制端口）。
    pub(crate) fn send_switch_sides_request(
        &self,
        uuid: &str,
        control_port: u16,
    ) -> Result<(), String> {
        self.session.send_switch_sides(uuid, control_port)
    }

    /// 取走“收到切回控制端请求”标记（一次性）。
    pub fn take_switch_back(&mut self) -> bool {
        std::mem::take(&mut self.switch_back_requested)
    }

    /// 取走会话异常结束原因（若已断开则返回 `Some`）。
    /// 取出本会话收到的远端剪贴板内容（用于转发到其他已连接会话）。
    pub fn take_clipboard_broadcasts(&mut self) -> Vec<MultiClipboardsContent> {
        std::mem::take(&mut self.pending_clipboard_broadcasts)
    }

    /// 标记本会话所在的独立顶层窗口（关闭或退出全屏时需向该窗口发送命令）。
    pub fn set_own_viewport_id(&mut self, viewport_id: Option<egui::ViewportId>) {
        self.own_viewport_id = viewport_id;
    }

    /// 向本会话所在窗口发送全屏命令（独立窗口使用其自身 viewport id，标签页使用当前窗口）。
    fn send_fullscreen_command(&self, ctx: &egui::Context, fullscreen: bool) {
        if let Some(viewport_id) = self.own_viewport_id {
            ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Fullscreen(fullscreen));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(fullscreen));
        }
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.error.take()
    }

    /// 被控端主机名（用于顶部导航显示“正在控制 XXX”）。
    pub fn host_name(&self) -> &str {
        &self.info.hostname
    }

    /// 主窗口是否处于全屏状态（多会话标签栏在会话全屏时隐藏）。
    pub fn is_main_fullscreen(&self) -> bool {
        self.fullscreen
    }

    /// 本机模态窗口打开/关闭时暂停或恢复远端输入转发。
    pub fn set_input_blocked(&mut self, blocked: bool) {
        if blocked && !self.input_blocked {
            self.release_all();
            self.input_owner = None;
        }
        self.input_blocked = blocked;
    }

    /// 离开当前活动会话前恢复输入与窗口状态：释放按下的键鼠并退出全屏，
    /// 避免切换到其它标签后远端卡键或主窗口停留在全屏导致标签栏不可用。
    pub fn deactivate_ui(&mut self, ctx: &egui::Context) {
        self.release_all();
        self.input_owner = None;
        if self.fullscreen {
            self.fullscreen = false;
            self.send_fullscreen_command(ctx, false);
        }
    }

    /// 后台轮询：消费会话事件、刷新纹理、结算统计、同步剪贴板。
    ///
    /// `active` 为真表示当前标签页处于前台：只有活动会话参与本机剪贴板双向同步，
    /// 避免多个后台会话互相覆盖本机剪贴板。画面解码、录制、文件传输与断线检测对所有标签持续生效。
    pub fn poll(&mut self, ctx: &egui::Context, active: bool) {
        // 1. 消费会话事件
        loop {
            match self.session.events().try_recv() {
                Ok(ClientEvent::Frame(frame)) => {
                    self.stats.on_frame(frame.payload_len() as u64);
                    self.pipeline.submit(frame);
                }
                Ok(ClientEvent::VideoCodecChanged(codec)) => {
                    self.current_video_codec = codec;
                    self.set_notice(format!("视频编码已切换为 {}", codec.name()));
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
                Ok(ClientEvent::SystemAction { action, ok, error }) => {
                    if ok {
                        self.set_notice(format!("已执行：{}", action.label()));
                    } else {
                        self.set_notice(format!(
                            "{} 失败：{}",
                            action.label(),
                            error.unwrap_or_else(|| "被控端拒绝".to_string())
                        ));
                    }
                }
                Ok(ClientEvent::SwitchBack) => {
                    self.switch_back_requested = true;
                }
                Ok(ClientEvent::CursorPosition { x, y, visible }) => {
                    self.remote_cursor = Some((x, y, visible));
                }
                Ok(ClientEvent::FollowCurrentDisplay(display)) => {
                    // 参照 RustDesk `handleFollowCurrentDisplay`：全显示器合并视图与独立窗口模式忽略；
                    // 目标显示器存在且不是当前显示器时直接切换到该显示器。
                    if self.can_follow_remote_display()
                        && display != self.current_display
                        && self.displays.iter().any(|d| d.index == display)
                    {
                        self.select_display(ctx, display);
                    }
                }
                Ok(ClientEvent::CursorData(msg)) => {
                    if !msg.is_valid() {
                        continue;
                    }
                    self.remote_cursor_shape_id = Some(msg.id);
                    if self.remote_cursor_shapes.contains_key(&msg.id) {
                        continue;
                    }
                    // 光标形状种类有限；极端情况下超过上限时清空重建，避免无限占用纹理
                    if self.remote_cursor_shapes.len() >= 64 {
                        self.remote_cursor_shapes.clear();
                    }
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [msg.width as usize, msg.height as usize],
                        &msg.rgba,
                    );
                    let texture = ctx.load_texture(
                        format!("remote-cursor-{:016x}", msg.id),
                        image,
                        egui::TextureOptions::NEAREST,
                    );
                    self.remote_cursor_shapes.insert(
                        msg.id,
                        RemoteCursorShape {
                            texture,
                            width: msg.width,
                            height: msg.height,
                            hot_x: msg.hot_x,
                            hot_y: msg.hot_y,
                        },
                    );
                }
                Ok(ClientEvent::AudioFormat {
                    sample_rate,
                    channels,
                }) => {
                    if self.audio_enabled && self.audio_allowed {
                        self.audio.set_format(sample_rate, channels);
                    }
                }
                Ok(ClientEvent::AudioFrame(packet)) => {
                    if self.audio_enabled && self.audio_allowed {
                        self.audio.push_frame(packet);
                    }
                }
                Ok(ClientEvent::VoiceCallResponse {
                    accepted,
                    req_timestamp: _,
                }) => {
                    self.voice_pending = false;
                    self.voice_calling = accepted;
                    if accepted {
                        self.set_notice("语音通话已接通");
                    } else {
                        self.set_notice("对方拒绝了语音通话");
                    }
                }
                Ok(ClientEvent::VoiceCallEnded) => {
                    if self.voice_calling || self.voice_pending {
                        self.set_notice("语音通话已结束");
                    }
                    self.voice_calling = false;
                    self.voice_pending = false;
                }
                Ok(ClientEvent::Clipboards(content)) => {
                    if self.clipboard_sync && !content.is_empty() {
                        self.pending_clipboard_broadcasts.push(content.clone());
                    }
                    if active && self.clipboard_sync {
                        let ok = self.local_clipboard.set_multi(
                            content.text.as_deref(),
                            content.html.as_deref(),
                            content.rtf.as_deref(),
                            content.svg.as_deref(),
                            content.excel_xml.as_deref(),
                            content.image_png.as_deref(),
                        );
                        if ok {
                            self.record_clipboard_seq();
                            self.last_synced_multi = Some(multi_clipboard_signature(
                                content.text.as_deref(),
                                content.html.as_deref(),
                                content.rtf.as_deref(),
                                content.svg.as_deref(),
                                content.excel_xml.as_deref(),
                                content.image_png.as_deref(),
                            ));
                        } else {
                            self.last_synced_multi = None;
                        }
                        self.last_synced_files = None;
                        self.clipboard_flash = Some(Instant::now());
                        self.set_notice(clipboard_sync_notice("被控端", &content));
                    }
                }
                Ok(ClientEvent::RemoteClipboardFiles { batch, files }) => {
                    if !self.file_copy_paste_active() {
                        // 关闭文件复制粘贴或处于只读模式时忽略被控端的剪贴板文件列表
                        self.remote_clipboard = None;
                    } else if files.is_empty() {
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
                    self.last_mouse.clear();
                    let label = if self.view_camera {
                        camera_label(&info)
                    } else {
                        display_label(&info)
                    };
                    self.set_notice(format!(
                        "已切换{}：{label}",
                        if self.view_camera {
                            "摄像头"
                        } else {
                            "显示器"
                        }
                    ));
                }
                Ok(ClientEvent::DisplayList(list)) => {
                    if !list.is_empty() {
                        // 热插拔后重建下拉框列表与“全部显示器”合并项
                        let mut next = list;
                        if !self.view_camera
                            && !self.file_transfer
                            && !self.terminal
                            && !self.port_forward
                            && let Some(merged) = merged_display_info(&next)
                        {
                            next.push(merged);
                        }
                        self.displays = next;
                        // 当前显示器已被移除时先切到主显示器/首项，等待新采集源首帧
                        if self.current_display != restdesk_protocol::ALL_DISPLAYS_INDEX
                            && !self
                                .displays
                                .iter()
                                .any(|d| d.index == self.current_display)
                            && let Some(fallback) = self
                                .displays
                                .iter()
                                .find(|d| d.primary)
                                .or_else(|| self.displays.first())
                                .map(|d| d.index)
                        {
                            self.current_display = fallback;
                            self.texture = None;
                            self.texture_size = (0, 0);
                            self.last_mouse.clear();
                        }
                        self.set_notice(format!(
                            "{}列表已更新（{} 个）",
                            if self.view_camera {
                                "摄像头"
                            } else {
                                "显示器"
                            },
                            self.displays
                                .iter()
                                .filter(|d| d.index != restdesk_protocol::ALL_DISPLAYS_INDEX)
                                .count()
                        ));
                    }
                }
                Ok(ClientEvent::BlockInputState { state, details }) => {
                    self.apply_block_input_state(state, &details);
                }
                Ok(ClientEvent::VirtualDisplay {
                    display,
                    on,
                    ok,
                    count,
                    error,
                }) => {
                    self.apply_virtual_display_result(display, on, ok, count, &error);
                }
                Ok(ClientEvent::PermissionsChanged(perms)) => {
                    let was_recording_allowed = self.recording_allowed;
                    let was_block_input_allowed = self.block_input_allowed;
                    self.block_input_allowed = !self.view_camera
                        && !self.file_transfer
                        && !self.terminal
                        && !self.port_forward
                        && perms.keyboard_mouse
                        && perms.block_input;
                    if was_block_input_allowed && !self.block_input_allowed {
                        self.set_notice("被控端已收回阻止用户输入权限");
                    }
                    self.recording_allowed = !self.file_transfer
                        && !self.terminal
                        && !self.port_forward
                        && perms.recording;
                    let desktop_session = !self.view_camera
                        && !self.file_transfer
                        && !self.terminal
                        && !self.port_forward;
                    let was_clipboard_allowed = self.clipboard_allowed;
                    self.clipboard_allowed = desktop_session && perms.clipboard;
                    if !self.clipboard_allowed {
                        // 被控端收回剪贴板权限：强制关闭同步，但保留用户的本地开关偏好
                        self.clipboard_sync = false;
                    } else if !was_clipboard_allowed {
                        self.clipboard_sync = true;
                    }
                    if was_clipboard_allowed && !self.clipboard_allowed {
                        self.set_notice("被控端已收回剪贴板权限");
                    }
                    let was_file_transfer_allowed = self.file_transfer_allowed;
                    self.file_transfer_allowed = desktop_session && perms.file_transfer;
                    if was_file_transfer_allowed && !self.file_transfer_allowed {
                        // 被控端收回文件传输权限：停止剪贴板文件同步并丢弃待写入的远端文件列表
                        self.remote_clipboard = None;
                        self.pending_clipboard_dl.clear();
                        self.pending_clipboard_roots.clear();
                        self.pending_clipboard_paths.clear();
                        self.pending_clipboard_failed.clear();
                        self.set_notice("被控端已收回文件传输权限，已停止剪贴板文件同步");
                    }
                    let was_audio_allowed = self.audio_allowed;
                    self.audio_allowed = !self.view_camera
                        && !self.file_transfer
                        && !self.terminal
                        && !self.port_forward
                        && perms.audio;
                    if self.terminal && !perms.terminal {
                        // 被控端收回终端权限：清空全部终端标签并展示提示
                        self.terminal_ui.revoke_permission();
                    }
                    if !self.audio_allowed {
                        self.audio_enabled = false;
                        self.audio.clear();
                        if self.voice_calling || self.voice_pending {
                            let _ = self.session.stop_voice_call();
                            self.voice_calling = false;
                            self.voice_pending = false;
                        }
                    } else if !was_audio_allowed {
                        self.audio_enabled = true;
                    }
                    if !perms.recording && self.recording {
                        // 被控端已收回录制权限，读线程已停止录制，这里同步按钮与提示
                        self.recording = self.session.is_recording();
                        self.set_notice("被控端已收回会话录制权限，录制已停止");
                    } else if was_recording_allowed != self.recording_allowed {
                        self.set_notice(if self.recording_allowed {
                            "被控端已授予会话录制权限"
                        } else {
                            "被控端已收回会话录制权限"
                        });
                    }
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
                        let root = self
                            .pending_clipboard_roots
                            .remove(&update.id)
                            .or_else(|| update.local_path.clone());
                        if let Some(root) = root {
                            if update.ok {
                                if !self.pending_clipboard_paths.contains(&root) {
                                    self.pending_clipboard_paths.push(root);
                                }
                            } else {
                                self.pending_clipboard_failed.insert(root);
                            }
                        }
                        if self.pending_clipboard_dl.is_empty() {
                            let failed_roots = std::mem::take(&mut self.pending_clipboard_failed);
                            let mut paths = std::mem::take(&mut self.pending_clipboard_paths);
                            let total = paths.len();
                            paths.retain(|p| !failed_roots.contains(p) && p.exists());
                            if !paths.is_empty() {
                                if self.local_clipboard.set_files(&paths) {
                                    self.record_clipboard_seq();
                                    self.last_synced_files = Some(files_signature(&paths));
                                    self.last_synced_multi = None;
                                }
                                self.set_notice(format!(
                                    "已从远端剪贴板保存并写入本机剪贴板 {} 个条目（共下载 {} 项）",
                                    paths.len(),
                                    total
                                ));
                            } else {
                                self.set_notice("远端剪贴板下载完成，但没有可写入本机剪贴板的条目");
                            }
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
                Ok(ClientEvent::QualityStatus {
                    delay_ms,
                    target_bitrate,
                }) => {
                    self.quality_delay_ms = Some(delay_ms);
                    self.quality_target_bitrate_kbps = Some(target_bitrate);
                }
                Ok(ClientEvent::Terminal(resp)) => match resp {
                    TerminalResponseMsg::Opened(o) => {
                        let outcome = self.terminal_ui.on_opened(&o);
                        if o.success {
                            if let Some(id) = outcome.terminal_id {
                                if !outcome.pending_input.is_empty() {
                                    if let Err(e) =
                                        self.session.send_terminal_data(id, &outcome.pending_input)
                                    {
                                        self.terminal_ui
                                            .on_open_error(id, &format!("发送终端输入失败：{e}"));
                                    }
                                }
                            }
                            for restore_id in outcome.restore_ids {
                                let (rows, cols) = self
                                    .terminal_ui
                                    .tabs
                                    .iter()
                                    .find(|tab| tab.id == Some(restore_id))
                                    .map(|tab| (tab.rows, tab.cols))
                                    .unwrap_or((24, 80));
                                if let Err(e) = self.session.send_terminal_open(
                                    restore_id,
                                    rows as u32,
                                    cols as u32,
                                ) {
                                    self.terminal_ui.on_open_error(
                                        restore_id,
                                        &format!("恢复远程终端失败：{e}"),
                                    );
                                }
                            }
                        }
                    }
                    TerminalResponseMsg::Data(d) => {
                        self.terminal_ui.on_data(d.terminal_id, &d.data);
                    }
                    TerminalResponseMsg::Closed(c) => {
                        self.terminal_ui.on_closed(c.terminal_id, c.exit_code);
                    }
                    TerminalResponseMsg::Error(e) => {
                        let message = if e.message.is_empty() {
                            "远程终端错误".to_string()
                        } else {
                            e.message
                        };
                        self.terminal_ui.on_open_error(e.terminal_id, &message);
                    }
                },
                Ok(ClientEvent::Disconnected(reason)) => {
                    self.audio.stop();
                    self.voice_calling = false;
                    self.voice_pending = false;
                    if self.error.is_none() {
                        self.error = Some(reason);
                    }
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.audio.stop();
                    self.voice_calling = false;
                    self.voice_pending = false;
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
            self.current_chroma_444 = decoded.chroma_444;
            match &mut self.texture {
                Some(tex) => tex.set(decoded.image, TextureOptions::LINEAR),
                None => {
                    self.texture = Some(ctx.load_texture(
                        format!("restdesk-remote-frame-{}", self.instance_id),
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

        // 4. 本机剪贴板变化 -> 发送到被控端（400ms 防抖；优先文件列表，其次图片，最后文本）
        if now.saturating_duration_since(self.last_clip_poll) >= Duration::from_millis(400) {
            self.last_clip_poll = now;
            let seq = self.local_clipboard.sequence_number();
            if clipboard::should_poll_local_clipboard(
                active,
                self.view_camera,
                self.clipboard_sync,
                self.file_copy_paste_active(),
            ) {
                if seq != self.last_clip_seq {
                    self.last_clip_seq = seq;
                    self.sync_local_clipboard();
                }
            } else {
                // 后台或关闭同步期间只跟随序列号，避免切回活动标签时误发旧内容
                self.last_clip_seq = seq;
            }
        }

        // 5. 画面静止时也保持定时重绘（刷新统计与剪贴板轮询）
        ctx.request_repaint_after(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests;
