//! 多会话标签页：会话标签状态、关闭后的焦点转移与标签栏绘制。
//!
//! 参照 RustDesk 的多远程会话标签页交互：标签以设备码为主、主机名以 `@` 追加，
//! 关闭当前标签后优先切到右侧标签，其次左侧标签；全部关闭后回到主页。
//! 后台标签继续轮询会话事件，但只有当前活动标签参与本机剪贴板双向同步。

use super::*;

/// 一个已连接的远程会话标签。
pub(super) struct SessionTab {
    /// 会话标签唯一 id（同时用于独立显示器窗口标识隔离）
    pub id: u64,
    /// 该标签对应的远程会话视图
    pub view: SessionView,
    /// 建立本会话时的连接参数（仅内存保存，用于 Windows 会话切换后的自动重连）
    pub reconnect: Option<ConnectOptions>,
    /// 是否在独立窗口中打开（`enable-open-new-connections-in-tabs` 关闭时的新桌面连接）
    pub detached_window: bool,
    /// 独立会话窗口槽位 id（用于 viewport 标识；关闭窗口后槽位进入非活动池可被复用）
    pub window_slot: Option<u64>,
}

/// 标签栏交互动作（绘制结束后统一执行，避免与标签状态借用冲突）。
enum TabBarAction {
    /// 切换到指定会话；`None` 表示主页
    Select(Option<u64>),
    /// 关闭指定会话标签
    Close(u64),
    /// 新建远程连接
    NewConnection,
    /// 切换指定会话的工具栏显隐（标签右键菜单）
    ToggleToolbar(u64),
}

/// 关闭窗口退出应用前是否需要确认断开多个远程标签（参照 RustDesk `enable-confirm-closing-tabs`）。
pub(super) fn should_confirm_closing_tabs(open_tabs: usize, enabled: bool) -> bool {
    enabled && open_tabs > 1
}

/// 生成会话标签标题：参照 RustDesk，以对端标识为主，主机名不重复时以 `@hostname` 追加。
pub(super) fn tab_label(device_id: &str, host_name: &str) -> String {
    let id = device_id.trim();
    let host = host_name.trim();
    if id.is_empty() {
        return if host.is_empty() {
            "远程会话".to_string()
        } else {
            host.to_string()
        };
    }
    if host.is_empty() || id.to_lowercase().contains(&host.to_lowercase()) {
        id.to_string()
    } else {
        format!("{id}@{host}")
    }
}

/// 把标签文字截断到指定字符数以内（超出时以省略号结尾），避免长主机名挤占标签栏。
pub(super) fn truncate_tab_label(label: &str, max_chars: usize) -> String {
    let max = max_chars.max(1);
    if label.chars().count() <= max {
        return label.to_string();
    }
    if max == 1 {
        return "…".to_string();
    }
    let mut text: String = label.chars().take(max - 1).collect();
    text.push('…');
    text
}

/// 关闭某个标签后的活动标签 id。
///
/// - 关闭非当前标签：当前标签保持不变；
/// - 关闭当前标签：优先右侧相邻标签，其次左侧相邻标签，没有剩余标签时回到主页（`None`）。
pub(super) fn active_after_close(ids: &[u64], active: Option<u64>, closing: u64) -> Option<u64> {
    let active = active?;
    if active != closing {
        return ids.contains(&active).then_some(active);
    }
    let index = ids.iter().position(|&id| id == closing)?;
    if index + 1 < ids.len() {
        Some(ids[index + 1])
    } else if index > 0 {
        Some(ids[index - 1])
    } else {
        None
    }
}

/// 快捷键循环切换标签页的目标 id（参照 RustDesk `switchTabBy`）。
///
/// 仅在主窗口标签页之间循环：当前会话不是主窗口活动标签（例如独立窗口会话）
/// 或主窗口不足两个标签页时返回 `None`。
pub(super) fn cyclic_tab_target(ids: &[u64], current: u64, forward: bool) -> Option<u64> {
    if ids.len() <= 1 {
        return None;
    }
    let pos = ids.iter().position(|&id| id == current)?;
    let len = ids.len();
    let next = if forward {
        (pos + 1) % len
    } else {
        (pos + len - 1) % len
    };
    Some(ids[next])
}

