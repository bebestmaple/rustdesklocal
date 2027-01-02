use super::*;
use base64::Engine as _;
use restdesk_protocol::TerminalOpened;
use std::num::NonZeroU16;

/// 终端 OSC 52 剪贴板负载上限（与 RustDesk `RustDeskTerminal` 一致：16 MiB 解码后字节数）
const OSC52_MAX_CLIPBOARD_WRITE_BYTES: usize = 16 * 1024 * 1024;

/// 校验并解码终端 OSC 52 请求（参照 RustDesk `RustDeskTerminal._handlePrivateOsc`）：
/// 选择器仅允许 `[cpqs0-7]*`，非空时必须包含系统剪贴板 `c`；拒绝查询 `?` 与超限负载。
pub(super) fn decode_osc52_request(ty: &[u8], data: &[u8]) -> Option<String> {
    let selection = std::str::from_utf8(ty).ok()?;
    if !selection
        .bytes()
        .all(|b| matches!(b, b'c' | b'p' | b'q' | b's' | b'0'..=b'7'))
    {
        return None;
    }
    if !selection.is_empty() && !selection.contains('c') {
        return None;
    }
    if data == b"?" {
        return None;
    }
    let max_encoded = OSC52_MAX_CLIPBOARD_WRITE_BYTES.div_ceil(3) * 4;
    if data.len() > max_encoded {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    if bytes.len() > OSC52_MAX_CLIPBOARD_WRITE_BYTES {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    if text.is_empty() {
        return None;
    }
    Some(text)
}

/// vt100 回调：捕获终端应用通过 OSC 52 发起的剪贴板写入请求。
#[derive(Default)]
pub(super) struct TerminalCallbacks {
    /// 已解码的剪贴板文本（按到达顺序）
    clipboard_writes: Vec<String>,
}

impl vt100::Callbacks for TerminalCallbacks {
    fn copy_to_clipboard(&mut self, _: &mut vt100::Screen, ty: &[u8], data: &[u8]) {
        if let Some(text) = decode_osc52_request(ty, data) {
            self.clipboard_writes.push(text);
        }
    }
}

/// 按本地授权状态处理终端 OSC 52 请求：返回（需要写入本机剪贴板的文本，待用户确认的请求）。
///
/// 参照 RustDesk `allow-terminal-clipboard-write` 三态行为：允许时直接写入（多次请求取最后一次），
/// 拒绝时丢弃，未配置时保留首个请求等待用户在横幅中选择启用/拒绝，期间后续请求丢弃。
pub(super) fn route_terminal_clipboard_requests(
    policy: TerminalClipboardWritePermission,
    pending: Vec<String>,
    notice: Option<String>,
) -> (Option<String>, Option<String>) {
    match policy {
        TerminalClipboardWritePermission::Allowed => (pending.into_iter().last(), None),
        TerminalClipboardWritePermission::Denied => (None, None),
        TerminalClipboardWritePermission::Unconfigured => {
            let notice = notice.or_else(|| pending.into_iter().next());
            (None, notice)
        }
    }
}

/// 终端字符选区：anchor 为拖选起点，cursor 为当前拖动位置（行列均从 0 开始，包含两端）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TerminalSelection {
    pub anchor: (u16, u16),
    pub cursor: (u16, u16),
}

impl TerminalSelection {
    /// 归一化为从左到右、从上到下的 (起始行, 起始列, 结束行, 结束列含端点)。
    fn normalized(self) -> (u16, u16, u16, u16) {
        let (mut sr, mut sc) = self.anchor;
        let (mut er, mut ec) = self.cursor;
        if sr > er || (sr == er && sc > ec) {
            std::mem::swap(&mut sr, &mut er);
            std::mem::swap(&mut sc, &mut ec);
        }
        (sr, sc, er, ec)
    }

    fn is_collapsed(self) -> bool {
        self.anchor == self.cursor
    }
}

/// 提取终端选区文本（结束列转为 vt100 的右开区间），保持逻辑换行；
/// 与 RustDesk 终端选区复制（`buffer.getText(selection)`）语义一致。
pub(super) fn terminal_selection_text(screen: &vt100::Screen, sel: TerminalSelection) -> String {
    let (sr, sc, er, ec) = sel.normalized();
    let (rows, cols) = screen.size();
    let rows = rows.get();
    let cols = cols.get();
    if sr >= rows || sc >= cols {
        return String::new();
    }
    let er = er.min(rows - 1);
    let end_col = if er == sr {
        (ec + 1).min(cols)
    } else {
        (ec + 1).min(cols)
    };
    if end_col <= sc && sr == er {
        return String::new();
    }
    screen.contents_between(sr, sc, er, end_col)
}

/// 屏幕坐标换算为终端单元格（越界钳制到行列范围内）。
fn terminal_cell_at(
    pos: Pos2,
    rect: Rect,
    col_w: f32,
    row_h: f32,
    rows: u16,
    cols: u16,
) -> (u16, u16) {
    let col = ((pos.x - rect.min.x) / col_w).floor() as i64;
    let row = ((pos.y - rect.min.y) / row_h).floor() as i64;
    let col = col.clamp(0, cols.saturating_sub(1) as i64) as u16;
    let row = row.clamp(0, rows.saturating_sub(1) as i64) as u16;
    (row, col)
}

/// vt100 0.18 的尺寸参数要求非零，统一做下限保护。
fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap()
}

/// 一个本地终端标签页：对应被控端持久服务中的一个终端编号。
pub(super) struct TerminalTab {
    /// 被控端分配的终端编号（打开成功或恢复会话时已知）
    pub id: Option<i32>,
    /// 请求打开时携带的编号（0 表示由被控端分配）
    pub requested_id: i32,
    /// 是否正在等待服务端打开响应
    pub opening: bool,
    /// 本地 vt100 屏幕缓存
    pub parser: vt100::Parser<TerminalCallbacks>,
    /// 已解析、等待界面处理的终端 OSC 52 剪贴板写入请求
    pub pending_clipboard_writes: Vec<String>,
    /// 待用户确认的剪贴板写入请求（未配置授权时显示横幅）
    pub clipboard_request: Option<String>,
    /// 终端鼠标拖选的文本选区
    pub selection: Option<TerminalSelection>,
    /// 当前屏幕尺寸（行、列）
    pub rows: u16,
    pub cols: u16,
    /// 标签状态提示
    pub status: String,
    /// 标签错误提示（红色显示）
    pub error: Option<String>,
    /// 终端打开前用户输入暂存，打开成功后按顺序发送（参照 RustDesk 输入缓冲）
    pub pending_input: Vec<u8>,
    /// 本地稳定的标签标识，用于 egui 控件与输入焦点隔离
    pub local_key: u64,
}

