use super::*;

impl SessionView {
    /// 绘制独立文件传输会话界面（参照 RustDesk File Transfer 连接：只显示文件管理器，不渲染远程画面）。
    pub(super) fn show_file_transfer(&mut self, ui: &mut egui::Ui) -> SessionAction {
        let mut action = SessionAction::None;
        let mut open_requested = false;

        egui::Panel::top("restdesk-file-transfer-toolbar")
            .frame(
                Frame::NONE
                    .fill(colors::PANEL)
                    .inner_margin(Margin::symmetric(14, 8))
                    .stroke(egui::Stroke::new(1.0, colors::BORDER)),
            )
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("● 已连接").color(colors::SUCCESS).strong());
                    ui.label(
                        RichText::new(format!(
                            "文件传输  ·  {}  ·  设备码 {}",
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
                    if self.file_manager.is_none() && ui.button("打开文件管理器").clicked() {
                        open_requested = true;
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
                    });
                });
                self.show_transfer_rows(ui);
            });

        if open_requested {
            self.open_file_manager();
            open_requested = false;
        }

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(colors::CANVAS))
            .show(ui, |ui| {
                if self.file_manager.is_none() {
                    ui.centered_and_justified(|ui| {
                        if ui.button("打开文件管理器").clicked() {
                            open_requested = true;
                        }
                    });
                }
            });
        if open_requested {
            self.open_file_manager();
        }

        // 复用主会话的远程文件管理器窗口，悬停在文件传输界面之上
        self.show_file_manager(ui.ctx());

        action
    }

    /// 绘制文件传输进度/结果列表（没有传输时隐藏），供远程桌面与独立文件传输会话共用。
    pub(super) fn show_transfer_rows(&mut self, ui: &mut egui::Ui) {
        if self.transfers.is_empty() {
            return;
        }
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
                            TransferDirection::Upload => u.remote_path.clone().unwrap_or_default(),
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
                        let err = u.error.clone().unwrap_or_else(|| "未知错误".to_string());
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
}
