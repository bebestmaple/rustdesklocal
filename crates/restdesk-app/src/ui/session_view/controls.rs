use super::*;

impl SessionView {
    /// 直接向被控端发送一个输入事件（不受只读模式限制，仅用于释放按键等收尾操作）。
    pub(super) fn send_raw(&self, event: InputEvent) {
        if let Err(e) = self.session.send_input(&event) {
            log::debug!("发送输入事件失败: {e}");
        }
    }

    /// 向被控端发送一个输入事件（只读模式下丢弃；发送失败只记录调试日志）。
    pub(super) fn send(&self, event: InputEvent) {
        if self.read_only {
            return;
        }
        self.send_raw(event);
    }

    /// 切换“交换鼠标左右键”；切换前先按旧映射释放已按下的鼠标键，避免远端卡键。
    pub(super) fn set_swap_left_right_mouse(&mut self, enabled: bool) {
        if self.swap_left_right_mouse == enabled {
            return;
        }
        self.release_all();
        self.swap_left_right_mouse = enabled;
        self.set_notice(if enabled {
            "已交换鼠标左右键"
        } else {
            "已恢复鼠标左右键"
        });
    }

    /// 切换“鼠标滚轮反向”（参照 RustDesk `reverse mouse wheel`）。
    pub(super) fn set_reverse_mouse_wheel(&mut self, enabled: bool) {
        if self.reverse_mouse_wheel == enabled {
            return;
        }
        self.reverse_mouse_wheel = enabled;
        self.set_notice(if enabled {
            "已开启鼠标滚轮反向"
        } else {
            "已恢复鼠标滚轮方向"
        });
    }

    /// 打开文字聊天窗口并清除未读计数。
    pub(super) fn open_chat(&mut self) {
        self.chat_open = true;
        self.chat_unread = 0;
    }

    /// 发送聊天输入框中的消息并记录到本地聊天记录。
    pub(super) fn send_chat_message(&mut self) {
        let text = self.chat_input.clone();
        match self.session.send_chat(&text) {
            Ok(()) => {
                let clean = restdesk_protocol::ChatMsg::sanitize(&text).unwrap_or(text);
                self.chat_log.push(ChatLine {
                    mine: true,
                    text: clean,
                });
                if self.chat_log.len() > 500 {
                    self.chat_log.drain(..self.chat_log.len() - 500);
                }
                self.chat_input.clear();
            }
            Err(e) => self.set_notice(format!("发送聊天消息失败：{e}")),
        }
    }