impl TerminalTab {
    fn new(id: Option<i32>, requested_id: i32, local_key: u64, status: String) -> Self {
        let rows = 24;
        let cols = 80;
        Self {
            id,
            requested_id,
            opening: true,
            parser: vt100::Parser::new_with_callbacks(
                nz(rows),
                nz(cols),
                0,
                TerminalCallbacks::default(),
            ),
            pending_clipboard_writes: Vec::new(),
            clipboard_request: None,
            selection: None,
            rows,
            cols,
            status,
            error: None,
            pending_input: Vec::new(),
            local_key,
        }
    }

    pub fn is_open(&self) -> bool {
        self.id.is_some() && !self.opening
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.parser.process(data);
        self.pending_clipboard_writes
            .append(&mut self.parser.callbacks_mut().clipboard_writes);
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        if rows == self.rows && cols == self.cols {
            return;
        }
        self.rows = rows;
        self.cols = cols;
        self.parser.screen_mut().set_size(nz(rows), nz(cols));
    }
}

/// 打开响应处理结果：新绑定的终端编号、需要发送的暂存输入与需要恢复的会话编号。
pub(super) struct OpenOutcome {
    pub terminal_id: Option<i32>,
    pub pending_input: Vec<u8>,
    pub restore_ids: Vec<i32>,
}

/// 远程终端界面状态：多个终端标签页 + 当前活动标签（参照 RustDesk 终端多标签）。
pub(super) struct TerminalUi {
    pub tabs: Vec<TerminalTab>,
    pub active: usize,
    /// 无活动标签时的全局状态提示（全部终端退出或权限被收回）
    pub notice: String,
    /// 全局错误提示（无活动标签时显示）
    pub error: Option<String>,
    next_local: u64,
}

impl TerminalUi {
    pub fn new() -> Self {
        Self {
            tabs: Vec::new(),
            active: 0,
            notice: "尚未打开远程终端".to_string(),
            error: None,
            next_local: 1,
        }
    }

    fn allocate_local_key(&mut self) -> u64 {
        let key = self.next_local;
        self.next_local = self.next_local.wrapping_add(1).max(1);
        key
    }

    /// 新建本地终端标签页并激活，返回初始尺寸。
    pub fn open_new_tab(&mut self) -> (u16, u16) {
        let key = self.allocate_local_key();
        let tab = TerminalTab::new(None, 0, key, "正在打开远程终端…".to_string());
        let dims = (tab.rows, tab.cols);
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.notice.clear();
        self.error = None;
        dims
    }

    fn add_restore_tab(&mut self, id: i32) {
        let key = self.allocate_local_key();
        let tab = TerminalTab::new(Some(id), id, key, format!("正在恢复终端 #{id}…"));
        self.tabs.push(tab);
    }

    pub fn has_tab_id(&self, id: i32) -> bool {
        self.tabs.iter().any(|tab| tab.id == Some(id))
    }