/// 绘制单个标签块：返回（点击标签文字，点击关闭按钮，右键菜单切换工具栏显隐）。
fn draw_tab_chip(
    ui: &mut egui::Ui,
    text: &str,
    selected: bool,
    closable: bool,
    hover_text: Option<&str>,
    toolbar_visible: bool,
) -> (bool, bool, bool) {
    let bg = if selected {
        colors::PRIMARY
    } else {
        colors::PANEL
    };
    let fg = if selected {
        Color32::WHITE
    } else {
        colors::TEXT
    };
    let border = if selected {
        colors::PRIMARY
    } else {
        colors::BORDER
    };
    let mut clicked = false;
    let mut closed = false;
    let mut toggle_toolbar = false;
    let chip = Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(9, 4))
        .stroke(Stroke::new(1.0, border))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                let mut label = ui
                    .add(egui::Button::new(RichText::new(text).color(fg).size(13.5)).frame(false));
                if let Some(hover) = hover_text {
                    label = label.on_hover_text(hover);
                }
                if label.clicked() {
                    clicked = true;
                }
                if closable {
                    let close = ui.add(
                        egui::Button::new(RichText::new("×").color(fg).size(14.0)).frame(false),
                    );
                    if close.clicked() {
                        closed = true;
                    }
                }
            });
        });
    // 参照 RustDesk 标签页右键菜单：隐藏/显示该远程会话的整个工具栏
    chip.response.context_menu(|ui| {
        let label = if toolbar_visible {
            "隐藏工具栏"
        } else {
            "显示工具栏"
        };
        if ui.button(label).clicked() {
            toggle_toolbar = true;
            ui.close();
        }
    });
    (clicked, closed, toggle_toolbar)
}

impl RustDeskLocalApp {
    /// 分配一个递增且唯一的会话标签 id。
    pub(super) fn allocate_session_id(&mut self) -> u64 {
        let id = self.next_session_id.max(1);
        self.next_session_id = id.saturating_add(1).max(1);
        id
    }

    /// 添加一个已连接的远程会话：默认成为主窗口标签并切换到它；
    /// `detached_window` 为真时在独立窗口中打开且不改变主窗口当前标签。
    pub(super) fn add_session_tab(
        &mut self,
        ctx: &egui::Context,
        id: u64,
        mut view: SessionView,
        reconnect: Option<ConnectOptions>,
        detached_window: bool,
    ) {
        let window_slot = if detached_window {
            Some(self.acquire_detached_window_slot(ctx, id))
        } else {
            None
        };
        if detached_window {
            let slot = window_slot.unwrap_or(id);
            view.set_own_viewport_id(Some(super::windows::session_window_viewport_id(slot)));
            self.sessions.push(SessionTab {
                id,
                view,
                reconnect,
                detached_window: true,
                window_slot,
            });
            self.focused_detached_session = Some(id);
            ctx.request_repaint();
            return;
        }
        self.deactivate_active_session(ctx);
        self.sessions.push(SessionTab {
            id,
            view,
            reconnect,
            detached_window: false,
            window_slot: None,
        });
        self.active_session = Some(id);
        ctx.request_repaint();
    }

    /// 释放当前活动会话的键盘/鼠标抓取与全屏状态，避免切走后远端卡键或主窗口停留在全屏。
    fn deactivate_active_session(&mut self, ctx: &egui::Context) {
        let Some(active) = self.active_session else {
            return;
        };
        if let Some(tab) = self.sessions.iter_mut().find(|t| t.id == active) {
            tab.view.deactivate_ui(ctx);
        }
    }

    /// 切换当前标签（`None` 表示主页）；目标不存在时保持原状态。
    pub(super) fn activate_session(&mut self, ctx: &egui::Context, id: Option<u64>) {
        if self.active_session == id {
            return;
        }
        if let Some(target) = id
            && !self
                .sessions
                .iter()
                .any(|t| t.id == target && !t.detached_window)
        {
            return;
        }
        self.deactivate_active_session(ctx);
        self.active_session = id;
        ctx.request_repaint();
    }