    /// 绘制文字聊天窗口（参照 RustDesk 会话内文字聊天）。
    pub(super) fn show_chat_window(&mut self, ctx: &egui::Context) {
        if !self.chat_open {
            return;
        }
        let mut open = true;
        let mut send = false;
        egui::Window::new("文字聊天")
            .open(&mut open)
            .default_size([440.0, 420.0])
            .min_size([320.0, 280.0])
            .resizable(true)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .max_height(310.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.chat_log.is_empty() {
                            ui.label(theme::muted("暂无消息"));
                        }
                        for line in &self.chat_log {
                            let (who, color) = if line.mine {
                                ("我", colors::PRIMARY)
                            } else {
                                ("对方", colors::SUCCESS)
                            };
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(format!("{who}：")).strong().color(color));
                                ui.label(&line.text);
                            });
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.chat_input)
                            .hint_text("输入消息，Enter 发送")
                            .desired_width((ui.available_width() - 70.0).max(160.0)),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.add(theme::primary_button("发送")).clicked() || enter {
                        send = true;
                    }
                });
            });
        if !open {
            self.chat_open = false;
        }
        if send {
            self.send_chat_message();
        }
    }

    /// 根据输入添加一条本地端口转发（本地端口与被控端目标均可编辑，参照 RustDesk 端口转发页面）。
    pub(super) fn start_port_forward(&mut self) {
        let port_text = self.port_forward_local_port.trim();
        let local_port = match port_text.parse::<u16>() {
            Ok(p) if p >= 1 => p,
            _ => {
                self.port_forward_error = Some("本地端口必须是 1-65535 之间的整数".to_string());
                return;
            }
        };
        let remote_host = self.port_forward_remote_host.trim().to_string();
        let remote_port = match self.port_forward_remote_port.trim().parse::<u32>() {
            Ok(p) if (1..=65_535).contains(&p) => p as u16,
            _ => {
                self.port_forward_error = Some("远端端口必须是 1-65535 之间的整数".to_string());
                return;
            }
        };
        let (remote_host, remote_port) = match restdesk_protocol::port_forward::normalize_target(
            &remote_host,
            u32::from(remote_port),
        ) {
            Ok((host, port, _)) => (host, port as u16),
            Err(e) => {
                self.port_forward_error = Some(e);
                return;
            }
        };
        if self
            .port_forward_entries
            .iter()
            .any(|entry| entry.rule.local_port == local_port)
        {
            self.port_forward_error = Some(format!("本地端口 {local_port} 已存在转发映射"));
            return;
        }
        self.port_forward_local_port.clear();
        self.start_port_forward_rule(
            PortForwardRule {
                local_port,
                remote_host,
                remote_port,
            },
            true,
        );
    }

    /// 启动或登记一条端口转发规则：目标与主会话登录目标一致时复用主会话，否则建立独立登录会话。
    pub(super) fn start_port_forward_rule(&mut self, rule: PortForwardRule, mark_dirty: bool) {
        if self
            .port_forward_entries
            .iter()
            .any(|entry| entry.rule.local_port == rule.local_port)
        {
            self.port_forward_error = Some(format!("本地端口 {} 已存在转发映射", rule.local_port));
            return;
        }
        let target = rule.target();
        if target.is_empty() {
            self.port_forward_error = Some("远端端口无效".to_string());
            return;
        }
        if mark_dirty {
            self.port_forward_rules_dirty = true;
        }
        if target == self.port_forward_target {
            // 与本次登录目标一致，直接复用主会话隧道
            match PortForwardBinding::start(
                self.session.port_forward(),
                rule.local_port,
                target.clone(),
            ) {
                Ok(binding) => {
                    self.set_notice(format!(
                        "端口转发已启动：127.0.0.1:{} → {target}",
                        binding.local_port()
                    ));
                    self.port_forward_entries.push(PortForwardEntry {
                        rule,
                        binding: Some(binding),
                        session: None,
                        rx: None,
                        error: None,
                    });
                }
                Err(e) => {
                    self.port_forward_error = Some(e.clone());
                    self.port_forward_entries.push(PortForwardEntry {
                        rule,
                        binding: None,
                        session: None,
                        rx: None,
                        error: Some(e),
                    });
                }
            }
            return;
        }
        // 不同远端目标：参照 RustDesk 每条映射各自建立独立登录会话与监听
        let Some(template) = self.port_forward_auth.clone() else {
            let msg = "需要重新连接并输入访问密码后才能创建其它远端目标的映射".to_string();
            self.port_forward_error = Some(msg.clone());
            self.port_forward_entries.push(PortForwardEntry {
                rule,
                binding: None,
                session: None,
                rx: None,
                error: Some(msg),
            });
            return;
        };
        let opts = match template.connect_options(&rule) {
            Ok(opts) => opts,
            Err(e) => {
                self.port_forward_error = Some(e.clone());
                self.port_forward_entries.push(PortForwardEntry {
                    rule,
                    binding: None,
                    session: None,
                    rx: None,
                    error: Some(e),
                });
                return;
            }
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let local_port = rule.local_port;
        let target_for_log = target.clone();
        let spawned = std::thread::Builder::new()
            .name("restdesk-app-pf-login".to_string())
            .spawn(move || {
                let result = ClientSession::connect(opts);
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                self.port_forward_error = None;
                self.set_notice(format!(
                    "正在连接被控端以建立独立端口转发登录：本地 {local_port} → {target_for_log}"
                ));
                self.port_forward_entries.push(PortForwardEntry {
                    rule,
                    binding: None,
                    session: None,
                    rx: Some(rx),
                    error: None,
                });
            }
            Err(e) => {
                let msg = format!("无法创建端口转发连接线程：{e}");
                self.port_forward_error = Some(msg.clone());
                self.port_forward_entries.push(PortForwardEntry {
                    rule,
                    binding: None,
                    session: None,
                    rx: None,
                    error: Some(msg),
                });
            }
        }
    }

    /// 轮询尚未完成的独立端口转发登录，成功后在对应本地端口启动监听。
    pub(super) fn poll_port_forward_pending(&mut self) {
        let mut completed = Vec::new();
        let mut disconnected = Vec::new();
        for (idx, entry) in self.port_forward_entries.iter_mut().enumerate() {
            let Some(rx) = &entry.rx else {
                continue;
            };
            match rx.try_recv() {
                Ok(result) => completed.push((idx, result)),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => disconnected.push(idx),
            }
        }
        for idx in disconnected {
            if let Some(entry) = self.port_forward_entries.get_mut(idx) {
                entry.rx = None;
                entry.error = Some("端口转发登录线程异常退出".to_string());
            }
        }
        for (idx, result) in completed {
            let Some(entry) = self.port_forward_entries.get_mut(idx) else {
                continue;
            };
            entry.rx = None;
            let rule = entry.rule.clone();
            let target = rule.target();
            match result {
                Ok(session) => {
                    match PortForwardBinding::start(
                        session.port_forward(),
                        rule.local_port,
                        target.clone(),
                    ) {
                        Ok(binding) => {
                            let port = binding.local_port();
                            entry.binding = Some(binding);
                            entry.session = Some(session);
                            entry.error = None;
                            self.set_notice(format!("端口转发已启动：127.0.0.1:{port} → {target}"));
                        }
                        Err(e) => {
                            entry.error = Some(e);
                        }
                    }
                }
                Err(e) => {
                    let msg = format!("独立端口转发登录失败：{}", e.zh_message());
                    log::warn!("{msg}");
                    entry.error = Some(msg);
                }
            }
        }
    }

    /// 停止并移除指定序号的本地端口转发，同时从持久化配置中移除对应规则。
    pub(super) fn stop_port_forward(&mut self, idx: usize) {
        if idx < self.port_forward_entries.len() {
            let mut entry = self.port_forward_entries.remove(idx);
            if let Some(mut binding) = entry.binding.take() {
                binding.stop();
            }
            self.port_forward_rules_dirty = true;
        }
    }

    /// 会话窗口是否持久化了端口转发映射（RDP 不写普通端口转发规则）。
    pub fn take_port_forward_rules_update(&mut self) -> Option<(String, Vec<PortForwardRule>)> {
        if !self.port_forward_rules_dirty {
            return None;
        }
        self.port_forward_rules_dirty = false;
        let rules = self
            .port_forward_entries
            .iter()
            .map(|entry| entry.rule.clone())
            .collect();
        Some((self.port_forward_peer_id.clone(), rules))
    }

    /// 启动 RDP 转发：在临时回环端口上监听并映射到登录时绑定的被控端 RDP 目标，
    /// 随后用本机 mstsc 连接该端口（参照 RustDesk `listen(port=0)` + `run_rdp`）。
    pub fn start_rdp(&mut self, username: String, password: String) {
        self.rdp_username = username;
        self.rdp_password = password;
        let target = self.port_forward_target.trim().to_string();
        if target.is_empty() {
            self.port_forward_error = Some("缺少 RDP 转发目标".to_string());
            return;
        }
        match PortForwardBinding::start(self.session.port_forward(), 0, target) {
            Ok(binding) => {
                let port = binding.local_port();
                self.rdp_binding = Some(binding);
                self.port_forward_error = None;
                self.launch_rdp(port);
            }
            Err(e) => {
                self.port_forward_error = Some(format!("启动 RDP 转发失败：{e}"));
            }
        }
    }

    /// 在已有临时端口上再次启动 mstsc（对应 RustDesk RDP 页面的 `New RDP`）。
    pub(super) fn new_rdp_window(&mut self) {
        let Some(port) = self
            .rdp_binding
            .as_ref()
            .map(PortForwardBinding::local_port)
        else {
            self.port_forward_error = Some("RDP 转发尚未建立".to_string());
            return;
        };
        self.launch_rdp(port);
    }

    fn launch_rdp(&mut self, port: u16) {
        self.port_forward_error = None;
        let display_name =
            crate::session::rdp::rdp_display_name(&self.info.device_id, &self.info.hostname);
        match crate::session::rdp::launch_rdp_client(
            port,
            &display_name,
            &self.rdp_username,
            &self.rdp_password,
        ) {
            Ok(()) => {
                self.set_notice(format!("已启动 RDP：localhost:{port}"));
            }
            Err(e) => {
                self.port_forward_error = Some(e.clone());
                self.set_notice(e);
            }
        }
    }

    /// 向被控端请求切换显示器。
    pub(super) fn request_display(&mut self, index: u32) {
        if index == self.current_display {
            return;
        }
        match self.session.send_display(index) {
            Ok(()) => self.set_notice(if self.view_camera {
                "正在切换摄像头…"
            } else {
                "正在切换显示器…"
            }),
            Err(e) => {
                log::warn!("切换采集源失败: {e}");
                self.set_notice(if self.view_camera {
                    format!("切换摄像头失败：{e}")
                } else {
                    format!("切换显示器失败：{e}")
                });
            }
        }
    }

    /// 把当前画质参数发送给被控端。
    pub(super) fn apply_quality(&mut self) {
        self.fps = self.fps.clamp(1, 60);
        self.quality = self.quality.clamp(10, 95);
        self.scale = if self.scale == 0 {
            100
        } else {
            self.scale.clamp(25, 100)
        };
        self.preset = preset_index(self.fps, self.quality, self.scale);
        match self
            .session
            .send_quality(self.fps, self.quality, self.scale)
        {
            Ok(()) => self.set_notice(format!(
                "画质已调整：{} fps · 质量 {} · 缩放 {}%",
                self.fps, self.quality, self.scale
            )),
            Err(e) => {
                log::warn!("调整画质失败: {e}");
                self.set_notice(format!("调整画质失败：{e}"));
            }
        }
    }

    /// 会话内切换视频编解码器偏好（参照 RustDesk 的 `codec-preference` 会话内调整）。
    ///
    /// 立即向被控端发送新的候选编码顺序并更新界面偏好；成功后返回给主应用持久化配置。
    pub(super) fn set_video_codec_preference(
        &mut self,
        preference: VideoCodecPreference,
    ) -> SessionAction {
        if !self.video_codec_switchable || preference == self.video_codec_preference {
            return SessionAction::None;
        }
        match self.session.send_video_codec_preference(preference) {
            Ok(()) => {
                self.video_codec_preference = preference;
                self.set_notice(format!("正在切换视频编码：{}…", preference.name()));
                SessionAction::VideoCodecPreference(preference)
            }
            Err(e) => {
                log::warn!("切换视频编码失败: {e}");
                self.set_notice(format!("切换视频编码失败：{e}"));
                SessionAction::None
            }
        }
    }

    /// 会话内热切换硬件 H.264/H.265 编解码开关（对应 RustDesk 的 `enable-hwcodec`）。
    ///
    /// 关闭后立即改用软件 AV1/VP9/VP8；重新开启后按当前偏好在 H.264/H.265 可用时优先硬件编码。
    pub(super) fn set_hardware_codec_enabled(&mut self, enabled: bool) -> SessionAction {
        if !self.video_codec_switchable || enabled == self.hardware_codec_enabled {
            return SessionAction::None;
        }
        match self
            .session
            .send_video_codec_options(self.video_codec_preference, enabled)
        {
            Ok(()) => {
                self.hardware_codec_enabled = enabled;
                self.set_notice(if enabled {
                    "正在切换为硬件编解码…".to_string()
                } else {
                    "正在切换为软件编解码…".to_string()
                });
                SessionAction::HardwareCodec(enabled)
            }
            Err(e) => {
                log::warn!("切换硬件编解码开关失败: {e}");
                self.set_notice(format!("切换硬件编解码失败：{e}"));
                SessionAction::None
            }
        }
    }

    /// 会话内切换 4:4:4 真彩色（参照 RustDesk 的 `i444` 选项与 `update_supported_decodings`）。
    pub(super) fn set_i444_enabled(&mut self, enabled: bool) -> SessionAction {
        if !self.video_codec_switchable || enabled == self.prefer_i444 {
            return SessionAction::None;
        }
        match self.session.send_i444(enabled) {
            Ok(()) => {
                self.prefer_i444 = enabled;
                self.set_notice(if enabled {
                    "正在切换为 4:4:4 真彩色…".to_string()
                } else {
                    "正在切换为 4:2:0 色彩…".to_string()
                });
                SessionAction::I444(enabled)
            }
            Err(e) => {
                log::warn!("切换 4:4:4 真彩色失败: {e}");
                self.set_notice(format!("切换 4:4:4 真彩色失败：{e}"));
                SessionAction::None
            }
        }
    }

    /// 应用指定画质预设并通知被控端。
    pub(super) fn set_quality_preset(&mut self, index: usize) {
        let Some(&(_, f, q, s)) = QUALITY_PRESETS.get(index) else {
            return;
        };
        self.fps = f;
        self.quality = q;
        self.scale = s;
        self.preset = index;
        self.apply_quality();
    }

    /// 切换只读模式：释放远端可能残留的按键状态，并同步锁定选项（与 RustDesk 一致，
    /// 只读模式下不向被控端发送“会话结束后锁定”）。
    pub(super) fn set_read_only(&mut self, read_only: bool) {
        if self.read_only == read_only {
            return;
        }
        self.read_only = read_only;
        if read_only {
            // 只读模式不可使用剪贴板文件复制粘贴，清掉已收到的远端剪贴板文件列表
            self.remote_clipboard = None;
        }
        self.release_all();
        self.last_mouse.clear();
        self.sync_lock_after_session_end();
        self.set_notice(if read_only {
            "已进入只读模式：仅观看，不发送键鼠输入"
        } else {
            "已退出只读模式：可正常控制被控端"
        });
    }

    /// 切换“显示我的光标”：通知被控端本机屏幕显示/清除主控端光标白板覆盖层。
    ///
    /// 参照 RustDesk `show-my-cursor`：该选项与键鼠输入互不排斥，不强制只读。
    pub(super) fn set_show_my_cursor(&mut self, enabled: bool) {
        if self.show_my_cursor == enabled {
            return;
        }
        self.show_my_cursor = enabled;
        if let Err(e) = self.session.send_show_my_cursor(enabled) {
            self.set_notice(format!("切换显示我的光标失败：{e}"));
            return;
        }
        self.set_notice(if enabled {
            "已开启显示我的光标：被控端本机屏幕将显示你的光标和名称"
        } else {
            "已关闭显示我的光标"
        });
    }

    /// 切换“缩放光标”（参照 RustDesk `zoom-cursor`）：开启后远端光标随画面缩放，
    /// 关闭时保持本机大小。
    pub(super) fn set_zoom_cursor(&mut self, enabled: bool) {
        if self.zoom_cursor == enabled {
            return;
        }
        self.zoom_cursor = enabled;
        self.set_notice(if enabled {
            "已开启缩放光标：光标随远程画面缩放"
        } else {
            "已关闭缩放光标：光标保持本机大小"
        });
    }

    /// 是否显示并允许切换“跟随远端光标/远端窗口焦点”（参照 RustDesk `toolbarCursor` 条件：
    /// 多显示器、当前不是“全部显示器”、非独立显示器多窗口模式）。
    pub(super) fn can_follow_remote_display(&self) -> bool {
        if self.view_camera || self.file_transfer || self.terminal || self.port_forward {
            return false;
        }
        if self.displays_as_individual_windows
            || self.current_display == restdesk_protocol::ALL_DISPLAYS_INDEX
        {
            return false;
        }
        self.real_display_count() > 1
    }

    /// 切换“跟随远端光标所在显示器”（参照 RustDesk `follow-remote-cursor`）。
    ///
    /// 开启时若“显示远端光标”已关闭则自动重新打开，与 RustDesk 行为一致。
    pub(super) fn set_follow_remote_cursor(&mut self, enabled: bool) {
        if self.follow_remote_cursor == enabled {
            return;
        }
        if enabled && !self.can_follow_remote_display() {
            self.set_notice("需要连接多台显示器且当前为单个显示器视图");
            return;
        }
        if let Err(e) = self.session.send_follow_remote_cursor(enabled) {
            self.set_notice(format!("切换跟随远端光标失败：{e}"));
            return;
        }
        self.follow_remote_cursor = enabled;
        if enabled && !self.show_remote_cursor {
            self.show_remote_cursor = true;
        }
        self.set_notice(if enabled {
            "已开启跟随远端光标：光标移到其它显示器时自动切换"
        } else {
            "已关闭跟随远端光标"
        });
    }

    /// 切换“跟随远端窗口焦点所在显示器”（参照 RustDesk `follow-remote-window`）。
    pub(super) fn set_follow_remote_window(&mut self, enabled: bool) {
        if self.follow_remote_window == enabled {
            return;
        }
        if enabled && !self.can_follow_remote_display() {
            self.set_notice("需要连接多台显示器且当前为单个显示器视图");
            return;
        }
        if let Err(e) = self.session.send_follow_remote_window(enabled) {
            self.set_notice(format!("切换跟随远端窗口焦点失败：{e}"));
            return;
        }
        self.follow_remote_window = enabled;
        self.set_notice(if enabled {
            "已开启跟随远端窗口焦点：前台窗口切到其它显示器时自动切换"
        } else {
            "已关闭跟随远端窗口焦点"
        });
    }

    /// 切换是否阻止被控端本机用户输入（参照 RustDesk 的 block-input 选项）。
    pub(super) fn toggle_block_input(&mut self) {
        if !self.block_input_allowed {
            self.set_notice("被控端未授予阻止用户输入权限（需同时开启键鼠控制）");
            return;
        }
        if self.read_only && !self.block_input_active {
            self.set_notice("只读模式下不能阻止被控端本机用户输入");
            return;
        }
        let next = !self.block_input_active;
        match self.session.send_block_input(next) {
            Ok(()) => {
                // 与 RustDesk 一样先乐观更新界面，最终以被控端 BackNotification 回执为准。
                self.block_input_active = next;
                self.set_notice(if next {
                    "正在阻止被控端本机用户输入…"
                } else {
                    "正在恢复被控端本机用户输入…"
                });
            }
            Err(e) => self.set_notice(format!("切换阻止用户输入状态失败：{e}")),
        }
    }

    /// 是否可显示并操作虚拟显示器菜单（参照 RustDesk `showVirtualDisplayMenu`：
    /// 被控端支持虚拟显示器、具备键鼠权限且非只读；隐私屏开启时菜单仍显示但按钮禁用）。
    pub(super) fn can_manage_virtual_display(&self) -> bool {
        if self.view_camera || self.file_transfer || self.terminal || self.port_forward {
            return false;
        }
        self.virtual_display_supported
            && !self.read_only
            && self.session.permissions().keyboard_mouse
    }

    /// 请求被控端切换虚拟显示器（参照 RustDesk `ToggleVirtualDisplay`）。
    ///
    /// `display=-1` 拔出全部；`on=true` 增加一块；其余 `on=false` 移除一块。
    pub(super) fn toggle_virtual_display(&mut self, display: i32, on: bool) {
        if !self.can_manage_virtual_display() {
            self.set_notice("当前会话不可切换虚拟显示器（需桌面会话、键鼠权限并关闭只读）");
            return;
        }
        if self.privacy_requested || self.privacy_input_locked {
            self.set_notice("隐私屏开启时不能切换虚拟显示器");
            return;
        }
        match self.session.send_virtual_display(display, on) {
            Ok(()) => self.set_notice(if on {
                "正在添加虚拟显示器…"
            } else if display == -1 {
                "正在拔出全部虚拟显示器…"
            } else {
                "正在移除虚拟显示器…"
            }),
            Err(e) => self.set_notice(format!("发送虚拟显示器请求失败：{e}")),
        }
    }

    /// 应用被控端回执的虚拟显示器操作结果与最新数量。
    pub(super) fn apply_virtual_display_result(
        &mut self,
        display: i32,
        on: bool,
        ok: bool,
        count: u32,
        error: &str,
    ) {
        self.virtual_display_count = count;
        if ok {
            self.set_notice(if on {
                format!("已添加虚拟显示器（当前 {count} 块）")
            } else if display == -1 {
                "已拔出全部虚拟显示器".to_string()
            } else {
                format!("已移除虚拟显示器（当前 {count} 块）")
            });
        } else {
            let reason = if error.trim().is_empty() {
                "未知错误"
            } else {
                error.trim()
            };
            self.set_notice(format!("虚拟显示器操作失败：{reason}"));
        }
    }

    /// 应用被控端回执的阻止用户输入状态（参照 RustDesk BackNotification.BlockInputState）。
    pub(super) fn apply_block_input_state(&mut self, state: BlockInputState, details: &str) {
        let detail = details.trim();
        match state {
            BlockInputState::OnSucceeded => {
                self.block_input_active = true;
                self.set_notice("已阻止被控端本机用户输入");
            }
            BlockInputState::OnFailed => {
                self.block_input_active = false;
                let reason = if detail.is_empty() {
                    "未知错误"
                } else {
                    detail
                };
                self.set_notice(format!("阻止被控端本机用户输入失败：{reason}"));
            }
            BlockInputState::OffSucceeded => {
                self.block_input_active = false;
                if detail.is_empty() {
                    self.set_notice("已恢复被控端本机用户输入");
                } else {
                    self.set_notice(format!("已恢复被控端本机用户输入：{detail}"));
                }
            }
            BlockInputState::OffFailed => {
                self.block_input_active = true;
                let reason = if detail.is_empty() {
                    "未知错误"
                } else {
                    detail
                };
                self.set_notice(format!("恢复被控端本机用户输入失败：{reason}"));
            }
            BlockInputState::Unknown => {}
        }
    }

    /// 设置“会话结束后锁定远端”并同步给被控端。
    pub(super) fn set_lock_after_session_end(&mut self, enabled: bool) {
        self.lock_after_session_end = enabled;
        self.sync_lock_after_session_end();
        self.set_notice(if enabled {
            "已开启：会话结束后锁定被控端"
        } else {
            "已关闭会话结束后锁定"
        });
    }

    /// 快捷键切换“会话结束后锁定”（只读模式下不可开启）。
    pub(super) fn toggle_lock_after_session_end(&mut self) {
        if self.read_only {
            return;
        }
        self.set_lock_after_session_end(!self.lock_after_session_end);
    }

    /// 切换键盘输入模式时释放远端按键状态，避免残留卡键。
    pub(super) fn apply_keyboard_mode(&mut self, mode: KeyboardMode) {
        if self.keyboard_mode == mode {
            return;
        }
        self.keyboard_mode = mode;
        self.release_all();
        self.last_mouse.clear();
    }

    /// 切换文字聊天窗口（参照 RustDesk toggle_chat）。
    pub(super) fn toggle_chat(&mut self) {
        if self.chat_open {
            self.chat_open = false;
        } else {
            self.open_chat();
        }
    }

    /// 发送隐私屏开关请求（同时携带是否锁定被控端本机键鼠）。
    pub(super) fn request_privacy(&mut self, enabled: bool, lock_input: bool) {
        self.privacy_requested = enabled;
        self.privacy_lock_input = lock_input;
        if let Err(e) = self
            .session
            .send_privacy(enabled, lock_input, PrivacyMode::Auto)
        {
            log::warn!("发送隐私屏指令失败: {e}");
            self.set_notice(format!("发送隐私屏指令失败：{e}"));
        }
    }

    /// 切换全屏（通知窗口层）。
    pub(super) fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    /// 切换某个独立显示器窗口的全屏状态（只影响该子窗口，不影响主窗口）。
    pub(super) fn toggle_detached_fullscreen(&mut self, ctx: &egui::Context, display_index: u32) {
        let next = !self.detached_fullscreen.contains(&display_index);
        if next {
            self.detached_fullscreen.insert(display_index);
        } else {
            self.detached_fullscreen.remove(&display_index);
        }
        ctx.send_viewport_cmd_to(
            self.detached_viewport_id(display_index),
            egui::ViewportCommand::Fullscreen(next),
        );
    }

    /// 把当前修饰键状态同步给远端（只在状态变化时发送，包含 Win 键粘滞状态）。
    pub(super) fn sync_modifiers(&mut self, ctx: &egui::Context) {
        // 快捷键触发时已主动释放远端按键与修饰键；修饰键全部松开前不再重新同步，
        // 避免组合键的 Ctrl/Alt/Shift 残留在被控端（与 RustDesk 释放流程一致）。
        if self.suppress_shortcut_modifiers {
            let m = ctx.input(|i| i.modifiers);
            if m.ctrl || m.alt || m.shift {
                return;
            }
            self.suppress_shortcut_modifiers = false;
        }
        let m = ctx.input(|i| i.modifiers);
        let cur = ModState {
            ctrl: m.ctrl,
            shift: m.shift,
            alt: m.alt,
            meta: self.meta_sticky,
            alt_right: m.alt && right_alt_down(),
        };
        if cur != self.modifiers {
            self.send(cur.to_event());
            self.modifiers = cur;
        }
    }

    /// 画面失去键盘焦点时释放所有按下的键、鼠标按键与修饰键，避免远端“卡键”。
    ///
    /// 独立显示器窗口共享同一远端会话，任一窗口失焦时统一释放全部窗口的按下状态，
    /// 鼠标释放坐标使用各自窗口最后记录的远端坐标。
    pub(super) fn release_all(&mut self) {
        self.suppress_shortcut_modifiers = false;
        let any_mouse = self.held_buttons.values().any(|set| !set.is_empty());
        if self.pressed_keys.is_empty()
            && self.pressed_extra_keys.is_empty()
            && !any_mouse
            && self.modifiers == ModState::default()
        {
            return;
        }
        let keys: Vec<KeyCode> = self.pressed_keys.drain().map(|(_, code)| code).collect();
        for code in keys {
            // 释放按键时沿用当前键盘模式（避免切换模式后远端卡键，切换时也会先释放）
            self.send_raw(InputEvent::Key {
                code,
                pressed: false,
                mode: self.keyboard_mode,
            });
        }
        let extra: Vec<KeyCode> = self
            .pressed_extra_keys
            .drain()
            .map(|(_, code)| code)
            .collect();
        for code in extra {
            self.send_raw(InputEvent::Key {
                code,
                pressed: false,
                mode: self.keyboard_mode,
            });
        }
        if self.modifiers != ModState::default() {
            self.send_raw(ModState::default().to_event());
        }
        self.modifiers = ModState::default();
        let held = std::mem::take(&mut self.held_buttons);
        for (window_key, buttons) in held {
            let (x, y) = self.last_mouse.get(&window_key).copied().unwrap_or((0, 0));
            for button in buttons {
                self.send_raw(InputEvent::MouseButton {
                    button,
                    pressed: false,
                    x,
                    y,
                });
            }
        }
        self.last_mouse.clear();
    }
}