    pub fn find_tab_index(&self, id: i32) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == Some(id))
    }

    pub fn set_active(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active = index;
        }
    }

    /// 清理所有终端标签中尚未处理的 OSC 52 请求（设置页切换授权策略后调用）。
    pub fn clear_clipboard_requests(&mut self) {
        for tab in &mut self.tabs {
            tab.pending_clipboard_writes.clear();
            tab.clipboard_request = None;
        }
    }

    #[cfg(test)]
    pub fn active_tab(&self) -> Option<&TerminalTab> {
        self.tabs.get(self.active)
    }

    #[cfg(test)]
    pub fn active_tab_mut(&mut self) -> Option<&mut TerminalTab> {
        self.tabs.get_mut(self.active)
    }

    pub fn remove_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.tabs.remove(index);
        if self.tabs.is_empty() {
            self.active = 0;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        } else if self.active > index {
            self.active -= 1;
        }
    }

    pub fn tab_label(&self, index: usize) -> String {
        match self.tabs.get(index).and_then(|tab| tab.id) {
            Some(id) => format!("终端 #{id}"),
            None => format!("终端 {}", index + 1),
        }
    }

    /// 处理服务端 TerminalOpened：绑定新建/恢复标签，并将对端返回的其他持久会话加入恢复列表。
    pub fn on_opened(&mut self, opened: &TerminalOpened) -> OpenOutcome {
        if !opened.success {
            let message = if opened.message.is_empty() {
                "打开远程终端失败".to_string()
            } else {
                opened.message.clone()
            };
            self.on_open_error(opened.terminal_id, &message);
            return OpenOutcome {
                terminal_id: None,
                pending_input: Vec::new(),
                restore_ids: Vec::new(),
            };
        }

        let id = opened.terminal_id;
        let existing = self
            .tabs
            .iter()
            .position(|tab| tab.id == Some(id))
            .or_else(|| {
                (self.active < self.tabs.len()
                    && self.tabs[self.active].id.is_none()
                    && self.tabs[self.active].opening)
                    .then_some(self.active)
            })
            .or_else(|| {
                self.tabs
                    .iter()
                    .position(|tab| tab.id.is_none() && tab.opening)
            });
        let index = match existing {
            Some(index) => index,
            None => {
                let key = self.allocate_local_key();
                let tab = TerminalTab::new(Some(id), id, key, String::new());
                self.tabs.push(tab);
                self.tabs.len() - 1
            }
        };
        let pending_input = {
            let tab = &mut self.tabs[index];
            tab.id = Some(id);
            tab.opening = false;
            tab.error = None;
            tab.status = if opened.message.is_empty() || opened.message == "Terminal opened" {
                format!("终端已打开（PID {}）", opened.pid)
            } else {
                format!("{}（PID {}）", opened.message, opened.pid)
            };
            std::mem::take(&mut tab.pending_input)
        };
        self.notice.clear();
        self.error = None;

        let mut restore_ids = Vec::new();
        for restore_id in &opened.persistent_sessions {
            if *restore_id <= 0 || *restore_id == id || self.has_tab_id(*restore_id) {
                continue;
            }
            self.add_restore_tab(*restore_id);
            restore_ids.push(*restore_id);
        }
        OpenOutcome {
            terminal_id: Some(id),
            pending_input,
            restore_ids,
        }
    }

    /// 处理打开或操作错误：优先定位对应编号的标签，其次定位正在打开的标签。
    pub fn on_open_error(&mut self, terminal_id: i32, message: &str) {
        let index = if terminal_id > 0 {
            self.find_tab_index(terminal_id).or_else(|| {
                self.tabs
                    .iter()
                    .position(|tab| tab.id.is_none() && tab.requested_id == terminal_id)
            })
        } else {
            None
        }
        .or_else(|| {
            (self.active < self.tabs.len()
                && self.tabs[self.active].id.is_none()
                && self.tabs[self.active].opening)
                .then_some(self.active)
        })
        .or_else(|| {
            self.tabs
                .iter()
                .position(|tab| tab.id.is_none() && tab.opening)
        });
        if let Some(index) = index {
            let tab = &mut self.tabs[index];
            tab.opening = false;
            tab.error = Some(message.to_string());
            tab.status = "终端打开失败，可关闭标签后重试".to_string();
        } else {
            self.error = Some(message.to_string());
        }
    }

    /// 把输出写入对应终端标签；若标签尚未创建（例如恢复列表缺失）则自动补建。
    pub fn on_data(&mut self, terminal_id: i32, data: &[u8]) {
        if let Some(index) = self.find_tab_index(terminal_id) {
            self.tabs[index].feed(data);
            return;
        }
        let key = self.allocate_local_key();
        let mut tab = TerminalTab::new(Some(terminal_id), terminal_id, key, String::new());
        tab.opening = false;
        tab.feed(data);
        self.tabs.push(tab);
        if self.tabs.len() == 1 {
            self.active = 0;
        }
    }

    /// 终端进程退出：参照 RustDesk 自动关闭对应标签。
    pub fn on_closed(&mut self, terminal_id: i32, exit_code: i32) -> bool {
        let Some(index) = self.find_tab_index(terminal_id) else {
            return false;
        };
        self.remove_tab(index);
        if self.tabs.is_empty() {
            self.notice = format!("终端已退出（退出码 {exit_code}）");
            self.error = None;
        }
        true
    }

    /// 被控端收回终端权限时清空所有标签。
    pub fn revoke_permission(&mut self) {
        self.tabs.clear();
        self.active = 0;
        self.notice = "被控端已关闭远程终端权限".to_string();
        self.error = Some("被控端已关闭远程终端权限".to_string());
    }

    #[cfg(test)]
    pub fn take_pending_input(&mut self, terminal_id: i32) -> Vec<u8> {
        self.find_tab_index(terminal_id)
            .map(|index| std::mem::take(&mut self.tabs[index].pending_input))
            .unwrap_or_default()
    }
}

/// 把 egui 键盘事件翻译为终端输入字节序列。
pub fn terminal_key_bytes(
    key: egui::Key,
    modifiers: egui::Modifiers,
    application_cursor: bool,
) -> Option<Vec<u8>> {
    let cursor = if application_cursor { b'O' } else { b'[' };
    let seq: Vec<u8> = match key {
        egui::Key::Enter => vec![b'\r'],
        egui::Key::Backspace => vec![0x7f],
        egui::Key::Tab => vec![b'\t'],
        egui::Key::Escape => vec![0x1b],
        egui::Key::ArrowUp => vec![0x1b, cursor, b'A'],
        egui::Key::ArrowDown => vec![0x1b, cursor, b'B'],
        egui::Key::ArrowRight => vec![0x1b, cursor, b'C'],
        egui::Key::ArrowLeft => vec![0x1b, cursor, b'D'],
        egui::Key::Home => vec![0x1b, b'[', b'H'],
        egui::Key::End => vec![0x1b, b'[', b'F'],
        egui::Key::PageUp => b"\x1b[5~".to_vec(),
        egui::Key::PageDown => b"\x1b[6~".to_vec(),
        egui::Key::Delete => b"\x1b[3~".to_vec(),
        egui::Key::Insert => b"\x1b[2~".to_vec(),
        egui::Key::F1 => b"\x1bOP".to_vec(),
        egui::Key::F2 => b"\x1bOQ".to_vec(),
        egui::Key::F3 => b"\x1bOR".to_vec(),
        egui::Key::F4 => b"\x1bOS".to_vec(),
        egui::Key::F5 => b"\x1b[15~".to_vec(),
        egui::Key::F6 => b"\x1b[17~".to_vec(),
        egui::Key::F7 => b"\x1b[18~".to_vec(),
        egui::Key::F8 => b"\x1b[19~".to_vec(),
        egui::Key::F9 => b"\x1b[20~".to_vec(),
        egui::Key::F10 => b"\x1b[21~".to_vec(),
        egui::Key::F11 => b"\x1b[23~".to_vec(),
        egui::Key::F12 => b"\x1b[24~".to_vec(),
        _ => {
            // Ctrl+字母生成 C0 控制字符（Ctrl+C、Ctrl+D、Ctrl+L 等）
            if modifiers.ctrl && !modifiers.alt {
                if let Some(ch) = key_char(key) {
                    if ch.is_ascii_lowercase() {
                        return Some(vec![(ch as u8) - b'a' + 1]);
                    }
                }
            }
            return None;
        }
    };
    Some(seq)
}