    /// 关闭并销毁指定远程会话：主窗口标签会话需要转移活动标签，独立窗口会话直接关闭窗口。
    pub(super) fn close_session(&mut self, ctx: &egui::Context, id: u64) {
        let Some(index) = self.sessions.iter().position(|t| t.id == id) else {
            return;
        };
        if self
            .windows_session_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.tab_id == id)
        {
            self.windows_session_dialog = None;
        }
        if self.sessions[index].detached_window {
            let slot = self.sessions[index].window_slot.unwrap_or(id);
            let mut tab = self.sessions.remove(index);
            if self.focused_detached_session == Some(id) {
                self.focused_detached_session = None;
            }
            // 独立窗口会话关闭时参照 RustDesk 隐藏子窗口并保留窗口槽位，
            // 释放输入与全屏后以隐藏状态留在非活动窗口池，供后续新连接复用。
            tab.view.deactivate_ui(ctx);
            ctx.send_viewport_cmd_to(
                super::windows::session_window_viewport_id(slot),
                egui::ViewportCommand::Visible(false),
            );
            if !self.inactive_detached_windows.contains(&slot) {
                self.inactive_detached_windows.push(slot);
            }
            ctx.request_repaint();
            return;
        }
        let ids: Vec<u64> = self
            .sessions
            .iter()
            .filter(|t| !t.detached_window)
            .map(|t| t.id)
            .collect();
        let was_active = self.active_session == Some(id);
        let next_active = active_after_close(&ids, self.active_session, id);
        let mut tab = self.sessions.remove(index);
        // 释放该会话按下的键鼠并关闭主窗口全屏状态，再销毁会话与独立显示器窗口
        tab.view.deactivate_ui(ctx);
        if was_active {
            self.active_session = next_active;
        }
        ctx.request_repaint();
    }

    /// 快捷键切换主窗口标签页：参照 RustDesk 在当前窗口标签间循环，单标签或无匹配时不动作。
    pub(super) fn switch_tab_by(&mut self, ctx: &egui::Context, current: u64, forward: bool) {
        let ids: Vec<u64> = self
            .sessions
            .iter()
            .filter(|t| !t.detached_window)
            .map(|t| t.id)
            .collect();
        if let Some(next) = cyclic_tab_target(&ids, current, forward) {
            self.activate_session(ctx, Some(next));
        }
    }

    /// 绘制顶部会话标签栏（主页 + 各远程会话标签 + 新建连接按钮）。
    pub(super) fn show_session_tabs(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut action: Option<TabBarAction> = None;
        let active = self.active_session;
        egui::Panel::top("restdesk-session-tabs")
            .frame(
                Frame::NONE
                    .fill(colors::BG)
                    .inner_margin(Margin::symmetric(10, 5))
                    .stroke(Stroke::new(1.0, colors::BORDER)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if draw_tab_chip(ui, "主页", active.is_none(), false, None, true).0 {
                        action = Some(TabBarAction::Select(None));
                    }
                    for tab in self.sessions.iter().filter(|t| !t.detached_window) {
                        let full_label = tab_label(tab.view.device_id(), tab.view.host_name());
                        let text = truncate_tab_label(&full_label, 28);
                        let selected = active == Some(tab.id);
                        let (selected_click, closed, toggle_toolbar) = draw_tab_chip(
                            ui,
                            &text,
                            selected,
                            true,
                            Some(&full_label),
                            tab.view.toolbar_visible(),
                        );
                        if selected_click {
                            action = Some(TabBarAction::Select(Some(tab.id)));
                        }
                        if closed {
                            action = Some(TabBarAction::Close(tab.id));
                        }
                        if toggle_toolbar {
                            action = Some(TabBarAction::ToggleToolbar(tab.id));
                        }
                    }
                    if !self.conn_mode.is_incoming_only()
                        && ui
                            .add(
                                egui::Button::new(
                                    RichText::new("+").size(17.0).color(colors::TEXT),
                                )
                                .frame(false),
                            )
                            .on_hover_text("新建连接")
                            .clicked()
                    {
                        action = Some(TabBarAction::NewConnection);
                    }
                });
            });

        match action {
            Some(TabBarAction::Select(id)) => self.activate_session(ctx, id),
            Some(TabBarAction::Close(id)) => {
                let name = self
                    .sessions
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| t.view.host_name().to_string())
                    .unwrap_or_default();
                self.close_session(ctx, id);
                self.push_toast(
                    if name.trim().is_empty() {
                        "已断开远程连接".to_string()
                    } else {
                        format!("已断开与 {name} 的连接")
                    },
                    false,
                );
            }
            Some(TabBarAction::NewConnection) => {
                self.open_connect_dialog("手动输入".to_string(), String::new());
            }
            Some(TabBarAction::ToggleToolbar(id)) => {
                let mut toggled = None;
                if let Some(tab) = self.sessions.iter_mut().find(|t| t.id == id) {
                    if Some(id) != self.active_session {
                        self.active_session = Some(id);
                    }
                    toggled = Some(tab.view.toggle_toolbar_visible());
                }
                if let Some(visible) = toggled {
                    self.update_peer_toolbar_state(id, |state| {
                        state.hide_toolbar = if visible { None } else { Some(true) };
                    });
                }
                ctx.request_repaint();
            }
            None => {}
        }
    }
}
