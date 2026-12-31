use super::*;

impl SessionView {
    /// 绘制独立端口转发会话界面（参照 RustDesk PortForwardPage：登录后添加本地端口映射，
    /// 远端目标固定为登录时绑定的目标，不再在页面内编辑）。
    pub(super) fn show_port_forward(&mut self, ui: &mut egui::Ui) -> SessionAction {
        if self.rdp {
            return self.show_rdp(ui);
        }
        self.poll_port_forward_pending();
        let mut action = SessionAction::None;
        let mut start = false;
        let mut enter_pressed = false;
        let mut stop_index: Option<usize> = None;
        let tunnel_allowed = self.session.permissions().tunnel;

        egui::Panel::top("restdesk-port-forward-toolbar")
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
                            "端口转发  ·  {}  ·  设备码 {}",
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
            });

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(colors::CANVAS))
            .show(ui, |ui| {
                ui.add_space(18.0);
                ui.vertical_centered(|ui| {
                    ui.set_max_width(640.0);
                    ui.label(RichText::new("端口转发").strong().size(20.0));
                    ui.add_space(4.0);
                    ui.label(theme::muted(
                        "添加本机监听端口，经被控端转发到其可访问的目标主机与端口",
                    ));
                    if !tunnel_allowed {
                        ui.label(
                            RichText::new(
                                "被控端已收回端口转发权限：现有映射继续转发，但无法新建映射",
                            )
                            .color(colors::WARN)
                            .small(),
                        );
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label("本地端口");
                        let edit = ui.add_enabled(
                            tunnel_allowed,
                            egui::TextEdit::singleline(&mut self.port_forward_local_port)
                                .hint_text("1-65535")
                                .desired_width(90.0),
                        );
                        enter_pressed =
                            edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        ui.label("→");
                        ui.label("远端主机");
                        ui.add_enabled(
                            tunnel_allowed,
                            egui::TextEdit::singleline(&mut self.port_forward_remote_host)
                                .hint_text("localhost")
                                .desired_width(140.0),
                        );
                        ui.label(":");
                        ui.label("远端端口");
                        ui.add_enabled(
                            tunnel_allowed,
                            egui::TextEdit::singleline(&mut self.port_forward_remote_port)
                                .hint_text("1-65535")
                                .desired_width(75.0),
                        );
                        if ui
                            .add_enabled(tunnel_allowed, egui::Button::new("添加映射"))
                            .clicked()
                        {
                            start = true;
                        }
                    });
                    if let Some(err) = &self.port_forward_error {
                        ui.add_space(4.0);
                        ui.label(RichText::new(err.clone()).color(colors::DANGER));
                    }
                    ui.add_space(8.0);
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .max_height(360.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if self.port_forward_entries.is_empty() {
                                ui.add_space(20.0);
                                ui.label(theme::muted(
                                    "暂无端口转发映射，请输入本地端口与远端目标后添加",
                                ));
                                return;
                            }
                            for (idx, entry) in self.port_forward_entries.iter().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.label(format!("127.0.0.1:{}", entry.rule.local_port));
                                    ui.label("→");
                                    ui.label(entry.rule.target());
                                    if entry.rx.is_some() {
                                        ui.label(RichText::new("正在连接…").color(colors::WARN));
                                    }
                                    if let Some(err) = &entry.error {
                                        ui.label(RichText::new(err.clone()).color(colors::DANGER));
                                    }
                                    if ui.button("移除").clicked() {
                                        stop_index = Some(idx);
                                    }
                                });
                            }
                        });
                });
            });

        if let Some(idx) = stop_index {
            self.stop_port_forward(idx);
        }
        if start || enter_pressed {
            self.start_port_forward();
        }
        action
    }

    /// 绘制 RDP 转发会话界面（参照 RustDesk PortForwardPage 的 `buildRdp`：显示本机
    /// 转发端口与 `New RDP` 按钮，按钮使用同一隧道再次启动 mstsc）。
    pub(super) fn show_rdp(&mut self, ui: &mut egui::Ui) -> SessionAction {
        let mut action = SessionAction::None;
        let mut new_rdp = false;

        egui::Panel::top("restdesk-rdp-toolbar")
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
                            "RDP  ·  {}  ·  设备码 {}",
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
            });

        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(colors::CANVAS))
            .show(ui, |ui| {
                ui.add_space(18.0);
                ui.vertical_centered(|ui| {
                    ui.set_max_width(640.0);
                    ui.label(RichText::new("RDP").strong().size(20.0));
                    ui.add_space(4.0);
                    ui.label(theme::muted(format!(
                        "经由被控端转发到 {}，并由本机 mstsc 打开",
                        self.port_forward_target
                    )));
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.label("本地端口");
                        match self
                            .rdp_binding
                            .as_ref()
                            .map(PortForwardBinding::local_port)
                        {
                            Some(port) => {
                                ui.label(RichText::new(format!("127.0.0.1:{port}")).strong());
                            }
                            None => {
                                ui.label(RichText::new("未建立").color(colors::DANGER));
                            }
                        }
                        ui.label("→ localhost (RDP)");
                    });
                    ui.add_space(12.0);
                    if ui.button("新建 RDP").clicked() {
                        new_rdp = true;
                    }
                    if let Some(err) = &self.port_forward_error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(err.clone()).color(colors::DANGER));
                    }
                });
            });

        if new_rdp {
            self.new_rdp_window();
        }
        action
    }
}