/// 可映射为控制字符的字母键。
fn key_char(key: egui::Key) -> Option<char> {
    use egui::Key as K;
    Some(match key {
        K::A => 'a',
        K::B => 'b',
        K::C => 'c',
        K::D => 'd',
        K::E => 'e',
        K::F => 'f',
        K::G => 'g',
        K::H => 'h',
        K::I => 'i',
        K::J => 'j',
        K::K => 'k',
        K::L => 'l',
        K::M => 'm',
        K::N => 'n',
        K::O => 'o',
        K::P => 'p',
        K::Q => 'q',
        K::R => 'r',
        K::S => 's',
        K::T => 't',
        K::U => 'u',
        K::V => 'v',
        K::W => 'w',
        K::X => 'x',
        K::Y => 'y',
        K::Z => 'z',
        _ => return None,
    })
}

/// 将 vt100 颜色映射到界面颜色。
fn terminal_color(color: vt100::Color, default: Color32) -> Color32 {
    match color {
        vt100::Color::Default => default,
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
        vt100::Color::Idx(idx) => {
            const ANSI: [Color32; 16] = [
                Color32::from_rgb(0x1e, 0x1e, 0x1e),
                Color32::from_rgb(0xcd, 0x31, 0x31),
                Color32::from_rgb(0x0d, 0xbc, 0x79),
                Color32::from_rgb(0xe5, 0xe5, 0x10),
                Color32::from_rgb(0x24, 0x72, 0xc8),
                Color32::from_rgb(0xbc, 0x3f, 0xbc),
                Color32::from_rgb(0x11, 0xa8, 0xcd),
                Color32::from_rgb(0xe5, 0xe5, 0xe5),
                Color32::from_rgb(0x66, 0x66, 0x66),
                Color32::from_rgb(0xf1, 0x4c, 0x4c),
                Color32::from_rgb(0x23, 0xd1, 0x8b),
                Color32::from_rgb(0xf5, 0xf5, 0x43),
                Color32::from_rgb(0x3b, 0x8e, 0xea),
                Color32::from_rgb(0xd6, 0x70, 0xd6),
                Color32::from_rgb(0x29, 0xb8, 0xdb),
                Color32::from_rgb(0xff, 0xff, 0xff),
            ];
            match idx {
                0..=15 => ANSI[idx as usize],
                16..=231 => {
                    let i = idx - 16;
                    let levels = [0u8, 95, 135, 175, 215, 255];
                    let r = levels[(i / 36) as usize];
                    let g = levels[((i / 6) % 6) as usize];
                    let b = levels[(i % 6) as usize];
                    Color32::from_rgb(r, g, b)
                }
                _ => {
                    let gray = 8 + (idx - 232) * 10;
                    Color32::from_rgb(gray, gray, gray)
                }
            }
        }
    }
}

/// 需要写入配置供下次重连恢复的持久终端服务编号：仅持久模式且编号非空时保存。
pub(super) fn terminal_service_to_persist<'a>(
    persistent: bool,
    service_id: &'a str,
) -> Option<&'a str> {
    (persistent && !service_id.is_empty()).then_some(service_id)
}

/// 关闭终端标签时是否需要保留远端会话等待重连恢复（参照 RustDesk 终端标签关闭规则）：
/// 仅持久模式、当前为最后一个标签且已关联远端终端编号时保留，其余情况发送 Close 销毁。
pub(super) fn should_keep_session_on_tab_close(
    persistent: bool,
    tab_count: usize,
    has_remote_id: bool,
) -> bool {
    persistent && tab_count <= 1 && has_remote_id
}

impl SessionView {
    /// 打开一个新的远程终端标签页并发送打开请求。
    pub(super) fn open_terminal_tab(&mut self) {
        let (rows, cols) = self.terminal_ui.open_new_tab();
        if let Err(e) = self.session.send_terminal_open(0, rows as u32, cols as u32) {
            self.terminal_ui
                .on_open_error(0, &format!("打开远程终端失败：{e}"));
        }
    }

    /// 关闭终端标签页：沿用 RustDesk 持久模式规则，关闭最后一个标签时不向被控端发送 Close，
    /// 而是保留会话等待断线重连恢复；关闭非最后一个标签时立即销毁对应远端终端。
    pub(super) fn close_terminal_tab(&mut self, index: usize) {
        let Some(tab) = self.terminal_ui.tabs.get(index) else {
            return;
        };
        let id = tab.id;
        let keep_for_reconnect = should_keep_session_on_tab_close(
            self.terminal_persistent,
            self.terminal_ui.tabs.len(),
            id.is_some(),
        );
        if !keep_for_reconnect {
            if let Some(id) = id {
                if let Err(e) = self.session.send_terminal_close(id) {
                    log::warn!("关闭远程终端 #{id} 失败: {e}");
                }
            }
        }
        self.terminal_ui.remove_tab(index);
        if keep_for_reconnect {
            self.terminal_ui.notice = "终端会话已保留，断线重连后可恢复".to_string();
        } else if self.terminal_ui.tabs.is_empty() {
            self.terminal_ui.notice = "终端已关闭".to_string();
        }
    }

