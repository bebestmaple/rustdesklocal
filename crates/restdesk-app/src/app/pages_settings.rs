use super::*;

impl RustDeskLocalApp {
    /// “设置”页：端口、帧率、质量、密码、加密、系统集成与防火墙命令。
    pub(super) fn ui_settings(&mut self, ui: &mut egui::Ui) {
        // 参照 RustDesk：已安装后台服务且设置了 PIN 码时，进入设置页需先解锁
        if self.service_installed
            && !self.cfg.unlock_pin.trim().is_empty()
            && !self.settings_unlocked
        {
            self.ui_settings_pin_gate(ui);
            return;
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("设置");
            ui.add_space(6.0);

            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("服务与画质").strong().size(15.0));
                    theme::help_icon(
                        ui,
                        "一次性密码长度为 6/8/10 位，默认使用不含易混淆字符的小写字母与数字，可勾选「数字一次性密码」仅使用数字；使用后自动轮换；永久密码为 6-64 个字符，使用本机密钥加密保存。优先加密：双方支持时启用 ChaCha20-Poly1305；一方强制、另一方关闭时拒绝连接。控制端口需重启后生效。",
                    );
                });
                ui.add_space(6.0);
                egui::Grid::new("restdesk-settings-grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("控制端口（TCP）");
                        ui.add(egui::TextEdit::singleline(&mut self.settings_port).desired_width(120.0));
                        ui.end_row();

                        ui.label("默认帧率上限");
                        ui.add(egui::Slider::new(&mut self.settings_fps, 5..=30).suffix(" fps"));
                        ui.end_row();

                        ui.label("默认画面质量");
                        ui.add(egui::Slider::new(&mut self.settings_quality, 30..=95));
                        ui.end_row();

                        ui.label("屏幕采集");
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.settings_dxgi_capture, "使用 DirectX 捕获屏幕");
                            theme::help_icon(
                                ui,
                                "优先使用 DXGI 桌面复制采集；不可用或失败时自动回退 GDI，旋转显示器使用 GDI。对之后打开的会话与切换显示器生效。",
                            );
                        });
                        ui.end_row();

                        ui.label("自适应码率");
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.settings_adaptive_bitrate, "根据网络延迟自动调整");
                            theme::help_icon(
                                ui,
                                "每秒发送延迟探针，网络拥塞时自动降低帧率与码率（JPEG 回退时降低质量），网络恢复后逐步回升。对之后打开的会话生效。",
                            );
                        });
                        ui.end_row();

                        ui.label("视频编解码");
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label("编解码器偏好");
                                egui::ComboBox::from_id_salt("restdesk-settings-video-codec")
                                    .selected_text(self.settings_video_codec_preference.name())
                                    .width(100.0)
                                    .show_ui(ui, |ui| {
                                        for pref in VideoCodecPreference::ALL {
                                            ui.selectable_value(
                                                &mut self.settings_video_codec_preference,
                                                pref,
                                                pref.name(),
                                            );
                                        }
                                    });
                                theme::help_icon(
                                    ui,
                                    "自动顺序参照 RustDesk：H.265 > H.264 > AV1 > VP9 > VP8；也可指定优先使用某一种格式。被控端无共同编码能力时回退 JPEG。对之后打开的会话生效。",
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut self.settings_hardware_codec, "启用硬件编解码（H.264/H.265）");
                                theme::help_icon(
                                    ui,
                                    "通过 Windows Media Foundation 使用 GPU 编解码 H.264/H.265（对应 RustDesk 的启用硬件编解码）；关闭后改用软件 VP8/VP9/AV1，指定 H.264/H.265 偏好时也会回退软件格式。对之后打开的会话生效。",
                                );
                            });
                        });
                        ui.end_row();

                        ui.label("音频输入");
                        ui.horizontal(|ui| {
                            let devices = self.audio_input_devices.clone();
                            let selected_text = if self.settings_audio_input.is_empty() {
                                "系统声音".to_string()
                            } else {
                                self.settings_audio_input.clone()
                            };
                            egui::ComboBox::from_id_salt("restdesk-settings-audio-input")
                                .selected_text(selected_text)
                                .width(200.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.settings_audio_input,
                                        String::new(),
                                        "系统声音",
                                    );
                                    for name in &devices {
                                        ui.selectable_value(
                                            &mut self.settings_audio_input,
                                            name.clone(),
                                            name,
                                        );
                                    }
                                });
                            theme::help_icon(
                                ui,
                                "系统声音采集输出设备环回；选择输入设备则采集麦克风。保存后立即重启音频采集，对当前与后续会话生效。",
                            );
                        });
                        ui.end_row();

                        ui.label("传输加密");
                        ui.horizontal(|ui| {
                            ui.radio_value(&mut self.settings_encryption, EncryptionMode::Off, "关闭（明文）");
                            ui.radio_value(&mut self.settings_encryption, EncryptionMode::Preferred, "优先加密（推荐）");
                            ui.radio_value(&mut self.settings_encryption, EncryptionMode::Required, "强制加密");
                        });
                        ui.end_row();

                        ui.label("远程会话默认选项");
                        ui.vertical(|ui| {
                            ui.checkbox(&mut self.settings_privacy_lock, "开启隐私屏时锁定被控端本机键鼠（Ctrl+P 解除）");
                            ui.horizontal(|ui| {
                                ui.label("键盘模式");
                                egui::ComboBox::from_id_salt("restdesk-settings-kb-mode")
                                    .selected_text(self.settings_keyboard_mode.zh_name())
                                    .width(110.0)
                                    .show_ui(ui, |ui| {
                                        for mode in KeyboardMode::ALL {
                                            ui.selectable_value(
                                                &mut self.settings_keyboard_mode,
                                                mode,
                                                mode.zh_name(),
                                            );
                                        }
                                    });
                                theme::help_icon(
                                    ui,
                                    "1:1 传输：按被控端键盘布局映射物理键位；翻译模式：主控端直接发送 Unicode 字符；传统模式：发送虚拟键码。",
                                );
                            });
                            ui.checkbox(&mut self.settings_keep_awake_outgoing, "传出会话期间保持屏幕常亮");
                            ui.checkbox(&mut self.settings_keep_awake_incoming, "传入会话期间保持屏幕常亮");
                            if self.conn_mode != ConnectionMode::IncomingOnly {
                                ui.horizontal(|ui| {
                                    ui.checkbox(
                                        &mut self.settings_enable_open_new_connections_in_tabs,
                                        "在新标签页中打开新连接",
                                    );
                                    theme::help_icon(
                                        ui,
                                        "参照 RustDesk：开启时新的桌面远程连接在主窗口标签页中打开；关闭时每个新的桌面远程连接在独立窗口中打开，文件传输、查看摄像头、终端和端口转发始终使用标签页。",
                                    );
                                });
                            }
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_remove_wallpaper_incoming,
                                    "传入会话时移除桌面壁纸",
                                );
                                theme::help_icon(
                                    ui,
                                    "参照 RustDesk：桌面远控会话建立后将被控端壁纸暂时清空为纯色，减少传输画面变化；会话结束后自动恢复原壁纸。仅对之后打开的会话生效。",
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_auto_disconnect,
                                    "自动关闭不活跃的会话",
                                );
                                theme::help_icon(
                                    ui,
                                    "参照 RustDesk：远程桌面会话在设定时间内没有键鼠输入、聊天或会话操作时自动断开。",
                                );
                            });
                            if self.settings_auto_disconnect {
                                ui.horizontal(|ui| {
                                    ui.label("超时（分钟）");
                                    ui.add(
                                        egui::DragValue::new(&mut self.settings_auto_disconnect_timeout)
                                            .range(1..=10080)
                                            .speed(1),
                                    );
                                    theme::help_icon(ui, "默认 10 分钟；键鼠输入、聊天、切换显示等操作会重新计时。");
                                });
                            }
                            if self.service_installed {
                                ui.horizontal(|ui| {
                                    ui.checkbox(
                                        &mut self.settings_only_allow_conn_window_open,
                                        "仅当主窗口打开时允许连接",
                                    );
                                    theme::help_icon(
                                        ui,
                                        "参照 RustDesk：仅在后台服务模式下生效；主界面未运行时拒绝传入连接。",
                                    );
                                });
                            }
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_sync_clipboard_between_sessions,
                                    "会话间同步剪贴板",
                                );
                                theme::help_icon(
                                    ui,
                                    "在一个远程会话中复制的文本或图片也会发送到其他已连接会话的剪贴板。",
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_terminal_clipboard_write,
                                    "允许终端应用复制到剪贴板",
                                );
                                theme::help_icon(
                                    ui,
                                    "终端中的应用通过 OSC 52 请求复制文本时写入本机剪贴板；未配置时首次请求会弹出启用/拒绝提示。",
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_collapse_toolbar,
                                    "默认折叠工具栏",
                                );
                                theme::help_icon(
                                    ui,
                                    "参照 RustDesk：远程会话工具栏启动时只显示拖动与展开把手；未固定时指针在远程画面上停留 5 秒也会自动折叠。",
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label("默认显示样式");
                                egui::ComboBox::from_id_salt("restdesk-settings-view-style")
                                    .selected_text(self.settings_view_style.name())
                                    .width(110.0)
                                    .show_ui(ui, |ui| {
                                        for style in
                                            crate::config::RemoteViewStyle::DEFAULT_OPTIONS
                                        {
                                            ui.selectable_value(
                                                &mut self.settings_view_style,
                                                style,
                                                style.name(),
                                            );
                                        }
                                    });
                                theme::help_icon(
                                    ui,
                                    "自适应按比例缩放整幅画面并居中显示；原始比例让远端一个像素对应本机一个物理像素，超出画布时按滚动方式查看。对之后打开的会话生效。",
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label("默认滚动方式");
                                egui::ComboBox::from_id_salt("restdesk-settings-scroll-style")
                                    .selected_text(self.settings_scroll_style.name())
                                    .width(110.0)
                                    .show_ui(ui, |ui| {
                                        for style in crate::config::RemoteScrollStyle::ALL {
                                            ui.selectable_value(
                                                &mut self.settings_scroll_style,
                                                style,
                                                style.name(),
                                            );
                                        }
                                    });
                                theme::help_icon(
                                    ui,
                                    "仅原始比例画面超出画布时生效：自动模式居中裁切；滚动条模式显示并拖动滚动条；边缘滚动模式在鼠标靠近画布边缘时自动滚动。",
                                );
                            });
                            if self.settings_scroll_style
                                == crate::config::RemoteScrollStyle::Edge
                            {
                                ui.horizontal(|ui| {
                                    ui.label("边缘厚度");
                                    ui.add(
                                        egui::Slider::new(
                                            &mut self.settings_edge_scroll_edge_thickness,
                                            crate::config::EDGE_SCROLL_THICKNESS_MIN
                                                ..=crate::config::EDGE_SCROLL_THICKNESS_MAX,
                                        )
                                        .suffix(" px"),
                                    );
                                });
                            }
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_allow_multi_edge_toolbar_dock,
                                    "允许工具栏停靠到任意边缘",
                                );
                                theme::help_icon(
                                    ui,
                                    "参照 RustDesk：开启后可把远程工具栏拖到上、右、下、左任意边缘并沿边停放；关闭时仅可在顶部水平拖动。",
                                );
                            });
                            ui.horizontal(|ui| {
                                let main_resp = ui.checkbox(
                                    &mut self.settings_allow_monitor_switch_main_toolbar,
                                    "在主工具栏显示显示器切换按钮",
                                );
                                if main_resp.changed()
                                    && !self.settings_allow_monitor_switch_main_toolbar
                                {
                                    self.settings_allow_monitor_switch_min_toolbar = false;
                                }
                                theme::help_icon(
                                    ui,
                                    "参照 RustDesk：被控端有多个显示器时，在主工具栏显示循环切换显示器的按钮。",
                                );
                            });
                            if self.settings_allow_monitor_switch_main_toolbar {
                                ui.horizontal(|ui| {
                                    ui.add_space(22.0);
                                    ui.checkbox(
                                        &mut self.settings_allow_monitor_switch_min_toolbar,
                                        "在折叠工具栏中显示",
                                    );
                                    theme::help_icon(
                                        ui,
                                        "参照 RustDesk：工具栏折叠为最小把手时保留显示器循环切换按钮。",
                                    );
                                });
                            }
                        });
                        ui.end_row();
                    });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(theme::primary_button("保存并应用")).clicked() {
                        self.apply_settings();
                    }
                    if let Some((msg, is_err)) = &self.settings_message {
                        ui.label(
                            RichText::new(msg.clone()).color(if *is_err {
                                colors::DANGER
                            } else {
                                colors::SUCCESS
                            }),
                        );
                    }
                });
            });

            // ---- 键盘快捷键（参照 RustDesk：启用/透传在主设置页，绑定列表在独立页） ----
            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("键盘快捷键").strong().size(15.0));
                ui.add_space(6.0);
                let mut enabled = self.cfg.keyboard_shortcuts.enabled;
                if ui
                    .checkbox(&mut enabled, "启用远程会话键盘快捷键")
                    .changed()
                {
                    self.cfg.keyboard_shortcuts.set_enabled(enabled);
                    self.persist_shortcuts();
                }
                if self.cfg.keyboard_shortcuts.enabled {
                    let mut pass_through = self.cfg.keyboard_shortcuts.pass_through;
                    ui.horizontal(|ui| {
                        let changed = ui.checkbox(&mut pass_through, "透传给被控端").changed();
                        theme::help_icon(
                            ui,
                            "开启后所有按键直接发送到被控端，暂停全部快捷键；适用于绑定组合键与被控端操作冲突时。",
                        );
                        if changed {
                            self.cfg.keyboard_shortcuts.set_pass_through(pass_through);
                            self.persist_shortcuts();
                        }
                    });
                    ui.add_space(4.0);
                    if ui.button("配置快捷键…").clicked() {
                        self.shortcuts_page = true;
                    }
                }
            });

            // ---- 录制（参照 RustDesk 的自动录制传入/传出会话） ----
            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("录制").strong().size(15.0));
                    theme::help_icon(
                        ui,
                        "传入会话由被控端录制到其本机录像目录；传出会话在连接成功后录制到本机，受被控端“会话录制”权限约束。点击目录路径可打开，选择新目录后立即保存生效。",
                    );
                });
                ui.add_space(6.0);
                ui.checkbox(&mut self.settings_auto_record_incoming, "自动录制传入会话");
                ui.checkbox(&mut self.settings_auto_record_outgoing, "自动录制传出会话");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.settings_share_rdp, "启用 RDP 会话共享");
                    theme::help_icon(
                        ui,
                        "参照 RustDesk：Windows 后台服务模式且本机存在多个登录会话（控制台与远程桌面）时，主控端连接后可选择要共享的会话。",
                    );
                });
                ui.add_space(4.0);

                // 服务模式下传入录像落在可配置的服务目录；用户目录用于传出会话录制
                let user_dir =
                    crate::config::effective_recording_dir(&self.settings_recording_dir);
                let user_dir_exists = user_dir.is_dir();
                let user_dir_text = user_dir.display().to_string();
                let service_dir = self.service_installed.then(|| {
                    crate::config::effective_service_recording_dir(
                        &self.settings_service_recording_dir,
                    )
                });
                if let Some(svc_dir) = &service_dir {
                    let svc_exists = svc_dir.is_dir();
                    let svc_text = svc_dir.display().to_string();
                    ui.horizontal(|ui| {
                        ui.label("传入：");
                        if svc_exists {
                            if ui.link(&svc_text).clicked() {
                                if let Err(e) = system_integration::open_folder(svc_dir) {
                                    self.settings_message = Some((e, true));
                                }
                            }
                        } else {
                            ui.weak(&svc_text);
                        }
                        if ui.button("更改").clicked() {
                            let picked = crate::infra::file_dialog::pick_directory(
                                "选择服务录像保存目录",
                                svc_exists.then_some(svc_dir.as_path()),
                            );
                            if let Some(dir) = picked {
                                self.set_service_recording_dir_now(
                                    dir.to_string_lossy().to_string(),
                                );
                            }
                        }
                    });
                }
                ui.horizontal(|ui| {
                    ui.label(if service_dir.is_some() {
                        "传出："
                    } else {
                        "目录："
                    });
                    if user_dir_exists {
                        if ui.link(&user_dir_text).clicked() {
                            if let Err(e) = system_integration::open_folder(&user_dir) {
                                self.settings_message = Some((e, true));
                            }
                        }
                    } else {
                        ui.weak(&user_dir_text);
                    }
                    if ui.button("更改").clicked() {
                        let picked = crate::infra::file_dialog::pick_directory(
                            "选择录像保存目录",
                            user_dir_exists.then_some(user_dir.as_path()),
                        );
                        if let Some(dir) = picked {
                            self.set_recording_dir_now(dir.to_string_lossy().to_string());
                        }
                    }
                });
            });

            // ---- 自动更新（参照 RustDesk 的自动更新） ----
            ui.add_space(14.0);
            let current_version = env!("CARGO_PKG_VERSION").to_string();
            let update_available_label = self
                .available_update
                .as_ref()
                .map(|i| format!("发现新版本 {}", i.tag))
                .unwrap_or_default();
            let has_update = self.available_update.is_some();
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("更新").strong().size(15.0));
                    theme::help_icon(
                        ui,
                        "从 GitHub Releases 检查最新版本，验证签名与 SHA256 后替换当前程序并重新启动。",
                    );
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(format!("当前版本 v{current_version}"));
                    ui.checkbox(&mut self.settings_auto_update, "启动时自动检查更新");
                    if ui
                        .add_enabled(!self.update_busy, egui::Button::new("检查更新"))
                        .clicked()
                    {
                        self.start_update_check();
                    }
                    if ui
                        .add_enabled(
                            !self.update_busy && has_update,
                            egui::Button::new("下载并安装"),
                        )
                        .clicked()
                    {
                        self.start_update_download();
                    }
                    if has_update {
                        ui.label(RichText::new(update_available_label).color(colors::PRIMARY));
                    }
                });
                if let Some((msg, ok)) = &self.update_status {
                    ui.label(
                        RichText::new(msg.clone()).color(if *ok {
                            colors::SUCCESS
                        } else {
                            colors::DANGER
                        }),
                    );
                }
            });

            // ---- 安全与访问控制（参照 RustDesk 的密码验证/审批/IP 黑白名单/权限） ----
            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("安全与访问控制").strong().size(15.0));
                    theme::help_icon(
                        ui,
                        "一次性密码在成功建立会话后自动轮换；永久密码以本机密钥加密保存。IP 规则支持 IPv4/IPv6 单地址、CIDR 网段与 IPv4 通配符（如 192.168.1.*），黑名单优先于白名单。",
                    );
                });
                ui.add_space(6.0);
                let mut remove_trusted: Option<usize> = None;
                egui::Grid::new("restdesk-security-grid")
                    .num_columns(2)
                    .spacing([18.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("一次性密码长度");
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                for len in [6u8, 8, 10] {
                                    ui.radio_value(
                                        &mut self.settings_one_time_len,
                                        len,
                                        format!("{len} 位"),
                                    );
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_allow_numeric_otp,
                                    "数字一次性密码",
                                );
                                theme::help_icon(
                                    ui,
                                    "参照 RustDesk：勾选后一次性密码仅使用 0-9 数字；默认使用不含易混淆字符 0/1/l/o 的小写字母与数字。",
                                );
                            });
                        });
                        ui.end_row();

                        ui.label("密码验证方式");
                        ui.vertical(|ui| {
                            ui.radio_value(
                                &mut self.settings_verification,
                                VerificationMethod::OneTime,
                                "仅一次性密码",
                            );
                            ui.radio_value(
                                &mut self.settings_verification,
                                VerificationMethod::Permanent,
                                "仅永久密码",
                            );
                            ui.radio_value(
                                &mut self.settings_verification,
                                VerificationMethod::Both,
                                "一次性密码或永久密码均可（推荐）",
                            );
                        });
                        ui.end_row();

                        ui.label("永久密码");
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.settings_fixed_pwd)
                                    .password(true)
                                    .hint_text("留空表示不设置；6-64 个字符")
                                    .desired_width(260.0),
                            );
                        });
                        ui.end_row();

                        ui.label("双重认证 (2FA)");
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut self.settings_totp_enabled, "启用");
                                if ui.button("重新生成密钥").clicked() {
                                    self.settings_totp_secret =
                                        restdesk_protocol::totp::generate_secret();
                                    self.settings_totp_enabled = true;
                                }
                                theme::help_icon(
                                    ui,
                                    "启用后主控端连接需额外输入身份验证器中的 6 位动态验证码（TOTP）。",
                                );
                            });
                            if self.settings_totp_enabled {
                                if self.settings_totp_secret.trim().is_empty() {
                                    self.settings_totp_secret =
                                        restdesk_protocol::totp::generate_secret();
                                }
                                ui.monospace(&self.settings_totp_secret);
                            }
                        });
                        ui.end_row();

                        ui.label("受信任设备");
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.checkbox(
                                    &mut self.settings_enable_trusted_devices,
                                    "启用受信任设备",
                                );
                                theme::help_icon(
                                    ui,
                                    "允许通过双重认证的设备勾选“记住此设备”后跳过后续 2FA；关闭后已有受信任设备会被清除，每次连接都需要输入验证码。",
                                );
                            });
                            if !self.settings_enable_trusted_devices {
                                ui.label(theme::muted("已关闭：每次连接都需要输入动态验证码"));
                            } else if self.cfg.trusted_clients.is_empty() {
                                ui.label(theme::muted("无"));
                            } else {
                                let now = Self::now_secs();
                                for (i, c) in self.cfg.trusted_clients.iter().enumerate() {
                                    let name = if c.name.trim().is_empty() {
                                        c.device_id.as_str()
                                    } else {
                                        c.name.as_str()
                                    };
                                    let rem = c.expires_at.saturating_sub(now);
                                    let days = rem.div_ceil(86400);
                                    ui.horizontal(|ui| {
                                        ui.label(format!("{name}（剩余 {days} 天）"));
                                        if ui.small_button("移除").clicked() {
                                            remove_trusted = Some(i);
                                        }
                                    });
                                }
                            }
                            if self.settings_enable_trusted_devices {
                                theme::help_icon(
                                    ui,
                                    "通过双重认证并勾选“记住此设备”的主控端，30 天内连接无需再次输入验证码。",
                                );
                            }
                        });
                        ui.end_row();

                        ui.label("连接审批方式");
                        ui.vertical(|ui| {
                            ui.radio_value(
                                &mut self.settings_approval,
                                ApprovalMode::Password,
                                "密码验证（验证通过即连接）",
                            );
                            ui.radio_value(
                                &mut self.settings_approval,
                                ApprovalMode::Click,
                                "点击同意（无需密码，本机页确认请求）",
                            );
                            ui.radio_value(
                                &mut self.settings_approval,
                                ApprovalMode::Both,
                                "密码 + 点击同意（两者都通过才连接）",
                            );
                        });
                        ui.end_row();

                        ui.label("新会话默认权限");
                        ui.vertical(|ui| {
                            for kind in PermissionKind::ALL {
                                let mut enabled = self.settings_permissions.get(kind);
                                if ui.checkbox(&mut enabled, kind.zh_name()).changed() {
                                    self.settings_permissions.set(kind, enabled);
                                }
                            }
                        });
                        ui.end_row();

                        ui.label("IP 白名单");
                        ui.vertical(|ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut self.settings_ip_whitelist)
                                    .hint_text("每行一条，留空表示不限制；如 192.168.1.0/24 或 192.168.2.*")
                                    .desired_rows(2)
                                    .desired_width(360.0),
                            );
                        });
                        ui.end_row();

                        ui.label("IP 黑名单");
                        ui.vertical(|ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut self.settings_ip_blacklist)
                                    .hint_text("每行一条，优先于白名单；如 192.168.1.99")
                                    .desired_rows(2)
                                    .desired_width(360.0),
                            );
                        });
                        ui.end_row();

                        ui.label("ID 白名单");
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.settings_id_whitelist)
                                        .hint_text("每行一条，留空表示不限制；支持通配符 * 和 ?，如 123456789 或 192.168.*")
                                        .desired_rows(2)
                                        .desired_width(360.0),
                                );
                                theme::help_icon(
                                    ui,
                                    "只允许白名单里的主控端设备码访问本机。设备码由连接方上报，可减少暴露面，但不能替代密码或双重认证。",
                                );
                            });
                        });
                        ui.end_row();

                        ui.label("设置解锁 PIN");
                        ui.vertical(|ui| {
                            let mut pin_enabled = !self.cfg.unlock_pin.trim().is_empty();
                            if ui
                                .checkbox(&mut pin_enabled, "使用 PIN 码解锁设置")
                                .changed()
                            {
                                self.pin_dialog_input = self.cfg.unlock_pin.clone();
                                self.pin_dialog_confirm = self.cfg.unlock_pin.clone();
                                self.pin_dialog_error = None;
                                self.pin_dialog_open = true;
                            }
                            ui.label(theme::muted(
                                "安装后台服务后生效：进入设置页需先输入 PIN 码；留空保存可关闭。",
                            ));
                        });
                        ui.end_row();
                    });
                if let Some(i) = remove_trusted {
                    if i < self.cfg.trusted_clients.len() {
                        self.cfg.trusted_clients.remove(i);
                        self.cfg.trusted_clients.retain(|c| c.expires_at > Self::now_secs());
                        self.host_set_trusted_clients(self.cfg.trusted_clients.clone());
                        match self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                            Ok(()) => {
                                if self.service_mode()
                                    && let Err(e) = self.host_reload_config()
                                {
                                    self.settings_message = Some((
                                        format!("已移除受信任设备，但后台服务应用失败：{e}"),
                                        true,
                                    ));
                                } else {
                                    self.settings_message =
                                        Some(("已移除受信任设备".to_string(), false))
                                }
                            }
                            Err(e) => {
                                self.settings_message =
                                    Some((format!("保存配置失败: {e}"), true))
                            }
                        }
                    }
                }
                ui.add_space(8.0);
                if ui.add(theme::primary_button("保存并应用安全设置")).clicked() {
                    self.apply_settings();
                }
            });

            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("文件位置").strong().size(15.0));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(theme::muted("配置文件："));
                    ui.monospace(self.cfg_path.display().to_string());
                });
                ui.horizontal(|ui| {
                    ui.label(theme::muted("日志文件："));
                    let log_path = if self.service_mode() {
                        crate::config::service_log_dir().join("service.log")
                    } else {
                        crate::config::log_dir().join("restdesk.log")
                    };
                    ui.monospace(log_path.display().to_string());
                });
                ui.horizontal(|ui| {
                    ui.label(theme::muted("文件接收目录："));
                    ui.monospace(self.host_snapshot.receive_dir.clone());
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("导出诊断包…").clicked()
                        && let Some(path) = crate::infra::file_dialog::pick_save_zip(
                            "RustDeskLocal-diagnostics.zip",
                        )
                    {
                        match crate::infra::diagnostics::export_diagnostics_zip(
                            &path,
                            &self.cfg,
                            &self.cfg_path,
                        ) {
                            Ok(report) => {
                                self.diagnostics_message = Some((
                                    format!("已导出（{} 个文件）", report.file_count),
                                    false,
                                ));
                                self.push_toast("诊断包已导出", false);
                            }
                            Err(e) => {
                                self.diagnostics_message =
                                    Some((format!("导出失败：{e}"), true));
                                self.push_toast("诊断包导出失败", true);
                            }
                        }
                    }
                    theme::help_icon(
                        ui,
                        "收集脱敏后的配置摘要与日志并保存为 ZIP；不包含密码、密钥、设备码、主机名与 IP 地址。",
                    );
                    if let Some((msg, is_err)) = &self.diagnostics_message {
                        ui.label(
                            RichText::new(msg.clone()).color(if *is_err {
                                colors::DANGER
                            } else {
                                colors::SUCCESS
                            }),
                        );
                    }
                });
            });

            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("系统集成与后台运行").strong().size(15.0));
                    theme::help_icon(ui, "托盘右键可显示主界面或退出；修改后点击上方“保存并应用”。");
                });
                ui.add_space(4.0);
                ui.checkbox(&mut self.settings_minimize_tray, "关闭主窗口时最小化到系统托盘");
                ui.horizontal(|ui| {
                    ui.checkbox(
                        &mut self.settings_confirm_closing_tabs,
                        "关闭多个标签前确认",
                    );
                    theme::help_icon(
                        ui,
                        "打开多个远程会话标签时，退出应用前确认是否断开全部设备；关闭单个标签不受影响。",
                    );
                });
                ui.checkbox(&mut self.settings_start_minimized, "启动后隐藏到系统托盘");
                ui.checkbox(&mut self.settings_autostart, "开机自动启动");
            });

            ui.add_space(14.0);
            if self.conn_mode != ConnectionMode::OutgoingOnly {
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("后台服务").strong().size(15.0));
                    let state = self.service_state;
                    let color = match state {
                        ServiceState::Running => colors::SUCCESS,
                        ServiceState::NotInstalled => colors::MUTED,
                        _ => colors::WARN,
                    };
                    ui.label(RichText::new(format!("● {}", state.label())).color(color).size(13.0));
                    theme::help_icon(
                        ui,
                        "以 Windows 服务运行被控端后，可控制锁屏、登录界面与 UAC 安全桌面，并支持 Ctrl+Alt+Del、远程锁定与重启；安装和卸载需要管理员授权。",
                    );
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let busy = self.service_busy;
                    if !self.service_installed {
                        if ui
                            .add_enabled(!busy, theme::primary_button("安装后台服务"))
                            .clicked()
                        {
                            self.start_service_action(true);
                        }
                    } else {
                        if ui
                            .add_enabled(!busy, theme::primary_button("重新安装并启动"))
                            .clicked()
                        {
                            self.start_service_action(true);
                        }
                        if ui.add_enabled(!busy, egui::Button::new("卸载后台服务")).clicked() {
                            self.start_service_action(false);
                        }
                    }
                    if busy {
                        ui.label(theme::muted("正在等待管理员授权…"));
                    }
                });
            });

            ui.add_space(14.0);
            theme::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Windows 防火墙放行").strong().size(15.0));
                    theme::help_icon(
                        ui,
                        "其它电脑无法发现本机或连接超时时，需放行 UDP 21117（发现）与 TCP 21118（控制）；一键放行需要管理员权限。",
                    );
                    if ui.button("以管理员身份重启（UAC 提权）").clicked() {
                        match system_integration::restart_elevated() {
                            Ok(()) => {
                                self.quitting = true;
                                self.skip_close_confirm = true;
                                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            Err(e) => {
                                self.settings_message = Some((format!("提权失败：{e}"), true));
                                self.push_toast("未获得管理员权限", true);
                            }
                        }
                    }
                });
                ui.add_space(4.0);
                egui::CollapsingHeader::new("防火墙规则")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui.button("一键放行（需管理员权限）").clicked() {
                                match system_integration::apply_firewall_rules(
                                    self.cfg.discovery_port,
                                    self.cfg.control_port,
                                ) {
                                    Ok(()) => {
                                        self.settings_message = Some((
                                            "已添加 Windows 防火墙入站放行规则".to_string(),
                                            false,
                                        ));
                                        self.push_toast("防火墙规则已添加", false);
                                    }
                                    Err(e) => {
                                        self.settings_message =
                                            Some((format!("一键放行失败：{e}"), true));
                                        self.push_toast(
                                            "防火墙放行失败（请以管理员身份运行 RustDeskLocal）",
                                            true,
                                        );
                                    }
                                }
                            }
                        });
                        ui.add_space(4.0);
                        for cmd in firewall_commands(self.cfg.discovery_port, self.cfg.control_port) {
                            ui.horizontal(|ui| {
                                ui.add(egui::Label::new(RichText::new(&cmd).monospace().size(12.0)));
                                if ui.small_button("复制").clicked() {
                                    self.copy_text(&cmd, "命令已复制到剪贴板");
                                }
                            });
                        }
                    });
            });
            } else {
                theme::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new("仅主控模式").strong().size(15.0));
                    ui.label(theme::muted(
                        "此版本不接受其他设备连接本机，已禁用后台服务与入站防火墙放行设置。",
                    ));
                });
            }
        });
        self.ui_pin_dialog(ui.ctx());
    }

    /// 设置页 PIN 码锁定界面：输入正确 PIN 后本次运行期间解锁。
    fn ui_settings_pin_gate(&mut self, ui: &mut egui::Ui) {
        ui.heading("设置");
        ui.add_space(8.0);
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("解锁安全设置").strong().size(15.0));
            ui.add_space(4.0);
            ui.label(theme::muted(
                "已设置解锁 PIN。输入 PIN 码后可修改设置，本次运行期间有效。",
            ));
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut self.settings_unlock_pin_input)
                        .password(true)
                        .hint_text("PIN 码")
                        .desired_width(180.0),
                );
                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let clicked = ui.button("解锁").clicked();
                if clicked || enter {
                    if self.settings_unlock_pin_input.trim() == self.cfg.unlock_pin.trim() {
                        self.settings_unlocked = true;
                        self.settings_unlock_pin_input.clear();
                        self.settings_unlock_pin_error = None;
                    } else {
                        self.settings_unlock_pin_error = Some("PIN 码错误".to_string());
                    }
                }
            });
            if let Some(err) = &self.settings_unlock_pin_error {
                ui.add_space(4.0);
                ui.label(RichText::new(err).color(colors::DANGER));
            }
        });
    }

    /// 绘制设置/清除解锁 PIN 的对话框（参照 RustDesk `changeUnlockPinDialog`）。
    fn ui_pin_dialog(&mut self, ctx: &egui::Context) {
        if !self.pin_dialog_open {
            return;
        }
        let mut submit = false;
        let mut cancel = false;
        egui::Window::new("设置 PIN 码")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label("设置解锁设置页的 PIN 码，至少 4 个字符；留空保存可关闭。");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("PIN 码");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.pin_dialog_input)
                            .password(true)
                            .desired_width(220.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("确认 PIN 码");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.pin_dialog_confirm)
                            .password(true)
                            .desired_width(196.0),
                    );
                });
                if let Some(err) = &self.pin_dialog_error {
                    ui.add_space(4.0);
                    ui.label(RichText::new(err).color(colors::DANGER));
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                    if ui.add(theme::primary_button("确定")).clicked() {
                        submit = true;
                    }
                });
            });
        if cancel {
            self.pin_dialog_open = false;
            self.pin_dialog_error = None;
        } else if submit {
            self.submit_pin_dialog();
        }
    }

    fn submit_pin_dialog(&mut self) {
        let pin = self.pin_dialog_input.trim().to_string();
        let confirm = self.pin_dialog_confirm.trim().to_string();
        if pin != confirm {
            self.pin_dialog_error = Some("两次输入的 PIN 码不一致".to_string());
            return;
        }
        let valid = match normalize_unlock_pin(&pin) {
            Ok(v) => v,
            Err(e) => {
                self.pin_dialog_error = Some(e);
                return;
            }
        };
        let previous = self.cfg.unlock_pin.clone();
        self.cfg.unlock_pin = valid;
        if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
            self.cfg.unlock_pin = previous;
            self.pin_dialog_error = Some(format!("保存 PIN 失败：{e}"));
            return;
        }
        self.settings_unlocked = true;
        self.settings_unlock_pin_input.clear();
        self.settings_unlock_pin_error = None;
        self.pin_dialog_open = false;
        self.pin_dialog_error = None;
        self.settings_message = Some((
            if self.cfg.unlock_pin.is_empty() {
                "已关闭解锁 PIN".to_string()
            } else {
                "已设置解锁 PIN（安装后台服务后生效）".to_string()
            },
            false,
        ));
    }
}
