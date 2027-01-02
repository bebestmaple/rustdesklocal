//! 新连接独立窗口：参照 RustDesk `enable-open-new-connections-in-tabs`。
//!
//! 默认所有连接在主窗口标签页中打开；关闭该选项后，新的桌面远程连接在
//! 各自独立的顶层窗口中打开，文件传输、查看摄像头、终端与端口转发仍使用标签页。

use super::*;

/// 是否把新连接放到独立窗口（参照 RustDesk：仅 RemoteDesktop 类型受该选项影响）。
pub(super) fn should_open_in_new_window(
    open_in_tabs: bool,
    conn_type: restdesk_protocol::ConnType,
) -> bool {
    !open_in_tabs && conn_type == restdesk_protocol::ConnType::Desktop
}

/// 独立会话窗口的 viewport id（按会话 id 隔离）。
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
    /// 渲染全部独立会话窗口；处理窗口关闭、用户断开与其它会话动作。
    pub(super) fn show_detached_session_windows(&mut self, ctx: &egui::Context) {
        let ids: Vec<u64> = self
            .sessions
            .iter()
            .filter(|t| t.detached_window)
            .map(|t| t.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        let mut actions: Vec<(u64, SessionAction, String)> = Vec::new();
        let mut closed: Vec<(u64, String)> = Vec::new();
        let mut focused_here: Option<u64> = None;
        for id in ids {
            let Some(index) = self.sessions.iter().position(|t| t.id == id) else {
                continue;
            };
            let title = session_window_title(
                self.sessions[index].view.device_id(),
                self.sessions[index].view.host_name(),
            );
            let host_name = self.sessions[index].view.host_name().to_string();
            let viewport_id = session_window_viewport_id(id);
            let builder = egui::ViewportBuilder::default()
                .with_title(title)
                .with_inner_size([1280.0, 720.0])
                .with_min_inner_size([640.0, 480.0]);
            let view = &mut self.sessions[index].view;
            let mut action = SessionAction::None;
            let mut is_focused = false;
            let keep = ctx.show_viewport_immediate(viewport_id, builder, |ui, _class| {
                if ui.input(|i| i.viewport().close_requested()) {
                    return false;
                }
                is_focused = ui.input(|i| i.viewport().focused.unwrap_or(false));
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(colors::CANVAS))
                    .show(ui, |ui| {
                        action = view.show(ui);
                    });
                true
            });
            if !matches!(action, SessionAction::None) {
                actions.push((id, action, host_name.clone()));
            }
            if !keep {
                closed.push((id, host_name));
            } else if is_focused {
                focused_here = Some(id);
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