/// 查询本机当前是否按着右侧 Alt（AltGr）；非 Windows 平台恒为 false。
fn right_alt_down() -> bool {
    #[cfg(windows)]
    {
        const VK_RMENU: i32 = 0xA5;
        // SAFETY: GetAsyncKeyState 为纯查询函数，参数为合法虚拟键码。
        let state =
            unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(VK_RMENU) };
        (state as u16 & 0x8000) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

impl SessionView {
    /// 轮询本机 Windows 额外扩展键（多媒体/浏览器/额外 OEM 键），
    /// 因 egui 不暴露这些键的按下事件，仿照 RustDesk 转发到被控端。
    pub(super) fn poll_extra_keys(&mut self, has_focus: bool) {
        #[cfg(windows)]
        {
            if !has_focus {
                return;
            }
            // (Windows 虚拟键码, 协议键码)
            const EXTRA_KEYS: &[(i32, KeyCode)] = &[
                (0xE1, KeyCode::OemAx),
                (0xDF, KeyCode::Oem8),
                (0xC1, KeyCode::AbntC1),
                (0xC2, KeyCode::AbntC2),
                (0xAD, KeyCode::VolumeMute),
                (0xAE, KeyCode::VolumeDown),
                (0xAF, KeyCode::VolumeUp),
                (0xB0, KeyCode::MediaNextTrack),
                (0xB1, KeyCode::MediaPrevTrack),
                (0xB2, KeyCode::MediaStop),
                (0xB3, KeyCode::MediaPlayPause),
                (0xB4, KeyCode::LaunchMail),
                (0xB5, KeyCode::LaunchMediaSelect),
                (0xB6, KeyCode::LaunchApp1),
                (0xB7, KeyCode::LaunchApp2),
                (0xA6, KeyCode::BrowserBack),
                (0xA7, KeyCode::BrowserForward),
                (0xA8, KeyCode::BrowserRefresh),
                (0xA9, KeyCode::BrowserStop),
                (0xAA, KeyCode::BrowserSearch),
                (0xAB, KeyCode::BrowserFavorites),
                (0xAC, KeyCode::BrowserHome),
            ];
            let mut toggles: Vec<(u32, KeyCode, bool)> = Vec::new();
            for &(vk, code) in EXTRA_KEYS {
                // SAFETY: GetAsyncKeyState 为纯查询函数，参数为合法虚拟键码。
                let state = unsafe {
                    windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(vk)
                };
                let down = (state as u16 & 0x8000) != 0;
                let was_down = self.pressed_extra_keys.contains_key(&(vk as u32));
                if down && !was_down {
                    self.pressed_extra_keys.insert(vk as u32, code);
                    toggles.push((vk as u32, code, true));
                } else if !down && was_down {
                    self.pressed_extra_keys.remove(&(vk as u32));
                    toggles.push((vk as u32, code, false));
                }
            }
            for (_, code, pressed) in toggles {
                self.send(InputEvent::Key {
                    code,
                    pressed,
                    mode: self.keyboard_mode,
                });
            }
        }
        #[cfg(not(windows))]
        {
            let _ = has_focus;
        }
    }
}