    /// 绘制远程终端界面（工具条 + 标签页 + vt100 屏幕），返回用户操作。
    pub(super) fn show_terminal(&mut self, ui: &mut egui::Ui) -> SessionAction {
        let mut action = SessionAction::None;
        let mut select_tab: Option<usize> = None;
        let mut close_tab: Option<usize> = None;
        let mut new_tab = false;

        egui::Panel::top("restdesk-terminal-toolbar")
            .frame(
                Frame::NONE
                    .fill(colors::PANEL)
                    .inner_margin(Margin::symmetric(14, 8))
                    .stroke(egui::Stroke::new(1.0, colors::BORDER)),
            )
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("● 远程终端").color(colors::SUCCESS).strong());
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
                    ui.label(RichText::new(enc_text).small());
                    ui.separator();
                    let tabs: Vec<(usize, String, bool)> = self
                        .terminal_ui
                        .tabs
                        .iter()
                        .enumerate()
                        .map(|(i, _)| {
                            (
                                i,
                                self.terminal_ui.tab_label(i),
                                i == self.terminal_ui.active,
                            )
                        })
                        .collect();
                    for (index, label, selected) in tabs {
                        if ui.selectable_label(selected, label).clicked() {
                            select_tab = Some(index);
                        }
                        if ui.small_button("×").on_hover_text("关闭终端标签").clicked() {
                            close_tab = Some(index);
                        }
                    }
                    if ui.button("+ 新建终端").clicked() {
                        new_tab = true;
                    }
                    ui.separator();
                    if ui.button("断开会话").clicked() {
                        action = SessionAction::Disconnect;
                    }
                });
            });

        if let Some(index) = select_tab {
            self.terminal_ui.set_active(index);
        }
        if let Some(index) = close_tab {
            self.close_terminal_tab(index);
        }
        if new_tab {
            self.open_terminal_tab();
        }

        egui::CentralPanel::default()
            .frame(
                Frame::NONE
                    .fill(Color32::from_rgb(0x0b, 0x0f, 0x14))
                    .inner_margin(Margin::same(8)),
            )
            .show(ui, |ui| {
                if self.terminal_ui.tabs.is_empty() {
                    if let Some(err) = &self.terminal_ui.error {
                        ui.label(RichText::new(err).color(colors::DANGER));
                    }
                    ui.add_space(16.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(&self.terminal_ui.notice)
                                .color(Color32::from_rgb(0xd8, 0xde, 0xe9))
                                .size(15.0),
                        );
                        ui.add_space(8.0);
                        if ui.button("新建终端").clicked() {
                            new_tab = true;
                        }
                    });
                    if new_tab {
                        self.open_terminal_tab();
                    }
                    return;
                }

                let active = self.terminal_ui.active.min(self.terminal_ui.tabs.len() - 1);
                self.terminal_ui.active = active;
                let session = &self.session;
                let tab = &mut self.terminal_ui.tabs[active];
                if let Some(err) = &tab.error {
                    ui.label(RichText::new(err).color(colors::DANGER));
                }
                if !tab.is_open() {
                    ui.add_space(16.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(&tab.status)
                                .color(Color32::from_rgb(0xd8, 0xde, 0xe9))
                                .size(15.0),
                        );
                    });
                    return;
                }

                // 终端应用通过 OSC 52 请求复制到剪贴板：按本地授权状态直接写入、丢弃或弹出授权横幅
                let pending = std::mem::take(&mut tab.pending_clipboard_writes);
                let existing = tab.clipboard_request.take();
                let (clipboard_write, clipboard_notice) = route_terminal_clipboard_requests(
                    self.terminal_clipboard_write,
                    pending,
                    existing,
                );
                if let Some(text) = clipboard_write {
                    ui.ctx().copy_text(text);
                }
                tab.clipboard_request = clipboard_notice;
                if let Some(request_text) = tab.clipboard_request.clone() {
                    let mut decision: Option<bool> = None;
                    Frame::NONE
                        .fill(Color32::from_rgb(0x3a, 0x31, 0x16))
                        .stroke(egui::Stroke::new(1.0, colors::WARN))
                        .inner_margin(Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(
                                        "终端中的一个应用希望将文本复制到此设备的剪贴板。如果授权，此权限将适用于所有连接中的终端应用，直到您在设置中关闭为止。手动复制和粘贴不受影响。",
                                    )
                                    .small(),
                                );
                                if ui.button("拒绝").clicked() {
                                    decision = Some(false);
                                }
                                if ui.button("启用").clicked() {
                                    ui.ctx().copy_text(request_text.clone());
                                    decision = Some(true);
                                }
                            });
                        });
                    if let Some(enabled) = decision {
                        tab.clipboard_request = None;
                        self.terminal_clipboard_write = if enabled {
                            TerminalClipboardWritePermission::Allowed
                        } else {
                            TerminalClipboardWritePermission::Denied
                        };
                        action = SessionAction::TerminalClipboardWrite(enabled);
                    }
                    ui.add_space(4.0);
                }

                let font_size = 14.0;
                let font_id = egui::FontId::monospace(font_size);
                let col_w = ui
                    .ctx()
                    .fonts_mut(|f| f.glyph_width(&font_id, 'M'))
                    .max(1.0);
                let row_h = ui.ctx().fonts_mut(|f| f.row_height(&font_id)).max(1.0);
                let avail = ui.available_size();
                let rows = ((avail.y / row_h).floor() as i64).clamp(2, 500) as u16;
                let cols = ((avail.x / col_w).floor() as i64).clamp(10, 1000) as u16;
                if rows != tab.rows || cols != tab.cols {
                    tab.resize(rows, cols);
                    if let Some(active_id) = tab.id {
                        if let Err(e) =
                            session.send_terminal_resize(active_id, rows as u32, cols as u32)
                        {
                            log::warn!("发送终端尺寸变更失败: {e}");
                        }
                    }
                }

                let size = egui::vec2(cols as f32 * col_w, rows as f32 * row_h);
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                let input_id = ui.make_persistent_id((
                    "restdesk-terminal-input",
                    self.instance_id,
                    tab.local_key,
                ));
                let response = ui.interact(rect, input_id, egui::Sense::click_and_drag());
                let ptr_pos = response.interact_pointer_pos();

                // 鼠标拖选（参照 RustDesk 终端选区）：左键拖动记录起止单元格并高亮
                if response.drag_started()
                    && let Some(pos) = ptr_pos
                {
                    let cell = terminal_cell_at(pos, rect, col_w, row_h, rows, cols);
                    tab.selection = Some(TerminalSelection {
                        anchor: cell,
                        cursor: cell,
                    });
                    response.request_focus();
                }
                if response.dragged()
                    && let Some(pos) = ptr_pos
                    && let Some(sel) = tab.selection.as_mut()
                {
                    sel.cursor = terminal_cell_at(pos, rect, col_w, row_h, rows, cols);
                }
                // 右键行为（参照 RustDesk terminal_page.dart onSecondaryTapDown）：
                // 有选区时复制选区文本并清除选区；无选区时读取本机剪贴板文本粘贴到终端。
                let mut right_click_paste: Option<String> = None;
                if response.secondary_clicked() {
                    response.request_focus();
                    if let Some(sel) = tab.selection.take() {
                        let text = terminal_selection_text(tab.parser.screen(), sel);
                        if !text.is_empty() {
                            ui.ctx().copy_text(text);
                        }
                    } else if let Some(text) = restdesk_platform::create_clipboard().get_text()
                        && !text.is_empty()
                    {
                        right_click_paste = Some(text);
                    }
                }
                if response.clicked() {
                    response.request_focus();
                    if tab
                        .selection
                        .is_some_and(|sel| sel.is_collapsed())
                    {
                        tab.selection = None;
                    }
                }
                let focused = response.has_focus();

                let mut selection_copy: Option<String> = None;
                if focused {
                    let app_cursor = tab.parser.screen().application_cursor();
                    let mut input = Vec::new();
                    ui.ctx().input(|i| {
                        for ev in &i.events {
                            match ev {
                                egui::Event::Text(text) => {
                                    if !i.modifiers.ctrl && !i.modifiers.command {
                                        input.extend_from_slice(text.as_bytes());
                                    }
                                }
                                egui::Event::Paste(text) => {
                                    input.extend_from_slice(text.as_bytes());
                                }
                                egui::Event::Key {
                                    key,
                                    pressed: true,
                                    modifiers,
                                    ..
                                } => {
                                    // Windows 终端行为（参照 RustDesk terminalCopyHandler）：
                                    // 存在非空选区时 Ctrl+C 复制并清除选区、不向远端发送中断，否则照常发送 ^C。
                                    if *key == egui::Key::C
                                        && modifiers.ctrl
                                        && !modifiers.shift
                                        && !modifiers.alt
                                        && !modifiers.command
                                        && let Some(sel) = tab.selection
                                        && !sel.is_collapsed()
                                    {
                                        let text =
                                            terminal_selection_text(tab.parser.screen(), sel);
                                        if !text.is_empty() {
                                            selection_copy = Some(text);
                                        }
                                        continue;
                                    }
                                    if let Some(bytes) =
                                        terminal_key_bytes(*key, *modifiers, app_cursor)
                                    {
                                        input.extend_from_slice(&bytes);
                                    }
                                }
                                _ => {}
                            }
                        }
                    });
                    if let Some(text) = selection_copy {
                        ui.ctx().copy_text(text);
                        tab.selection = None;
                    }
                    if let Some(text) = right_click_paste {
                        input.extend_from_slice(text.as_bytes());
                    }
                    if !input.is_empty() {
                        if let Some(active_id) = tab.id {
                            if let Err(e) = session.send_terminal_data(active_id, &input) {
                                tab.error = Some(format!("发送终端输入失败：{e}"));
                            }
                        } else {
                            tab.pending_input.extend_from_slice(&input);
                        }
                    }
                }

                let painter = ui.painter_at(rect);
                if let Some(sel) = tab.selection {
                    paint_terminal_selection(&painter, rect, sel, col_w, row_h, rows, cols);
                }
                paint_terminal_screen(
                    &painter,
                    rect,
                    tab.parser.screen(),
                    col_w,
                    row_h,
                    font_size,
                    focused,
                );
                if focused {
                    ctx_set_terminal_cursor_icon(ui);
                }
            });

        action
    }
}

