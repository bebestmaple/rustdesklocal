//! 键盘快捷键配置子页（参照 RustDesk 桌面端快捷键页）。
//!
//! 启用/透传开关位于设置主页，本页只负责分组动作列表、录制绑定、清除、
//! 冲突替换与恢复默认。

use super::*;
use crate::shortcuts::{
    ACTION_GROUPS, ShortcutAction, ShortcutBinding, ShortcutModifier, action_label,
    canonical_modifiers, format_binding, is_modifier_key, key_name_for_event, mods_from_egui,
};

/// 录制快捷键对话框的临时状态。
pub(super) struct ShortcutDialogState {
    /// 正在编辑的动作
    action: ShortcutAction,
    /// 最近一次按下的修饰键集合
    mods: Vec<ShortcutModifier>,
    /// 最近一次合法按下的非修饰键名
    key: Option<String>,
    /// 最近一次按下但不受支持的键显示名（用于提示）
    unsupported: Option<String>,
}

impl ShortcutDialogState {
    fn new(action: ShortcutAction) -> Self {
        Self {
            action,
            mods: Vec::new(),
            key: None,
            unsupported: None,
        }
    }
}

impl RustDeskLocalApp {
    /// 保存快捷键配置并反馈错误。
    pub(super) fn persist_shortcuts(&mut self) {
        if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
            log::warn!("保存快捷键配置失败: {e}");
            self.push_toast(format!("保存快捷键配置失败：{e}"), true);
        }
    }

    /// “键盘快捷键”子页：分组动作列表 + 恢复默认。
    pub(super) fn ui_shortcuts(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.button("← 设置").clicked() {
                    self.shortcuts_page = false;
                }
                ui.add_space(6.0);
                ui.heading("键盘快捷键");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("恢复默认").clicked() {
                        self.shortcut_reset_confirm = true;
                    }
                });
            });
            ui.add_space(10.0);

            if self.cfg.keyboard_shortcuts.enabled {
                let config = self.cfg.keyboard_shortcuts.clone();
                let mut edit_action: Option<ShortcutAction> = None;
                let mut clear_action: Option<ShortcutAction> = None;

                for (group_idx, (title, actions)) in ACTION_GROUPS.iter().enumerate() {
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(*title).strong().color(colors::PRIMARY));
                        ui.separator();
                    });
                    ui.add_space(2.0);
                    egui::Grid::new(("restdesk-shortcut-grid", group_idx))
                        .num_columns(4)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            for &action in *actions {
                                ui.set_min_width(220.0);
                                ui.label(action.label());
                                let binding = config.binding_for(action);
                                let (text, color) = match binding {
                                    Some(b) => (format_binding(&b.key, &b.mods), colors::TEXT),
                                    None => ("—".to_string(), colors::MUTED),
                                };
                                ui.add(egui::Label::new(
                                    RichText::new(text).monospace().color(color),
                                ));
                                if ui.small_button("编辑").clicked() {
                                    edit_action = Some(action);
                                }
                                if binding.is_some() {
                                    if ui.small_button("清除").clicked() {
                                        clear_action = Some(action);
                                    }
                                } else {
                                    // 占位保持四列对齐
                                    ui.add_space(1.0);
                                }
                                ui.end_row();
                            }
                        });
                }

                if let Some(action) = clear_action {
                    self.cfg.keyboard_shortcuts.clear_binding(action);
                    self.persist_shortcuts();
                }
                if let Some(action) = edit_action {
                    self.shortcut_dialog = Some(ShortcutDialogState::new(action));
                }
            }
        });

        self.show_shortcut_dialogs(ui.ctx());
    }

    /// 绘制恢复默认确认框与录制快捷键对话框。
    fn show_shortcut_dialogs(&mut self, ctx: &egui::Context) {
        if self.shortcut_reset_confirm {
            egui::Window::new("恢复默认")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("将用默认绑定替换当前所有快捷键绑定，是否继续？");
                    ui.add_space(6.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(theme::primary_button("确定")).clicked() {
                            self.cfg.keyboard_shortcuts.reset_to_defaults();
                            self.persist_shortcuts();
                            self.shortcut_reset_confirm = false;
                        }
                        if ui.button("取消").clicked() {
                            self.shortcut_reset_confirm = false;
                        }
                    });
                });
        }

        let Some(dialog) = self.shortcut_dialog.as_mut() else {
            return;
        };
        // 捕获按键事件：Esc 取消；纯修饰键静默忽略；其他键记录修饰键 + 物理键名
        let events = ctx.input(|i| i.events.clone());
        let mut cancel = false;
        for event in events {
            let egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } = event
            else {
                continue;
            };
            if key == egui::Key::Escape {
                cancel = true;
                break;
            }
            let mods = mods_from_egui(&modifiers);
            // 未按修饰键的 Tab 交给对话框切换焦点（与 RustDesk 一致）
            if key == egui::Key::Tab && mods.is_empty() {
                continue;
            }
            if let Some(name) = key_name_for_event(key, physical_key) {
                dialog.mods = mods;
                dialog.key = Some(name.to_string());
                dialog.unsupported = None;
            } else if is_modifier_key(key) {
                // 纯修饰键：只更新修饰键状态，尚未按下非修饰键
                dialog.mods = mods;
                dialog.key = None;
                dialog.unsupported = None;
            } else {
                dialog.mods = mods;
                dialog.key = None;
                dialog.unsupported = Some(format!("{key:?}"));
            }
        }
        if cancel {
            self.shortcut_dialog = None;
            return;
        }

        let action = dialog.action;
        let key = dialog.key.clone();
        let mods = dialog.mods.clone();
        let unsupported = dialog.unsupported.clone();
        let conflict = key.as_ref().filter(|_| !mods.is_empty()).and_then(|k| {
            self.cfg
                .keyboard_shortcuts
                .conflict_with(action.id(), k, &mods)
                .map(str::to_string)
        });
        let can_save = key.is_some() && !mods.is_empty() && unsupported.is_none();

        let mut cancel_clicked = false;
        let mut save_requested = false;
        egui::Window::new(format!("设置快捷键：{}", action.label()))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(380.0);
                ui.label(theme::muted("按下要使用的快捷键组合。"));
                ui.add_space(8.0);
                Frame::NONE
                    .stroke(egui::Stroke::new(1.0, colors::BORDER))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(12, 18))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            if let Some(k) = &key {
                                ui.label(
                                    RichText::new(format_binding(k, &mods))
                                        .size(18.0)
                                        .strong()
                                        .color(colors::TEXT),
                                );
                            } else {
                                ui.label(theme::muted("按下组合键…").size(18.0));
                            }
                        });
                    });
                ui.add_space(8.0);
                if let Some(bad) = &unsupported {
                    ui.label(
                        RichText::new(format!("“{bad}”不能用作快捷键。")).color(colors::DANGER),
                    );
                } else if key.is_none() {
                    ui.label(theme::muted("请按下快捷键组合…"));
                } else if key.is_some() && mods.is_empty() {
                    ui.label(
                        RichText::new("必须包含 Ctrl / Alt / Shift 中的至少一个修饰键")
                            .color(colors::DANGER),
                    );
                } else if let Some(other) = &conflict {
                    ui.label(
                        RichText::new(format!("已绑定到“{}”", action_label(other)))
                            .color(colors::WARN),
                    );
                } else if can_save {
                    ui.label(RichText::new("可用").color(colors::SUCCESS));
                }
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let save_label = if conflict.is_some() {
                        "替换"
                    } else {
                        "保存"
                    };
                    if ui
                        .add_enabled(can_save, theme::primary_button(save_label))
                        .clicked()
                    {
                        save_requested = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel_clicked = true;
                    }
                });
            });

        if cancel_clicked {
            self.shortcut_dialog = None;
            return;
        }
        if save_requested
            && let Some(k) = key
            && !mods.is_empty()
            && unsupported.is_none()
        {
            let binding = ShortcutBinding {
                action: action.id().to_string(),
                mods: canonical_modifiers(&mods),
                key: k,
            };
            self.cfg.keyboard_shortcuts.set_binding(
                action.id(),
                Some(binding),
                conflict.as_deref(),
            );
            self.persist_shortcuts();
            self.shortcut_dialog = None;
        }
    }
}
