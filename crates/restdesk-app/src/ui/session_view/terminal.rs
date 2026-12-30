use super::*;
use std::num::NonZeroU16;

/// vt100 0.18 的尺寸参数要求非零，统一做下限保护。
fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap()
}

/// 远程终端界面状态：本地 vt100 屏幕缓存 + 当前会话中的终端编号。
pub(super) struct TerminalUi {
    parser: vt100::Parser,
    /// 被控端分配的终端编号（打开成功后才有值）
    pub active_id: Option<i32>,
    /// 底部状态提示
    pub status: String,
    /// 错误提示（红色显示）
    pub error: Option<String>,
    /// 当前屏幕尺寸（行、列）
    pub rows: u16,
    pub cols: u16,
}

impl TerminalUi {
    pub fn new() -> Self {
        let rows = 24;
        let cols = 80;
        Self {
            parser: vt100::Parser::new(nz(rows), nz(cols), 0),
            active_id: None,
            status: "正在打开远程终端…".to_string(),
            error: None,
            rows,
            cols,
        }
    }

    pub fn is_open(&self) -> bool {
        self.active_id.is_some()
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.parser.process(data);
    }

    pub fn reset_screen(&mut self) {
        self.parser = vt100::Parser::new(nz(self.rows), nz(self.cols), 0);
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

impl SessionView {
    /// 绘制远程终端界面（工具条 + vt100 屏幕），返回用户操作。
    pub(super) fn show_terminal(&mut self, ui: &mut egui::Ui) -> SessionAction {
        let mut action = SessionAction::None;
        let mut toggle_open = false;
        let mut toggle_close = false;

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
                    if let Some(active_id) = self.terminal_ui.active_id {
                        ui.label(theme::muted(format!("终端 #{active_id}")));
                        if ui.button("关闭终端").clicked() {
                            toggle_close = true;
                        }
                    } else if ui.button("重新打开终端").clicked() {
                        toggle_open = true;
                    }
                    if ui.button("断开会话").clicked() {
                        action = SessionAction::Disconnect;
                    }
                });
            });

        if toggle_close {
            if let Some(active_id) = self.terminal_ui.active_id {
                match self.session.send_terminal_close(active_id) {
                    Ok(()) => {
                        self.terminal_ui.active_id = None;
                        self.terminal_ui.status = "终端已关闭，可点击“重新打开终端”".to_string();
                    }
                    Err(e) => {
                        self.terminal_ui.error = Some(format!("关闭终端失败：{e}"));
                    }
                }
            }
        }
        if toggle_open {
            self.terminal_ui.reset_screen();
            self.terminal_ui.error = None;
            self.terminal_ui.status = "正在打开远程终端…".to_string();
            if let Err(e) = self.session.send_terminal_open(
                0,
                self.terminal_ui.rows as u32,
                self.terminal_ui.cols as u32,
            ) {
                self.terminal_ui.error = Some(format!("打开终端失败：{e}"));
            }
        }

        egui::CentralPanel::default()
            .frame(
                Frame::NONE
                    .fill(Color32::from_rgb(0x0b, 0x0f, 0x14))
                    .inner_margin(Margin::same(8)),
            )
            .show(ui, |ui| {
                if let Some(err) = &self.terminal_ui.error {
                    ui.label(RichText::new(err).color(colors::DANGER));
                }
                if !self.terminal_ui.is_open() {
                    ui.add_space(16.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(&self.terminal_ui.status)
                                .color(Color32::from_rgb(0xd8, 0xde, 0xe9))
                                .size(15.0),
                        );
                    });
                    return;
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
                if rows != self.terminal_ui.rows || cols != self.terminal_ui.cols {
                    self.terminal_ui.resize(rows, cols);
                    if let Some(active_id) = self.terminal_ui.active_id {
                        if let Err(e) =
                            self.session
                                .send_terminal_resize(active_id, rows as u32, cols as u32)
                        {
                            log::warn!("发送终端尺寸变更失败: {e}");
                        }
                    }
                }

                let size = egui::vec2(cols as f32 * col_w, rows as f32 * row_h);
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                let input_id = ui.make_persistent_id(("restdesk-terminal-input", self.instance_id));
                let response = ui.interact(rect, input_id, egui::Sense::click());
                if response.clicked() {
                    response.request_focus();
                }
                let focused = response.has_focus();

                if focused {
                    let app_cursor = self.terminal_ui.parser.screen().application_cursor();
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
                    if !input.is_empty() {
                        if let Some(active_id) = self.terminal_ui.active_id {
                            if let Err(e) = self.session.send_terminal_data(active_id, &input) {
                                self.terminal_ui.error = Some(format!("发送终端输入失败：{e}"));
                            }
                        }
                    }
                }

                let painter = ui.painter_at(rect);
                paint_terminal_screen(
                    &painter,
                    rect,
                    self.terminal_ui.parser.screen(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Key, Modifiers};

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
    fn 终端状态应用尺寸与屏幕输出() {
        let mut state = TerminalUi::new();
        state.resize(30, 100);
        assert_eq!(state.rows, 30);
        assert_eq!(state.cols, 100);
        state.feed(b"hello terminal\r\n");
        let contents = state.parser.screen().contents();
        assert!(contents.contains("hello terminal"));
    }
}