/// 终端获得焦点时把鼠标指针设为文本光标。
fn ctx_set_terminal_cursor_icon(ui: &egui::Ui) {
    ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
}

/// 按行分段绘制 vt100 屏幕内容。
fn paint_terminal_screen(
    painter: &egui::Painter,
    rect: Rect,
    screen: &vt100::Screen,
    col_w: f32,
    row_h: f32,
    font_size: f32,
    focused: bool,
) {
    let default_fg = Color32::from_rgb(0xd8, 0xde, 0xe9);
    let default_bg = Color32::from_rgb(0x0b, 0x0f, 0x14);
    let rows = screen.size().0.get();
    let cols = screen.size().1.get();

    for row in 0..rows {
        let y = rect.min.y + row as f32 * row_h;
        let mut col = 0;
        while col < cols {
            let Some(first) = screen.cell(row, col) else {
                break;
            };
            let inverse = first.inverse();
            let fg = terminal_color(
                if inverse {
                    first.bgcolor()
                } else {
                    first.fgcolor()
                },
                default_fg,
            );
            let bg = terminal_color(
                if inverse {
                    first.fgcolor()
                } else {
                    first.bgcolor()
                },
                default_bg,
            );
            let bold = first.bold();
            let underline = first.underline();
            let start = col;
            let mut text = String::new();
            while col < cols {
                let Some(cell) = screen.cell(row, col) else {
                    break;
                };
                let cell_inverse = cell.inverse();
                let cell_fg = terminal_color(
                    if cell_inverse {
                        cell.bgcolor()
                    } else {
                        cell.fgcolor()
                    },
                    default_fg,
                );
                let cell_bg = terminal_color(
                    if cell_inverse {
                        cell.fgcolor()
                    } else {
                        cell.bgcolor()
                    },
                    default_bg,
                );
                if cell_fg != fg
                    || cell_bg != bg
                    || cell.bold() != bold
                    || cell.underline() != underline
                {
                    break;
                }
                if cell.is_wide_continuation() {
                    col += 1;
                    continue;
                }
                if cell.has_contents() {
                    text.push_str(cell.contents());
                } else {
                    text.push(' ');
                }
                col += 1;
            }
            let x0 = rect.min.x + start as f32 * col_w;
            let x1 = rect.min.x + col as f32 * col_w;
            if bg != default_bg {
                painter.rect_filled(
                    Rect::from_min_max(Pos2::new(x0, y), Pos2::new(x1, y + row_h)),
                    0.0,
                    bg,
                );
            }
            let trimmed = text.trim_end();
            if !trimmed.is_empty() {
                painter.text(
                    Pos2::new(x0, y),
                    egui::Align2::LEFT_TOP,
                    trimmed,
                    egui::FontId::monospace(font_size),
                    fg,
                );
            }
            if underline {
                painter.line_segment(
                    [
                        Pos2::new(x0, y + row_h - 1.0),
                        Pos2::new(x1, y + row_h - 1.0),
                    ],
                    egui::Stroke::new(1.0, fg),
                );
            }
        }
    }

    if !screen.hide_cursor() {
        let (crow, ccol) = screen.cursor_position();
        if crow < rows && ccol < cols {
            let x = rect.min.x + ccol as f32 * col_w;
            let y = rect.min.y + crow as f32 * row_h;
            let cursor_rect = Rect::from_min_size(Pos2::new(x, y), egui::vec2(col_w, row_h));
            if focused {
                painter.rect_filled(
                    cursor_rect,
                    0.0,
                    Color32::from_rgba_unmultiplied(216, 222, 233, 150),
                );
            } else {
                painter.rect_stroke(
                    cursor_rect,
                    0.0,
                    egui::Stroke::new(1.0, Color32::from_rgba_unmultiplied(216, 222, 233, 120)),
                    egui::StrokeKind::Inside,
                );
            }
        }
    }
}

