use super::*;

impl RustDeskLocalApp {
    /// 左侧主导航栏（仿 RustDesk 布局）：本机、局域网设备、收藏、最近连接、设置与本机被控状态。
    pub(super) fn show_sidebar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("restdesk-sidebar")
            .resizable(false)
            .exact_size(200.0)
            .frame(
                Frame::NONE
                    .fill(colors::PANEL)
                    .inner_margin(Margin::symmetric(12, 14))
                    .stroke(Stroke::new(1.0, colors::BORDER)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("RustDeskLocal")
                            .size(21.0)
                            .strong()
                            .color(colors::PRIMARY),
                    );
                });
                ui.label(
                    RichText::new("局域网远程桌面")
                        .size(12.0)
                        .color(colors::MUTED),
                );
                ui.add_space(16.0);
                ui.separator();
                ui.add_space(10.0);

                let nav_items: Vec<(Tab, &str, &str)> = match self.conn_mode {
                    // 仅被控模式：隐藏所有主动连接入口，只保留本机与设置
                    ConnectionMode::IncomingOnly => {
                        vec![(Tab::Local, "", "本机"), (Tab::Settings, "", "设置")]
                    }
                    // 默认与仅主控模式：保留全部导航（仅主控模式的“本机”页只显示模式提示）
                    _ => vec![
                        (Tab::Local, "", "本机"),
                        (Tab::Devices, "", "局域网设备"),
                        (Tab::Favorites, "★", "收藏"),
                        (Tab::Recent, "", "最近连接"),
                        (Tab::Settings, "", "设置"),
                    ],
                };
                for (tab, icon, label) in nav_items {
                    let selected = self.tab == tab;
                    let base = if icon.is_empty() {
                        label.to_string()
                    } else {
                        format!("{icon} {label}")
                    };
                    let text = if selected {
                        RichText::new(format!("  {base}"))
                            .strong()
                            .color(Color32::WHITE)
                    } else {
                        RichText::new(format!("  {base}")).color(colors::TEXT)
                    };
                    let resp = ui.add_sized(
                        [ui.available_width(), 36.0],
                        egui::Button::new(text)
                            .fill(if selected {
                                colors::PRIMARY
                            } else {
                                colors::PANEL
                            })
                            .corner_radius(CornerRadius::same(8)),
                    );
                    if resp.clicked() {
                        // 进入设置页时重新枚举音频输入设备，反映热插拔变化
                        if tab == Tab::Settings && self.tab != Tab::Settings {
                            self.audio_input_devices =
                                restdesk_platform::list_audio_input_devices();
                        }
                        // 切换导航或再次点击“设置”时回到设置主页并关闭快捷键弹窗
                        if tab != self.tab || tab == Tab::Settings {
                            self.shortcuts_page = false;
                            self.shortcut_dialog = None;
                            self.shortcut_reset_confirm = false;
                        }
                        self.tab = tab;
                    }
                }

                // 底部状态区
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    let active_view = self
                        .active_session
                        .and_then(|id| self.sessions.iter().find(|t| t.id == id))
                        .map(|t| &t.view);
                    let (text, color) = if self.conn_mode.is_outgoing_only() {
                        ("仅主控模式".to_string(), colors::WARN)
                    } else {
                        match (self.host_snapshot.running, active_view) {
                            (true, Some(s)) => {
                                (format!("正在控制 {}", s.host_name()), colors::SUCCESS)
                            }
                            (true, None) => ("本机可被控".to_string(), colors::SUCCESS),
                            (false, _) => ("被控端未启动".to_string(), colors::DANGER),
                        }
                    };
                    ui.label(RichText::new(format!("● {text}")).color(color).size(12.5));
                    if !self.conn_mode.is_outgoing_only() {
                        ui.label(
                            theme::muted(format!(
                                "设备码 {}",
                                theme::format_device_code(&self.cfg.device_id)
                            ))
                            .size(11.5),
                        );
                    }
                    ui.separator();
                    ui.label(
                        theme::muted(format!("版本 {}", env!("CARGO_PKG_VERSION"))).size(11.5),
                    );
                });
            });
    }

    /// 当前页签的主体内容。
    pub(super) fn show_page(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(colors::BG).inner_margin(Margin::same(22)))
            .show(ui, |ui| match self.tab {
                Tab::Local => self.ui_local(ui),
                Tab::Devices => self.ui_devices(ui),
                Tab::Favorites => self.ui_favorites(ui),
                Tab::Recent => self.ui_recent(ui),
                Tab::Settings => {
                    if self.shortcuts_page {
                        self.ui_shortcuts(ui);
                    } else {
                        self.ui_settings(ui);
                    }
                }
            });
    }

    /// “本机”页：设备码、访问密码、被控开关、连接地址与当前状态。
    pub(super) fn ui_local(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("本机");
            ui.add_space(4.0);

            match self.conn_mode {
                ConnectionMode::OutgoingOnly => {
                    // 参照 RustDesk outgoing-only：不展示设备码、密码与本机被控信息
                    Frame::NONE
                        .fill(Color32::from_rgb(30, 41, 59))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new("仅主控模式")
                                    .strong()
                                    .size(16.0)
                                    .color(colors::TEXT),
                            );
                            ui.add_space(4.0);
                            ui.label(theme::muted(
                                "此版本只能连接其他设备，其他设备无法连接本机；本机不启动被控服务，也不对外公告。",
                            ));
                        });
                    return;
                }
                ConnectionMode::IncomingOnly => {
                    Frame::NONE
                        .fill(Color32::from_rgb(30, 41, 59))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new("仅被控模式")
                                    .strong()
                                    .color(colors::TEXT),
                            );
                            ui.label(theme::muted(
                                "此版本只接受其他设备连接本机，不能主动连接其他设备。",
                            ));
                        });
                    ui.add_space(12.0);
                }
                ConnectionMode::Normal => {}
            }

            if let Some(err) = &self.host_snapshot.error {
                error_banner(ui, err);
                ui.add_space(12.0);
            }

            // ---- 待审批的点击同意请求（参照 RustDesk 的连接确认弹窗） ----
            let pending = self.host_snapshot.pending_approval.clone();
            if let Some(req) = pending {
                Frame::NONE
                    .fill(Color32::from_rgb(66, 45, 12))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(format!(
                                "{}（{}）请求控制本机，等待你确认",
                                req.client_name, req.addr
                            ))
                            .strong()
                            .color(Color32::from_rgb(253, 230, 138)),
                        );
                        ui.label(
                            theme::muted(format!(
                                "已等待 {} 秒（60 秒内未操作将自动拒绝）",
                                req.waited_secs
                            ))
                            .small(),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let mut decided: Option<bool> = None;
                            if ui.add(theme::primary_button("接受")).clicked() {
                                decided = Some(true);
                            }
                            if ui.button("拒绝").clicked() {
                                decided = Some(false);
                            }
                            if let Some(accept) = decided {
                                let ok = self
                                    .host_respond_approval(req.token, accept)
                                    .unwrap_or(false);
                                if ok {
                                    self.push_toast(
                                        if accept {
                                            "已接受远程控制请求"
                                        } else {
                                            "已拒绝远程控制请求"
                                        },
                                        false,
                                    );
                                } else {
                                    self.push_toast("该请求已失效", true);
                                }
                            }
                        });
                    });
                ui.add_space(12.0);
                // 等待期间保持界面刷新，及时展示倒计时与状态变化
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            }

            // ---- 主控端语音通话请求与通话状态 ----
            if self.host_snapshot.voice_call_active {
                Frame::NONE
                    .fill(Color32::from_rgb(18, 52, 39))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("语音通话进行中")
                                .strong()
                                .color(Color32::from_rgb(167, 243, 208)),
                        );
                    });
                ui.add_space(10.0);
            }
            let pending_voice = self.host_snapshot.pending_voice_call.clone();
            if let Some(req) = pending_voice {
                Frame::NONE
                    .fill(Color32::from_rgb(66, 45, 12))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("主控端请求语音通话")
                                .strong()
                                .color(Color32::from_rgb(253, 230, 138)),
                        );
                        ui.label(
                            theme::muted(format!("已等待 {} 秒", req.waited_secs)).small(),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            let mut decided: Option<bool> = None;
                            if ui.add(theme::primary_button("接听")).clicked() {
                                decided = Some(true);
                            }
                            if ui.button("拒绝").clicked() {
                                decided = Some(false);
                            }
                            if let Some(accept) = decided {
                                let ok = self.host_respond_voice_call(accept).unwrap_or(false);
                                if ok {
                                    self.push_toast(
                                        if accept {
                                            "已接听语音通话"
                                        } else {
                                            "已拒绝语音通话"
                                        },
                                        false,
                                    );
                                } else {
                                    self.push_toast("该语音通话请求已失效", true);
                                }
                            }
                        });
                    });
                ui.add_space(12.0);
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            }

            // ---- 设备码 / 访问密码 / 被控开关 ----
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    // 左：设备码
                    ui.vertical(|ui| {
                        ui.label(RichText::new("本机设备码").color(colors::MUTED).size(13.0));
                        ui.label(
                            RichText::new(theme::format_device_code(&self.cfg.device_id))
                                .size(34.0)
                                .strong()
                                .color(Color32::WHITE),
                        );
                    });
                    ui.add_space(40.0);
                    // 右：一次性密码
                    let running = self.host_snapshot.running;
                    let one_time = if running {
                        self.host_snapshot.one_time_password.clone()
                    } else {
                        "------".to_string()
                    };
                    let verification = self.host_snapshot.verification_method;
                    let approval = self.host_snapshot.approval_mode;
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("一次性密码").color(colors::MUTED).size(13.0));
                            ui.label(
                                RichText::new(format!("{} 位", one_time.len()))
                                    .color(colors::MUTED)
                                    .size(12.0),
                            );
                            theme::help_icon(
                                ui,
                                format!(
                                    "一次性密码使用后自动轮换，可在本页手动刷新。当前验证方式：{}；当前审批方式：{}。",
                                    verification.zh_name(),
                                    approval.zh_name()
                                ),
                            );
                        });
                        let masked = "●".repeat(one_time.len().clamp(6, 10));
                        let shown = if self.password_visible {
                            one_time.clone()
                        } else {
                            masked
                        };
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(shown)
                                    .size(30.0)
                                    .strong()
                                    .color(colors::PRIMARY),
                            );
                            if ui
                                .small_button(if self.password_visible { "隐藏" } else { "显示" })
                                .clicked()
                            {
                                self.password_visible = !self.password_visible;
                            }
                            if ui.small_button("复制").clicked() && running {
                                self.copy_text(&one_time, "一次性密码已复制到剪贴板");
                            }
                            if ui.small_button("刷新").clicked() {
                                match self.host_refresh_password() {
                                    Ok(()) => self.push_toast("已生成新的一次性密码", false),
                                    Err(_) => {
                                        self.push_toast("被控端未启动，无法刷新密码", true)
                                    }
                                }
                            }
                        });
                        });
                });

                ui.add_space(6.0);
                ui.separator();
                ui.add_space(6.0);

                // 被控开关与状态
                ui.horizontal(|ui| {
                    let mut allow = self.host_snapshot.running && !self.host_snapshot.paused;
                    let changed = ui
                        .add_enabled(
                            self.host_snapshot.running,
                            egui::Checkbox::new(
                                &mut allow,
                                RichText::new("允许局域网内的其它设备控制本机").strong(),
                            ),
                        )
                        .changed();
                    if changed {
                        match self.host_set_paused(!allow) {
                            Ok(()) => log::info!("允许被控：{allow}"),
                            Err(e) => self.push_toast(format!("切换被控状态失败：{e}"), true),
                        }
                    }
                    if self.host_snapshot.running {
                        if self.host_snapshot.paused {
                            ui.label(RichText::new("已暂停").color(colors::WARN));
                        } else if self.host_snapshot.busy {
                            ui.label(RichText::new("● 正在被远程控制").color(colors::PRIMARY));
                        } else {
                            ui.label(theme::muted("● 等待主控端连接"));
                        }
                    }
                });
            });

            // ---- 连接地址 / 当前状态 ----
            ui.add_space(14.0);
            ui.horizontal_top(|ui| {
                theme::card().show(ui, |ui| {
                    // 注意：卡片位于 horizontal_top 内，内部需显式 vertical 才会逐行排列
                    ui.vertical(|ui| {
                        ui.set_min_width(380.0);
                        ui.set_min_height(140.0);
                        ui.label(RichText::new("连接地址").strong().size(15.0));
                        ui.add_space(4.0);
                        let port = self.host_snapshot.control_port;
                        let ips = discovery::local_ipv4_addresses();
                        if ips.is_empty() {
                            ui.label(theme::muted("未检测到局域网 IPv4 地址，请检查网卡连接"));
                        }
                        for ip in ips {
                            ui.label(
                                RichText::new(format!("{ip}:{port}"))
                                    .monospace()
                                    .size(15.0)
                                    .color(colors::TEXT),
                            );
                        }
                    });
                });
                ui.add_space(14.0);
                theme::card().show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.set_min_width(380.0);
                        ui.set_min_height(140.0);
                        ui.label(RichText::new("当前状态").strong().size(15.0));
                        ui.add_space(4.0);
                        match self.host_snapshot.active.clone() {
                            Some(client) => {
                                ui.label(
                                    RichText::new(format!(
                                        "{}：{}",
                                        if client.view_camera {
                                            "正在查看摄像头"
                                        } else if client.file_transfer {
                                            "正在传输文件"
                                        } else if client.terminal {
                                            "正在远程终端"
                                        } else if client.port_forward {
                                            "正在端口转发"
                                        } else {
                                            "正在被控"
                                        },
                                        client.name
                                    ))
                                    .strong()
                                    .color(colors::SUCCESS),
                                );
                                ui.label(theme::muted(format!("来源地址：{}", client.addr)));
                                ui.label(theme::muted(format!(
                                    "已持续：{} 秒",
                                    client.elapsed_secs
                                )));
                                if !client.file_transfer && !client.terminal && !client.port_forward {
                                    ui.label(theme::muted(format!(
                                        "已推送：{} 帧 · {} · {:.1} fps",
                                        client.frames,
                                        theme::format_bytes(client.bytes),
                                        client.fps
                                    )));
                                }
                                if client.file_transfer {
                                    ui.label(theme::muted(format!(
                                        "传输加密：{}",
                                        if client.encrypted { "加密" } else { "明文" }
                                    )));
                                    let mut file_transfer = client.permissions.file_transfer;
                                    if ui.checkbox(&mut file_transfer, "文件传输").changed() {
                                        if let Err(e) = self.host_set_active_permission(
                                            PermissionKind::FileTransfer,
                                            file_transfer,
                                        ) {
                                            self.push_toast(
                                                format!("切换会话权限失败：{e}"),
                                                true,
                                            );
                                        }
                                    }
                                } else if client.view_camera {
                                    ui.label(theme::muted(format!(
                                        "传输加密：{}",
                                        if client.encrypted { "加密" } else { "明文" }
                                    )));
                                    let mut recording = client.permissions.recording;
                                    if ui.checkbox(&mut recording, "会话录制").changed() {
                                        if let Err(e) = self
                                            .host_set_active_permission(
                                                PermissionKind::Recording,
                                                recording,
                                            )
                                        {
                                            self.push_toast(
                                                format!("切换会话权限失败：{e}"),
                                                true,
                                            );
                                        }
                                    }
                                } else if client.terminal {
                                    ui.label(theme::muted(format!(
                                        "传输加密：{}",
                                        if client.encrypted { "加密" } else { "明文" }
                                    )));
                                    let mut terminal = client.permissions.terminal;
                                    if ui.checkbox(&mut terminal, "远程终端").changed() {
                                        if let Err(e) = self.host_set_active_permission(
                                            PermissionKind::Terminal,
                                            terminal,
                                        ) {
                                            self.push_toast(
                                                format!("切换会话权限失败：{e}"),
                                                true,
                                            );
                                        }
                                    }
                                } else if client.port_forward {
                                    ui.label(theme::muted(format!(
                                        "传输加密：{}",
                                        if client.encrypted { "加密" } else { "明文" }
                                    )));
                                    let mut tunnel = client.permissions.tunnel;
                                    if ui.checkbox(&mut tunnel, "端口转发").changed() {
                                        if let Err(e) = self.host_set_active_permission(
                                            PermissionKind::Tunnel,
                                            tunnel,
                                        ) {
                                            self.push_toast(
                                                format!("切换会话权限失败：{e}"),
                                                true,
                                            );
                                        }
                                    }
                                } else {
                                    ui.label(theme::muted(format!(
                                        "隐私屏：{}",
                                        if client.privacy_on { "已开启" } else { "未开启" }
                                    )));
                                    ui.label(theme::muted(format!(
                                        "传输加密：{} · 本机键鼠锁定：{}",
                                        if client.encrypted { "加密" } else { "明文" },
                                        if client.privacy_locked { "已锁定" } else { "未锁定" }
                                    )));
                                    ui.add_space(4.0);
                                    ui.label(RichText::new("本次会话权限").size(13.0));
                                    let mut perms = client.permissions;
                                    for kind in PermissionKind::ALL {
                                        let mut enabled = perms.get(kind);
                                        if ui.checkbox(&mut enabled, kind.zh_name()).changed() {
                                            if let Err(e) =
                                                self.host_set_active_permission(kind, enabled)
                                            {
                                                self.push_toast(
                                                    format!("切换会话权限失败：{e}"),
                                                    true,
                                                );
                                            }
                                        }
                                        perms.set(kind, enabled);
                                    }
                                }
                                if !client.view_camera
                                    && !client.file_transfer
                                    && !client.terminal
                                    && !client.port_forward
                                    && ui.button("打开文字聊天").clicked()
                                {
                                    self.host_chat_open = true;
                                }
                                if !client.view_camera
                                    && !client.file_transfer
                                    && !client.terminal
                                    && !client.port_forward
                                    && client.from_switch
                                {
                                    ui.add_space(4.0);
                                    let btn = egui::Button::new(
                                        RichText::new("切回控制端").color(Color32::WHITE),
                                    )
                                    .fill(colors::PURPLE);
                                    if ui.add(btn).clicked() {
                                        match self.host_send_switch_back() {
                                            Ok(()) => {
                                                self.push_toast("已请求切回控制端", false)
                                            }
                                            Err(e) => self.push_toast(
                                                format!("切回控制端失败：{e}"),
                                                true,
                                            ),
                                        }
                                    }
                                }
                            }
                            None => {
                                ui.label(theme::muted("当前没有主控端连接本机"));
                                if self.host_snapshot.running {
                                    ui.label(theme::muted(format!(
                                        "累计被控会话：{} 次",
                                        self.host_snapshot.sessions_total
                                    )));
                                }
                            }
                        }
                    });
                });
            });

            // ---- 文件传输（接收目录与最近接收记录） ----
            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("文件传输与隐私屏").strong().size(15.0));
                    theme::help_icon(
                        ui,
                        "主控端可发送文件或复制文件到本机剪贴板，文件保存到本机接收目录；隐私屏开启后本机屏幕显示遮罩且不会被主控端截到，可同时锁定本机键鼠（按 Ctrl+P 解除锁定）。",
                    );
                });
                ui.add_space(4.0);
                let receive_dir = self.host_snapshot.receive_dir.clone();
                ui.horizontal(|ui| {
                    ui.label(theme::muted("文件接收目录："));
                    ui.monospace(receive_dir);
                });
                let last = self.host_snapshot.last_received_file.clone();
                match last {
                    Some(path) => {
                        ui.horizontal(|ui| {
                            ui.label(theme::muted("最近接收的文件："));
                            ui.monospace(path);
                        });
                    }
                    None => {
                        ui.label(theme::muted("最近接收的文件：暂无"));
                    }
                }
            });
        });
    }

    /// “局域网设备”页：刷新、手动添加发现目标、设备列表。
    pub(super) fn ui_devices(&mut self, ui: &mut egui::Ui) {
        let mut connect_request: Option<(String, String)> = None;
        let mut rdp_connect_request: Option<(String, String)> = None;
        let mut rdp_settings_request: Option<(String, String)> = None;
        let mut favorite_toggle: Option<String> = None;

        ui.horizontal(|ui| {
            ui.heading("局域网设备");
            ui.add_space(12.0);
            // 自动发现开关：即时启停并写入配置
            let mut discovery_on = self.cfg.discovery_enabled;
            if ui
                .checkbox(&mut discovery_on, "启用局域网自动发现")
                .changed()
            {
                self.set_discovery_enabled(discovery_on);
            }
            ui.label(theme::muted(format!(
                "（UDP {} 广播）",
                self.cfg.discovery_port
            )));
            ui.add_space(8.0);
            let can_refresh = self.cfg.discovery_enabled && self.host_snapshot.discovery_running;
            if ui
                .add_enabled(can_refresh, egui::Button::new("刷新"))
                .clicked()
            {
                match self.host_discover_refresh() {
                    Ok(n) => self.push_toast(format!("已发送发现查询（{n} 个广播目标）"), false),
                    Err(e) => self.push_toast(e, true),
                }
            }
            if ui.button("手动输入地址连接").clicked() {
                connect_request = Some(("手动输入地址".to_string(), String::new()));
            }
        });
        ui.add_space(4.0);

        // 手动添加发现目标（单播）；关闭自动发现时禁用
        ui.add_enabled_ui(self.cfg.discovery_enabled, |ui| {
            ui.horizontal(|ui| {
                ui.label(theme::muted("单播发现目标"));
                ui.add(
                    egui::TextEdit::singleline(&mut self.manual_addr)
                        .hint_text(format!(
                            "IP，如 192.168.1.20（UDP {}）",
                            self.cfg.discovery_port
                        ))
                        .desired_width(260.0),
                );
                if ui.button("添加").clicked() {
                    let text = self.manual_addr.trim().to_string();
                    match parse_target(&text, self.cfg.discovery_port) {
                        Ok(addr) => {
                            // 禁止把本机地址添加为发现目标
                            match validate_target_not_self(addr, &discovery::local_ipv4_addresses())
                            {
                                Err(msg) => self.push_toast(msg, true),
                                Ok(()) => match self.host_discover_add_target(addr) {
                                    Ok(()) => {
                                        self.manual_addr.clear();
                                        self.push_toast(
                                            format!(
                                                "已添加发现目标 {addr}，等待对方公告（约 2 秒）"
                                            ),
                                            false,
                                        );
                                    }
                                    Err(e) => {
                                        self.push_toast(format!("无法添加发现目标：{e}"), true)
                                    }
                                },
                            }
                        }
                        Err(msg) => self.push_toast(msg, true),
                    }
                }
            });
        });
        ui.add_space(10.0);

        let devices = self.host_snapshot.devices.clone();
        let discovery_running = self.host_snapshot.discovery_running;

        egui::ScrollArea::vertical().show(ui, |ui| {
            if !self.cfg.discovery_enabled {
                ui.label(theme::muted("自动发现已关闭，可直接输入地址连接。"));
                ui.add_space(6.0);
            } else if !discovery_running {
                error_banner(ui, "局域网发现服务未启动（UDP 端口可能被占用）。");
                ui.add_space(10.0);
            }
            if devices.is_empty() {
                theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(if !self.cfg.discovery_enabled {
                                "局域网自动发现已关闭"
                            } else {
                                "未发现设备"
                            })
                            .strong(),
                        );
                        theme::help_icon(
                            ui,
                            "请确认两台电脑在同一局域网、对方已运行 RustDeskLocal 并开启自动发现，且 Windows 防火墙已放行 UDP 21117 与 TCP 21118；也可以手动输入对方 IP 连接。",
                        );
                    });
                });
            } else {
                for dev in &devices {
                    let (status_text, status_color) = if dev.paused {
                        ("已暂停被控", colors::MUTED)
                    } else if dev.busy {
                        ("忙碌中", colors::WARN)
                    } else {
                        ("在线", colors::SUCCESS)
                    };
                    let card = theme::card_tight().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&dev.hostname)
                                            .size(16.0)
                                            .strong()
                                            .color(Color32::WHITE),
                                    );
                                    ui.label(
                                        RichText::new(format!("● {status_text}"))
                                            .color(status_color)
                                            .size(13.0),
                                    );
                                });
                                ui.label(theme::muted(format!(
                                    "设备码 {}  ·  {}  ·  版本 {}",
                                    dev.device_id,
                                    dev.socket_addr(),
                                    dev.version
                                )));
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.add(theme::primary_button("连接")).clicked() {
                                    connect_request = Some((
                                        format!("{} ({})", dev.hostname, dev.socket_addr().ip()),
                                        dev.socket_addr().to_string(),
                                    ));
                                }
                                let addr = dev.socket_addr().to_string();
                                let fav = self.cfg.is_favorite(&addr);
                                if ui
                                    .button(if fav { "★ 已收藏" } else { "☆ 收藏" })
                                    .clicked()
                                {
                                    favorite_toggle = Some(addr);
                                }
                            });
                        });
                    });
                    let card_addr = dev.socket_addr().to_string();
                    let card_title = format!("{} ({})", dev.hostname, dev.socket_addr().ip());
                    card.response.context_menu(|ui| {
                        if ui.button("RDP").clicked() {
                            rdp_connect_request = Some((card_title.clone(), card_addr.clone()));
                            ui.close();
                        }
                        if ui.button("RDP 设置…").clicked() {
                            rdp_settings_request = Some((dev.hostname.clone(), card_addr.clone()));
                            ui.close();
                        }
                    });
                    ui.add_space(8.0);
                }
            }
        });

        if let Some(addr) = favorite_toggle {
            self.toggle_favorite(&addr);
        }
        if let Some((title, addr)) = connect_request {
            self.open_connect_dialog(title, addr);
        }
        if let Some((title, addr)) = rdp_connect_request {
            self.open_rdp_connect_dialog(title, addr);
        }
        if let Some((title, addr)) = rdp_settings_request {
            self.open_rdp_settings_dialog(title, addr);
        }
    }

    /// “收藏”页：展示已收藏设备地址，可连接或取消收藏。
    pub(super) fn ui_favorites(&mut self, ui: &mut egui::Ui) {
        let mut connect_request: Option<(String, String)> = None;
        let mut rdp_connect_request: Option<(String, String)> = None;
        let mut rdp_settings_request: Option<(String, String)> = None;
        let mut favorite_toggle: Option<String> = None;
        ui.horizontal(|ui| {
            ui.heading("收藏");
        });
        ui.add_space(10.0);
        let favorites = self.cfg.favorites.clone();
        let devices = self.host_snapshot.devices.clone();
        egui::ScrollArea::vertical().show(ui, |ui| {
            if favorites.is_empty() {
                theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("暂无收藏").strong());
                    theme::help_icon(ui, "在“局域网设备”或“最近连接”页点击“☆ 收藏”即可添加。");
                });
            }
            for addr in &favorites {
                let dev = devices
                    .iter()
                    .find(|d| d.socket_addr().to_string() == *addr);
                let online = dev.is_some();
                let hostname = dev
                    .map(|d| d.hostname.clone())
                    .unwrap_or_else(|| addr.clone());
                let card = theme::card_tight().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&hostname)
                                        .size(16.0)
                                        .strong()
                                        .color(Color32::WHITE),
                                );
                                if online {
                                    ui.label(
                                        RichText::new("● 在线").color(colors::SUCCESS).size(13.0),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("● 未发现（仍可直接按地址连接）")
                                            .color(colors::MUTED)
                                            .size(12.0),
                                    );
                                }
                            });
                            ui.label(theme::muted(addr.clone()));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(theme::primary_button("连接")).clicked() {
                                connect_request = Some((hostname.clone(), addr.clone()));
                            }
                            if ui.button("取消收藏").clicked() {
                                favorite_toggle = Some(addr.clone());
                            }
                        });
                    });
                });
                card.response.context_menu(|ui| {
                    if ui.button("RDP").clicked() {
                        rdp_connect_request = Some((hostname.clone(), addr.clone()));
                        ui.close();
                    }
                    if ui.button("RDP 设置…").clicked() {
                        rdp_settings_request = Some((hostname.clone(), addr.clone()));
                        ui.close();
                    }
                });
                ui.add_space(8.0);
            }
        });
        if let Some(addr) = favorite_toggle {
            self.toggle_favorite(&addr);
        }
        if let Some((title, addr)) = connect_request {
            self.open_connect_dialog(title, addr);
        }
        if let Some((title, addr)) = rdp_connect_request {
            self.open_rdp_connect_dialog(title, addr);
        }
        if let Some((title, addr)) = rdp_settings_request {
            self.open_rdp_settings_dialog(title, addr);
        }
    }

    /// “最近连接”页：展示最近成功连接的设备，可快速重连或收藏。
    pub(super) fn ui_recent(&mut self, ui: &mut egui::Ui) {
        let mut connect_request: Option<(String, String)> = None;
        let mut rdp_connect_request: Option<(String, String)> = None;
        let mut rdp_settings_request: Option<(String, String)> = None;
        let mut favorite_toggle: Option<String> = None;
        let mut clear_recent = false;
        ui.horizontal(|ui| {
            ui.heading("最近连接");
            ui.add_space(8.0);
            if ui.button("清空记录").clicked() {
                clear_recent = true;
            }
        });
        ui.add_space(10.0);
        let recent = self.cfg.recent.clone();
        let now = Self::now_ms();
        egui::ScrollArea::vertical().show(ui, |ui| {
            if recent.is_empty() {
                theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("暂无最近连接").strong());
                });
            }
            for entry in &recent {
                let ago = format_ago(now, entry.last_time_ms);
                let card = theme::card_tight().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(&entry.hostname)
                                    .size(16.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.label(theme::muted(format!("{}  ·  {}", entry.addr, ago)));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(theme::primary_button("重新连接")).clicked() {
                                connect_request =
                                    Some((entry.hostname.clone(), entry.addr.clone()));
                            }
                            let fav = self.cfg.is_favorite(&entry.addr);
                            if ui.button(if fav { "★ 已收藏" } else { "☆ 收藏" }).clicked()
                            {
                                favorite_toggle = Some(entry.addr.clone());
                            }
                        });
                    });
                });
                card.response.context_menu(|ui| {
                    if ui.button("RDP").clicked() {
                        rdp_connect_request = Some((entry.hostname.clone(), entry.addr.clone()));
                        ui.close();
                    }
                    if ui.button("RDP 设置…").clicked() {
                        rdp_settings_request = Some((entry.hostname.clone(), entry.addr.clone()));
                        ui.close();
                    }
                });
                ui.add_space(8.0);
            }
        });
        if clear_recent {
            self.cfg.recent.clear();
            if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                self.push_toast(format!("保存配置失败：{e}"), true);
            } else {
                self.push_toast("已清空最近连接记录", false);
            }
        }
        if let Some(addr) = favorite_toggle {
            self.toggle_favorite(&addr);
        }
        if let Some((title, addr)) = connect_request {
            self.open_connect_dialog(title, addr);
        }
        if let Some((title, addr)) = rdp_connect_request {
            self.open_rdp_connect_dialog(title, addr);
        }
        if let Some((title, addr)) = rdp_settings_request {
            self.open_rdp_settings_dialog(title, addr);
        }
    }
}
