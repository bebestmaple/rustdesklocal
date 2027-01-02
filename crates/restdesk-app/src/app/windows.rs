//! 新连接独立窗口：参照 RustDesk `enable-open-new-connections-in-tabs`。
//!
//! 默认所有连接在主窗口标签页中打开；关闭该选项后，新的桌面远程连接在
//! 各自独立的顶层窗口中打开，文件传输、查看摄像头、终端与端口转发仍使用标签页。
//! 独立窗口关闭时参照 RustDesk `_inactiveWindows` 隐藏并保留窗口槽位，后续新连接复用。

use super::*;

/// 是否把新连接放到独立窗口（参照 RustDesk：仅 RemoteDesktop 类型受该选项影响）。
pub(super) fn should_open_in_new_window(
    open_in_tabs: bool,
    conn_type: restdesk_protocol::ConnType,
) -> bool {
    !open_in_tabs && conn_type == restdesk_protocol::ConnType::Desktop
}

/// 新连接前是否检查已有同对端会话（参照 RustDesk `windows.length > 1 || !openInTabs`）。
pub(super) fn should_check_existing_session(open_in_tabs: bool, has_other_windows: bool) -> bool {
    !open_in_tabs || has_other_windows
}

/// 独立会话窗口的 viewport id（按稳定窗口槽位隔离，槽位可被后续会话复用）。
pub(super) fn session_window_viewport_id(id: u64) -> egui::ViewportId {
    egui::ViewportId::from_hash_of(("restdesk-session-window", id))
}

/// 独立会话窗口标题：参照 RustDesk `getWindowNameWithId`，标签名后追加应用名。
pub(super) fn session_window_title(device_id: &str, host_name: &str) -> String {
    format!(
        "{} - RustDeskLocal",
        super::tabs::tab_label(device_id, host_name)
    )
}