/// 为终端选区绘制半透明高亮背景（按行分段，最后一行只覆盖到结束列）。
fn paint_terminal_selection(
    painter: &egui::Painter,
    rect: Rect,
    sel: TerminalSelection,
    col_w: f32,
    row_h: f32,
    rows: u16,
    cols: u16,
) {
    if sel.is_collapsed() || rows == 0 || cols == 0 {
        return;
    }
    let (sr, sc, er, ec) = sel.normalized();
    let sr = sr.min(rows - 1);
    let er = er.min(rows - 1);
    for row in sr..=er {
        let start_col = if row == sr { sc } else { 0 };
        let end_col = if row == er { ec } else { cols - 1 };
        let end_col = end_col.min(cols - 1);
        if start_col > end_col {
            continue;
        }
        let min = Pos2::new(
            rect.min.x + start_col as f32 * col_w,
            rect.min.y + row as f32 * row_h,
        );
        let max = Pos2::new(
            rect.min.x + (end_col as f32 + 1.0) * col_w,
            rect.min.y + (row as f32 + 1.0) * row_h,
        );
        painter.rect_filled(
            Rect::from_min_max(min, max),
            0.0,
            Color32::from_rgba_unmultiplied(59, 130, 246, 80),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Key, Modifiers};

    fn opened(id: i32, sessions: Vec<i32>) -> TerminalOpened {
        TerminalOpened {
            terminal_id: id,
            success: true,
            message: "Terminal opened".to_string(),
            pid: 1000 + id as u32,
            service_id: "ts_test".to_string(),
            persistent_sessions: sessions,
            replay_terminal_output: false,
        }
    }

    #[test]
    fn 终端按键映射常见控制序列() {
        assert_eq!(
            terminal_key_bytes(Key::Enter, Modifiers::NONE, false),
            Some(vec![b'\r'])
        );
        assert_eq!(
            terminal_key_bytes(Key::Backspace, Modifiers::NONE, false),
            Some(vec![0x7f])
        );
        assert_eq!(
            terminal_key_bytes(Key::ArrowUp, Modifiers::NONE, false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            terminal_key_bytes(Key::ArrowUp, Modifiers::NONE, true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            terminal_key_bytes(Key::Delete, Modifiers::NONE, false),
            Some(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            terminal_key_bytes(Key::C, Modifiers::CTRL, false),
            Some(vec![0x03])
        );
        // 普通字符由 Event::Text 负责，按键映射不重复生成
        assert_eq!(terminal_key_bytes(Key::A, Modifiers::NONE, false), None);
    }

    #[test]
    fn 终端选区分行提取并支持反向拖选() {
        let mut ui = TerminalUi::new();
        ui.open_new_tab();
        let _ = ui.on_opened(&opened(1, Vec::new()));
        let tab = ui.active_tab_mut().unwrap();
        tab.resize(5, 20);
        tab.feed(b"hello world\r\nsecond line\r\n");
        // 第一行第 1..5 列（含端点）=> "ello "（第 5 列是空格）
        let same_row = TerminalSelection {
            anchor: (0, 1),
            cursor: (0, 5),
        };
        assert_eq!(
            terminal_selection_text(tab.parser.screen(), same_row),
            "ello "
        );
        // 反向拖选行尾到起始行：`world` + 第二行 `sec`
        let reverse = TerminalSelection {
            anchor: (1, 2),
            cursor: (0, 6),
        };
        let text = terminal_selection_text(tab.parser.screen(), reverse);
        assert!(text.contains("world"));
        assert!(text.contains("sec"));
        assert!(text.starts_with("world"));
        // 折叠选区不返回文本
        let collapsed = TerminalSelection {
            anchor: (0, 3),
            cursor: (0, 3),
        };
        assert!(collapsed.is_collapsed());
    }

    #[test]
    fn 终端坐标换算并钳制到屏幕范围() {
        let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), egui::vec2(160.0, 80.0));
        assert_eq!(
            terminal_cell_at(Pos2::new(10.0, 20.0), rect, 8.0, 16.0, 5, 20),
            (0, 0)
        );
        assert_eq!(
            terminal_cell_at(Pos2::new(49.0, 55.0), rect, 8.0, 16.0, 5, 20),
            (2, 4)
        );
        // 拖出边界钳制到最后一行/列
        assert_eq!(
            terminal_cell_at(Pos2::new(999.0, 999.0), rect, 8.0, 16.0, 5, 20),
            (4, 19)
        );
        assert_eq!(
            terminal_cell_at(Pos2::new(-50.0, -50.0), rect, 8.0, 16.0, 5, 20),
            (0, 0)
        );
    }

    #[test]
    fn 终端标签应用尺寸与屏幕输出() {
        let mut ui = TerminalUi::new();
        ui.open_new_tab();
        let outcome = ui.on_opened(&opened(1, Vec::new()));
        assert_eq!(outcome.terminal_id, Some(1));
        let tab = ui.active_tab_mut().unwrap();
        tab.resize(30, 100);
        assert_eq!(tab.rows, 30);
        assert_eq!(tab.cols, 100);
        tab.feed(b"hello terminal\r\n");
        let contents = tab.parser.screen().contents();
        assert!(contents.contains("hello terminal"));
    }

    #[test]
    fn 终端多标签新建切换与关闭() {
        let mut ui = TerminalUi::new();
        ui.open_new_tab();
        ui.on_opened(&opened(1, Vec::new()));
        ui.open_new_tab();
        ui.on_opened(&opened(2, Vec::new()));
        assert_eq!(ui.tabs.len(), 2);
        assert_eq!(ui.tabs[0].id, Some(1));
        assert_eq!(ui.tabs[1].id, Some(2));
        assert_eq!(ui.active, 1);
        ui.set_active(0);
        assert_eq!(ui.active_tab().unwrap().id, Some(1));
        // 关闭非活动标签后当前活动标签仍指向原终端
        ui.remove_tab(1);
        assert_eq!(ui.active, 0);
        assert_eq!(ui.active_tab().unwrap().id, Some(1));
        // 关闭最后一个标签后回到空状态
        ui.set_active(0);
        ui.remove_tab(0);
        assert!(ui.tabs.is_empty());
    }

    #[test]
    fn 终端持久会话打开响应自动补建恢复标签() {
        let mut ui = TerminalUi::new();
        ui.open_new_tab();
        let outcome = ui.on_opened(&opened(1, vec![2, 3]));
        assert_eq!(outcome.terminal_id, Some(1));
        assert_eq!(outcome.restore_ids, vec![2, 3]);
        assert_eq!(ui.tabs.len(), 3);
        assert!(ui.has_tab_id(2) && ui.has_tab_id(3));
        // 恢复标签尚未收到 Opened 时保持 opening，不重复创建
        let outcome = ui.on_opened(&opened(1, vec![2, 3]));
        assert!(outcome.restore_ids.is_empty());
        assert_eq!(ui.tabs.len(), 3);
        let outcome = ui.on_opened(&opened(2, Vec::new()));
        assert_eq!(outcome.terminal_id, Some(2));
        assert!(!ui.tabs[ui.find_tab_index(2).unwrap()].opening);
    }

    #[test]
    fn 终端输入在打开完成前暂存并在打开后取出() {
        let mut ui = TerminalUi::new();
        ui.open_new_tab();
        ui.active_tab_mut()
            .unwrap()
            .pending_input
            .extend_from_slice(b"ls\r");
        let outcome = ui.on_opened(&opened(7, Vec::new()));
        assert_eq!(outcome.pending_input, b"ls\r");
        assert!(ui.take_pending_input(7).is_empty());
    }

    #[test]
    fn 终端标签关闭时仅在持久模式且最后一个标签保留远端会话() {
        assert!(should_keep_session_on_tab_close(true, 1, true));
        assert!(!should_keep_session_on_tab_close(true, 2, true));
        assert!(!should_keep_session_on_tab_close(false, 1, true));
        assert!(!should_keep_session_on_tab_close(true, 1, false));
        // 仅持久模式且服务编号非空时写入配置供重连恢复
        assert_eq!(terminal_service_to_persist(true, "ts_123"), Some("ts_123"));
        assert_eq!(terminal_service_to_persist(false, "ts_123"), None);
        assert_eq!(terminal_service_to_persist(true, ""), None);
    }

    #[test]
    fn 终端osc52回调解析并路由剪贴板写入请求() {
        let mut ui = TerminalUi::new();
        ui.open_new_tab();
        ui.on_opened(&opened(1, Vec::new()));
        let tab = ui.active_tab_mut().unwrap();
        tab.feed(b"\x1b]52;c;aGVsbG8=\x07");
        tab.feed(b"\x1b]52;c;5L2g5aW9\x07");
        assert_eq!(
            tab.pending_clipboard_writes,
            vec!["hello".to_string(), "你好".to_string()]
        );
        // 非 UTF-8 与空内容请求被忽略
        tab.feed(b"\x1b]52;c;//8=\x07");
        tab.feed(b"\x1b]52;c;\x07");
        // 不支持的剪贴板选择器（不含 c）、非法选择器、查询请求都被拒绝
        tab.feed(b"\x1b]52;p;aGVsbG8=\x07");
        tab.feed(b"\x1b]52;c0x;aGVsbG8=\x07");
        tab.feed(b"\x1b]52;c;?\x07");
        assert_eq!(tab.pending_clipboard_writes.len(), 2);
        // 多选择器包含 c 时接受（如 cp）
        assert_eq!(
            decode_osc52_request(b"cp", b"aGVsbG8=").as_deref(),
            Some("hello")
        );
        // 超过 16 MiB 上限的 base64 负载直接拒绝
        let oversized = vec![b'A'; OSC52_MAX_CLIPBOARD_WRITE_BYTES.div_ceil(3) * 4 + 4];
        assert!(decode_osc52_request(b"c", &oversized).is_none());
        // 允许：直接写入最后一次请求
        let (write, notice) = route_terminal_clipboard_requests(
            TerminalClipboardWritePermission::Allowed,
            tab.pending_clipboard_writes.clone(),
            None,
        );
        assert_eq!(write.as_deref(), Some("你好"));
        assert!(notice.is_none());
        // 拒绝：全部丢弃
        let (write, notice) = route_terminal_clipboard_requests(
            TerminalClipboardWritePermission::Denied,
            vec!["secret".to_string()],
            None,
        );
        assert!(write.is_none() && notice.is_none());
        // 未配置：保留首个请求等待授权，横幅显示期间后续请求丢弃
        let (write, notice) = route_terminal_clipboard_requests(
            TerminalClipboardWritePermission::Unconfigured,
            vec!["first".to_string(), "second".to_string()],
            None,
        );
        assert!(write.is_none());
        assert_eq!(notice.as_deref(), Some("first"));
        let (write, notice) = route_terminal_clipboard_requests(
            TerminalClipboardWritePermission::Unconfigured,
            vec!["second".to_string()],
            notice,
        );
        assert!(write.is_none());
        assert_eq!(notice.as_deref(), Some("first"));
    }

    #[test]
    fn 终端输出与退出按编号定位标签() {
        let mut ui = TerminalUi::new();
        ui.open_new_tab();
        ui.on_opened(&opened(1, Vec::new()));
        ui.open_new_tab();
        ui.on_opened(&opened(2, Vec::new()));
        ui.on_data(1, b"first-tab-output\r\n");
        let idx1 = ui.find_tab_index(1).unwrap();
        assert!(
            ui.tabs[idx1]
                .parser
                .screen()
                .contents()
                .contains("first-tab-output")
        );
        assert!(ui.on_closed(2, 0));
        assert_eq!(ui.find_tab_index(2), None);
        assert_eq!(ui.tabs.len(), 1);
        assert!(!ui.on_closed(99, 1));
    }
}