impl RustDeskLocalApp {
    /// 获取可用的独立窗口槽位：优先复用非活动窗口池中最旧的槽位并恢复显示，
    /// 没有可复用槽位时使用本次会话 id 创建新窗口。
    pub(super) fn acquire_detached_window_slot(
        &mut self,
        ctx: &egui::Context,
        new_session_id: u64,
    ) -> u64 {
        if self.inactive_detached_windows.is_empty() {
            return new_session_id;
        }
        let slot = self.inactive_detached_windows.remove(0);
        let viewport_id = session_window_viewport_id(slot);
        ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Focus);
        log::info!("复用非活动独立会话窗口槽位 {slot}");
        slot
    }

    /// 查找指定远程地址与连接类型的已打开会话（用于参照 RustDesk 复用同对端会话）。
    pub(super) fn find_existing_session(
        &self,
        remote_addr: &str,
        conn_type: restdesk_protocol::ConnType,
    ) -> Option<u64> {
        self.sessions
            .iter()
            .find(|tab| tab.view.remote_addr() == remote_addr && tab.view.conn_type() == conn_type)
            .map(|tab| tab.id)
    }

    /// 聚焦已打开的同对端会话：独立窗口恢复并置顶，主窗口标签直接切换。
    pub(super) fn focus_existing_session(&mut self, ctx: &egui::Context, id: u64) -> bool {
        let Some(index) = self.sessions.iter().position(|t| t.id == id) else {
            return false;
        };
        if self.sessions[index].detached_window {
            let slot = self.sessions[index].window_slot.unwrap_or(id);
            self.focused_detached_session = Some(id);
            let viewport_id = session_window_viewport_id(slot);
            ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Focus);
        } else {
            self.activate_session(ctx, Some(id));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        ctx.request_repaint();
        true
    }

    /// 渲染全部独立会话窗口；处理窗口关闭、用户断开与其它会话动作。
    pub(super) fn show_detached_session_windows(&mut self, ctx: &egui::Context) {
        // 非活动窗口槽位继续保持隐藏 viewport 存活，供后续新连接复用（参照 RustDesk 隐藏子窗口）。
        let inactive_slots = self.inactive_detached_windows.clone();
        for slot in inactive_slots {
            let viewport_id = session_window_viewport_id(slot);
            ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Visible(false));
            let builder = egui::ViewportBuilder::default()
                .with_title("")
                .with_inner_size([1280.0, 720.0])
                .with_min_inner_size([640.0, 480.0])
                .with_visible(false);
            let _ = ctx.show_viewport_immediate(viewport_id, builder, |_ui, _class| true);
        }

        let ids: Vec<(u64, u64)> = self
            .sessions
            .iter()
            .filter(|t| t.detached_window)
            .map(|t| (t.id, t.window_slot.unwrap_or(t.id)))
            .collect();
        if ids.is_empty() {
            return;
        }
        let mut actions: Vec<(u64, SessionAction, String)> = Vec::new();
        let mut closed: Vec<(u64, String)> = Vec::new();
        let mut focused_here: Option<u64> = None;
        // 非活动窗口复用后同步 Windows 会话选择对话框等会话内模态框到所属窗口。
        let session_dialog = self.windows_session_dialog.take();
        let mut dialog_rendered_id: Option<u64> = None;
        let mut dialog_response: Option<(Option<u32>, bool)> = None;
        for (id, slot) in ids {
            let Some(index) = self.sessions.iter().position(|t| t.id == id) else {
                continue;
            };
            let title = session_window_title(
                self.sessions[index].view.device_id(),
                self.sessions[index].view.host_name(),
            );
            let host_name = self.sessions[index].view.host_name().to_string();
            let viewport_id = session_window_viewport_id(slot);
            let builder = egui::ViewportBuilder::default()
                .with_title(title)
                .with_inner_size([1280.0, 720.0])
                .with_min_inner_size([640.0, 480.0])
                .with_visible(true);
            let view = &mut self.sessions[index].view;
            let mut action = SessionAction::None;
            let mut is_focused = false;
            let mut close_requested = false;
            let dialog_for_tab = session_dialog.as_ref().filter(|d| d.tab_id == id);
            let keep = ctx.show_viewport_immediate(viewport_id, builder, |ui, _class| {
                if ui.input(|i| i.viewport().close_requested()) {
                    close_requested = true;
                    // 保持 viewport 存活，随后按 RustDesk 隐藏窗口并保留槽位。
                    return true;
                }
                is_focused = ui.input(|i| i.viewport().focused.unwrap_or(false));
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(colors::CANVAS))
                    .show(ui, |ui| {
                        action = view.show(ui);
                    });
                if let Some(dialog) = dialog_for_tab {
                    dialog_rendered_id = Some(dialog.tab_id);
                    dialog_response = Some(super::connect::show_windows_session_dialog_in_view(
                        ui, dialog,
                    ));
                }
                true
            });
            if close_requested {
                ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::CancelClose);
            }
            if !matches!(action, SessionAction::None) {
                actions.push((id, action, host_name.clone()));
            }
            if !keep || close_requested {
                closed.push((id, host_name));
            } else if is_focused {
                focused_here = Some(id);
            }
        }
        if let Some(dialog) = session_dialog {
            if dialog_rendered_id == Some(dialog.tab_id) {
                let (chosen, keep) = dialog_response.unwrap_or((None, true));
                self.finish_windows_session_dialog(dialog, chosen, keep);
            } else {
                // 属于主窗口标签或目标会话已不在独立窗口列表中的对话框交还主窗口绘制。
                self.windows_session_dialog = Some(dialog);
            }
        }
        if let Some(id) = focused_here {
            self.focused_detached_session = Some(id);
        } else if ctx.input(|i| i.viewport().focused.unwrap_or(false)) {
            // 主窗口获得焦点后清除独立窗口的剪贴板同步会话
            self.focused_detached_session = None;
        }
        for (id, action, host_name) in actions {
            self.handle_session_action(ctx, id, action, &host_name);
        }
        for (id, host_name) in closed {
            self.close_session(ctx, id);
            self.push_toast(
                if host_name.trim().is_empty() {
                    "已断开远程连接".to_string()
                } else {
                    format!("已断开与 {host_name} 的连接")
                },
                false,
            );
        }
    }
}
