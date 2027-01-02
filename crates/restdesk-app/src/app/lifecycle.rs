use super::*;

impl RustDeskLocalApp {
    /// 启动被控端（监听控制端口）。
    pub(super) fn start_host(&mut self) {
        let backend = Arc::new(SystemBackend);
        match service::start_host_with_config(
            &self.cfg,
            &self.hostname,
            service::local_receive_dir(),
            service::local_recording_dir(&self.cfg),
            backend,
        ) {
            Ok(svc) => {
                log::info!(
                    "被控端已启动：监听 0.0.0.0:{}（设备码 {}）",
                    svc.local_addr().port(),
                    self.cfg.device_id
                );
                self.host = Some(svc);
                self.host_error = None;
            }
            Err(msg) => {
                log::error!("{msg}");
                self.host_error = Some(msg);
                self.host = None;
            }
        }
    }

    /// 启动局域网发现服务（UDP 广播/查询）。
    pub(super) fn start_discovery(&mut self) {
        let control_port = self
            .host
            .as_ref()
            .map(|h| h.local_addr().port())
            .unwrap_or(self.cfg.control_port);
        let mut dc = DiscoveryConfig::new(
            self.cfg.device_id.clone(),
            self.hostname.clone(),
            control_port,
        );
        dc.discovery_port = self.cfg.discovery_port;
        // 仅主控模式只被动接收其他设备公告，不向局域网公告自身、也不回复查询
        dc.announce = !self.conn_mode.is_outgoing_only();
        match start_discovery(dc) {
            Ok(handle) => {
                let addr = handle.local_addr();
                self.book = handle.book();
                self.discovery = Some(handle);
                log::info!("局域网发现服务已启动（UDP {addr}）");
                if self.conn_mode.is_outgoing_only() {
                    log::info!("仅主控模式：发现服务以被动模式运行，不对外公告本机");
                }
            }
            Err(e) => {
                log::error!("局域网发现服务启动失败: {e}");
                self.discovery = None;
            }
        }
    }

    /// 开启或关闭局域网自动发现：立即生效并写入配置。
    pub(super) fn set_discovery_enabled(&mut self, enabled: bool) {
        if self.cfg.discovery_enabled == enabled {
            return;
        }
        self.cfg.discovery_enabled = enabled;
        if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
            log::warn!("保存配置失败: {e}");
            self.push_toast(format!("保存配置失败：{e}"), true);
        }
        // 服务模式：通知 worker 重新加载共享配置并启停发现
        if self.service_mode() {
            match self.host_reload_config() {
                Ok(()) => {
                    if enabled {
                        log::info!("局域网自动发现已开启（后台服务）");
                        self.push_toast("已开启局域网自动发现", false);
                    } else {
                        log::info!("局域网自动发现已关闭（后台服务）");
                        self.push_toast("已关闭局域网自动发现，仍可通过输入 IP 直接连接", false);
                    }
                }
                Err(e) => {
                    log::warn!("后台服务重载发现配置失败: {e}");
                    self.push_toast("局域网自动发现配置生效失败", true);
                }
            }
            return;
        }
        if enabled {
            // 重新开启时换一本空的设备簿，避免展示关闭前的过期设备
            self.book = Arc::new(DeviceBook::new());
            self.start_discovery();
            if self.discovery.is_some() {
                log::info!("局域网自动发现已开启");
                self.push_toast("已开启局域网自动发现", false);
            } else {
                self.push_toast("局域网自动发现启动失败（UDP 端口可能被占用）", true);
            }
        } else {
            self.stop_local_discovery();
            log::info!("局域网自动发现已关闭");
            self.push_toast("已关闭局域网自动发现，仍可通过输入 IP 直接连接", false);
        }
    }

    /// 把被控端的忙碌/暂停状态同步到发现公告中。
    pub(super) fn sync_discovery(&mut self) {
        let Some(handle) = &self.discovery else {
            return;
        };
        let (busy, paused) = match &self.host {
            Some(h) => {
                let st = h.state();
                (st.is_busy(), st.is_paused())
            }
            None => (false, false),
        };
        if handle.is_busy() != busy {
            handle.set_busy(busy);
        }
        if handle.is_paused() != paused {
            handle.set_paused(paused);
        }
    }

    /// 弹出底部提示（错误提示停留更久）。
    pub(super) fn push_toast(&mut self, text: impl Into<String>, is_error: bool) {
        let text = text.into();
        if is_error {
            log::warn!("{text}");
        } else {
            log::info!("{text}");
        }
        let ms = if is_error { 4500 } else { 2500 };
        self.toast = Some(Toast {
            text,
            is_error,
            until: Instant::now() + Duration::from_millis(ms),
        });
    }

    /// 把文本写入系统剪贴板并给出提示。
    pub(super) fn copy_text(&mut self, text: &str, ok_msg: &str) {
        let ok = self.clipboard.set_text(text);
        if ok {
            self.push_toast(ok_msg, false);
        } else {
            self.push_toast("写入系统剪贴板失败", true);
        }
    }

    /// 每帧的后台推进：连接结果、会话事件、发现状态同步、后台服务状态与系统托盘命令。
    pub(super) fn tick(&mut self, ctx: &egui::Context) {
        self.poll_tray(ctx);
        self.poll_update(ctx);
        self.drain_connect_result(ctx);
        self.poll_switch_connect(ctx);
        self.poll_service_status();
        if !self.startup_update_checked {
            self.startup_update_checked = true;
            if self.cfg.auto_update_check && !self.update_busy {
                self.start_update_check();
            }
        }
        // 轮询全部远程会话：后台标签与独立窗口也持续消费画面/事件；
        // 仅主窗口当前标签或最近获得焦点的独立窗口会话参与本机剪贴板双向同步
        let active = self.active_session;
        let focused_detached = self.focused_detached_session;
        let mut ended_sessions: Vec<(u64, String)> = Vec::new();
        let mut switch_back_ids: Vec<u64> = Vec::new();
        let mut clipboard_broadcasts: Vec<(u64, MultiClipboardsContent)> = Vec::new();
        for tab in &mut self.sessions {
            let clipboard_active = if tab.detached_window {
                focused_detached == Some(tab.id)
            } else {
                active == Some(tab.id)
            };
            tab.view.poll(ctx, clipboard_active);
            for content in tab.view.take_clipboard_broadcasts() {
                clipboard_broadcasts.push((tab.id, content));
            }
            if let Some(reason) = tab.view.take_error() {
                ended_sessions.push((tab.id, reason));
            }
            if tab.view.take_switch_back() {
                switch_back_ids.push(tab.id);
            }
        }
        // 参照 RustDesk `allow-sync-clipboard-between-sessions`：
        // 任一远程会话收到的剪贴板同步给其余已连接会话（不回传给来源会话）
        if self.cfg.sync_clipboard_between_sessions {
            for (source_id, content) in clipboard_broadcasts {
                for tab in &mut self.sessions {
                    if tab.id != source_id {
                        tab.view.forward_clipboard_from_peer(&content);
                    }
                }
            }
        }
        // 保存远程终端会话分配的持久服务编号，下次连接同一地址时自动恢复原 shell；
        // 非持久模式不保存，避免下次误恢复未保留的终端
        let mut terminal_services_changed = false;
        for tab in &self.sessions {
            if let Some((addr, service_id)) = tab.view.terminal_reconnect_info()
                && self.cfg.set_terminal_service(&addr, &service_id)
            {
                terminal_services_changed = true;
            }
        }
        if terminal_services_changed {
            if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                log::warn!("保存远程终端服务编号失败: {e}");
            }
        }
        // 端口转发映射按设备持久化（参照 RustDesk PeerConfig.port_forwards），重连自动恢复
        let mut port_forward_updates: Vec<(String, Vec<crate::config::PortForwardRule>)> =
            Vec::new();
        for tab in &mut self.sessions {
            if let Some(update) = tab.view.take_port_forward_rules_update() {
                port_forward_updates.push(update);
            }
        }
        let mut port_forwards_changed = false;
        for (peer_key, rules) in port_forward_updates {
            if self.cfg.set_port_forward_rules(&peer_key, rules) {
                port_forwards_changed = true;
            }
        }
        if port_forwards_changed {
            if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                log::warn!("保存端口转发映射失败: {e}");
            }
        }
        for (id, reason) in ended_sessions {
            // 选择非当前 Windows 会话后，原会话会因服务切换 worker 而断开：
            // 此时不弹“会话已结束”，改为记录断开时间并进入自动重连流程
            let switching_windows_session = matches!(
                self.windows_reconnect.as_ref(),
                Some(WindowsSessionReconnect {
                    state: WindowsReconnectState::WaitingDisconnect { tab_id, .. },
                    ..
                }) if *tab_id == id
            );
            if switching_windows_session {
                log::info!("Windows 会话切换：原会话已断开（{reason}），准备自动重连");
                self.close_session(ctx, id);
                if let Some(reconnect) = self.windows_reconnect.as_mut()
                    && let WindowsReconnectState::WaitingDisconnect {
                        disconnected_at, ..
                    } = &mut reconnect.state
                {
                    *disconnected_at = Some(Instant::now());
                }
                continue;
            }
            self.close_session(ctx, id);
            self.push_toast(format!("远程会话已结束：{reason}"), true);
        }
        // 收到某会话被控端下发的“切回控制端”请求时，仅切换并结束该会话标签
        for id in switch_back_ids {
            self.request_switch_sides_for(ctx, id, true);
        }
        self.poll_windows_reconnect(ctx);
        self.sync_discovery();
        // 刷新统一状态快照：本地模式直接构建，服务模式经 IPC 拉取；
        // 快照中的聊天记录与受信任设备事件在这里被消费
        self.refresh_host_snapshot(false);
        // 根据当前是否有传入/传出会话同步系统“保持常亮”状态
        let outgoing = !self.sessions.is_empty();
        let incoming = self.host_snapshot.busy;
        let want_awake = (outgoing && self.cfg.keep_awake_outgoing)
            || (incoming && self.cfg.keep_awake_incoming);
        if want_awake != self.keep_awake_active {
            system_integration::set_keep_awake(want_awake);
            self.keep_awake_active = want_awake;
        }
    }

    /// 绘制被控端文字聊天窗口（参照 RustDesk 聊天框，双向收发消息）。
    pub(super) fn show_host_chat(&mut self, ctx: &egui::Context) {
        if !self.host_chat_open {
            return;
        }
        let connected = self.host_snapshot.busy;
        let mut open = true;
        let mut send = false;
        egui::Window::new("文字聊天（被控端）")
            .open(&mut open)
            .default_size([440.0, 420.0])
            .min_size([320.0, 280.0])
            .resizable(true)
            .show(ctx, |ui| {
                ui.label(theme::muted(if connected {
                    "主控端已连接"
                } else {
                    "当前没有主控端连接"
                }));
                ui.separator();
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .max_height(290.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.host_chat_log.is_empty() {
                            ui.label(theme::muted("暂无消息"));
                        }
                        for entry in &self.host_chat_log {
                            let (who, color) = if entry.from_controller {
                                ("主控端", colors::SUCCESS)
                            } else {
                                ("我", colors::PRIMARY)
                            };
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(format!("{who}：")).strong().color(color));
                                ui.label(&entry.text);
                            });
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    let edit = ui.add_enabled(
                        connected,
                        egui::TextEdit::singleline(&mut self.host_chat_input)
                            .hint_text("输入消息，Enter 发送")
                            .desired_width((ui.available_width() - 70.0).max(160.0)),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui
                        .add_enabled(connected, theme::primary_button("发送"))
                        .clicked()
                        || (connected && enter)
                    {
                        send = true;
                    }
                });
            });
        if !open {
            self.host_chat_open = false;
        }
        if send {
            let text = self.host_chat_input.clone();
            match self.host_send_chat(&text) {
                Ok(()) => self.host_chat_input.clear(),
                Err(e) => self.push_toast(format!("发送聊天消息失败：{e}"), true),
            }
        }
    }

    /// 处理系统托盘的“显示主界面 / 退出”命令。
    pub(super) fn poll_tray(&mut self, ctx: &egui::Context) {
        let commands: Vec<TrayCommand> = self.tray.as_ref().map(|t| t.poll()).unwrap_or_default();
        for cmd in commands {
            match cmd {
                TrayCommand::Show => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayCommand::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    /// 关闭窗口时最小化到托盘（后台继续提供被控服务）。
    pub(super) fn handle_close_request(&mut self, ctx: &egui::Context) {
        if !ctx.input(|i| i.viewport().close_requested()) {
            return;
        }
        // 托盘菜单“退出 RustDeskLocal”：直接走正常关闭流程，不再拦截至托盘
        if system_integration::tray_quit_requested() {
            self.quitting = true;
        }
        let can_hide_to_tray = self.cfg.minimize_to_tray && self.tray.is_some() && !self.quitting;
        if can_hide_to_tray {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            log::info!("主窗口已最小化到系统托盘，被控服务继续运行");
            return;
        }
        // 真正退出应用且打开了多个远程标签时，参照 RustDesk 询问是否断开全部设备；
        // 程序发起的自动更新/提权重启不弹确认。
        if !self.skip_close_confirm
            && super::tabs::should_confirm_closing_tabs(
                self.sessions.len(),
                self.cfg.confirm_closing_tabs,
            )
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.close_tabs_confirm_open {
                self.close_tabs_confirm_keep = self.cfg.confirm_closing_tabs;
                self.close_tabs_confirm_open = true;
            }
        }
    }

    /// 绘制“确认关闭多个远程会话标签”对话框（参照 RustDesk `closeConfirmDialog`）。
    pub(super) fn show_close_tabs_confirm_dialog(&mut self, ctx: &egui::Context) {
        if !self.close_tabs_confirm_open {
            return;
        }
        let mut submit = false;
        let mut cancel = false;
        egui::Window::new("断开所有设备？")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!(
                    "当前有 {} 个远程会话，退出应用将断开全部设备。",
                    self.sessions.len()
                ));
                ui.add_space(6.0);
                ui.checkbox(&mut self.close_tabs_confirm_keep, "关闭多个标签前确认");
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(theme::primary_button("确定")).clicked() {
                        submit = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });
        if cancel {
            self.close_tabs_confirm_open = false;
            // 托盘“退出”先置了 quitting，取消后恢复普通关闭到托盘行为
            self.quitting = false;
            return;
        }
        if submit {
            self.close_tabs_confirm_open = false;
            self.cfg.confirm_closing_tabs = self.close_tabs_confirm_keep;
            self.settings_confirm_closing_tabs = self.close_tabs_confirm_keep;
            if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                log::warn!("保存关闭标签确认设置失败: {e}");
            }
            self.quitting = true;
            self.skip_close_confirm = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// 切换收藏并保存配置。
    pub(super) fn toggle_favorite(&mut self, addr: &str) {
        let added = self.cfg.toggle_favorite(addr);
        if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
            log::warn!("保存收藏失败: {e}");
            self.push_toast(format!("保存收藏失败：{e}"), true);
        } else if added {
            self.push_toast(format!("已收藏 {addr}"), false);
        } else {
            self.push_toast(format!("已取消收藏 {addr}"), false);
        }
    }

    /// 当前 Unix 毫秒时间戳（用于最近连接记录）。
    pub(super) fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// 当前 Unix 秒时间戳（用于受信任设备有效期判断）。
    pub(super) fn now_secs() -> u64 {
        Self::now_ms() / 1000
    }

    /// 启动后台线程检查最新版本。
    pub(super) fn start_update_check(&mut self) {
        if self.update_busy {
            return;
        }
        self.update_busy = true;
        self.available_update = None;
        self.update_status = Some(("正在检查更新…".to_string(), true));
        let (tx, rx) = mpsc::channel();
        self.update_rx = Some(rx);
        let version = env!("CARGO_PKG_VERSION").to_string();
        let spawned = std::thread::Builder::new()
            .name("restdesk-update-check".to_string())
            .spawn(move || {
                let result = updater::check_for_update(&version);
                let _ = tx.send(UpdateMessage::Checked(result));
            });
        if let Err(e) = spawned {
            self.update_busy = false;
            self.update_rx = None;
            self.update_status = Some((format!("启动更新检查线程失败：{e}"), false));
        }
    }

    /// 下载并校验已发现的新版本。
    pub(super) fn start_update_download(&mut self) {
        if self.update_busy {
            return;
        }
        let Some(info) = self.available_update.clone() else {
            return;
        };
        self.update_busy = true;
        self.update_status = Some((format!("正在下载 {}…", info.tag), true));
        let (tx, rx) = mpsc::channel();
        self.update_rx = Some(rx);
        let version = env!("CARGO_PKG_VERSION").to_string();
        let spawned = std::thread::Builder::new()
            .name("restdesk-update-download".to_string())
            .spawn(move || {
                let result = updater::download_update(&info, &version);
                let _ = tx.send(UpdateMessage::Downloaded(result));
            });
        if let Err(e) = spawned {
            self.update_busy = false;
            self.update_rx = None;
            self.update_status = Some((format!("启动更新下载线程失败：{e}"), false));
        }
    }

    /// 收取更新后台线程的结果并处理安装重启。
    pub(super) fn poll_update(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.update_rx else {
            return;
        };
        let msg = match rx.try_recv() {
            Ok(msg) => msg,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.update_rx = None;
                self.update_busy = false;
                self.update_status = Some(("更新线程已退出".to_string(), false));
                return;
            }
        };
        self.update_rx = None;
        self.update_busy = false;
        match msg {
            UpdateMessage::Checked(Ok(Some(info))) => {
                log::info!("发现新版本：{}", info.tag);
                self.update_status = Some((format!("发现新版本 {}", info.tag), true));
                self.available_update = Some(info);
            }
            UpdateMessage::Checked(Ok(None)) => {
                self.update_status = Some(("当前已是最新版本".to_string(), true));
            }
            UpdateMessage::Checked(Err(e)) => {
                log::warn!("检查更新失败: {e}");
                self.update_status = Some((format!("检查更新失败：{e}"), false));
            }
            UpdateMessage::Downloaded(Ok(path)) => match updater::install_and_restart(&path) {
                Ok(()) => {
                    log::info!("自动更新安装完成，正在重新启动");
                    self.update_status = Some(("更新已安装，正在重新启动…".to_string(), true));
                    self.quitting = true;
                    self.skip_close_confirm = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(e) => {
                    log::warn!("安装更新失败: {e}");
                    self.update_status = Some((format!("安装更新失败：{e}"), false));
                }
            },
            UpdateMessage::Downloaded(Err(e)) => {
                log::warn!("下载更新失败: {e}");
                self.update_status = Some((format!("下载更新失败：{e}"), false));
            }
        }
        ctx.request_repaint();
    }

    /// 校验并保存设置页的修改。
    pub(super) fn apply_settings(&mut self) {
        let mut new_cfg = self.cfg.clone();
        match self.settings_port.trim().parse::<u16>() {
            Ok(p) if p > 0 => new_cfg.control_port = p,
            _ => {
                self.settings_message =
                    Some(("控制端口必须是 1-65535 之间的整数".to_string(), true));
                return;
            }
        }
        let fixed = self.settings_fixed_pwd.trim().to_string();
        if !fixed.is_empty() && !(6..=64).contains(&fixed.len()) {
            self.settings_message = Some((
                "永久密码长度需为 6-64 个字符（留空表示不设置）".to_string(),
                true,
            ));
            return;
        }
        if self.settings_verification == VerificationMethod::Permanent && fixed.is_empty() {
            self.settings_message = Some((
                "验证方式为“仅永久密码”时必须先设置永久密码".to_string(),
                true,
            ));
            return;
        }
        if !matches!(self.settings_one_time_len, 6 | 8 | 10) {
            self.settings_message = Some(("一次性密码长度仅支持 6/8/10 位".to_string(), true));
            return;
        }
        let white = match parse_rule_text(&self.settings_ip_whitelist) {
            Ok(v) => v,
            Err(e) => {
                self.settings_message = Some((format!("IP 白名单规则无效：{e}"), true));
                return;
            }
        };
        let black = match parse_rule_text(&self.settings_ip_blacklist) {
            Ok(v) => v,
            Err(e) => {
                self.settings_message = Some((format!("IP 黑名单规则无效：{e}"), true));
                return;
            }
        };
        let id_whitelist = match parse_id_whitelist_text(&self.settings_id_whitelist) {
            Ok(v) => v,
            Err(e) => {
                self.settings_message = Some((format!("ID 白名单规则无效：{e}"), true));
                return;
            }
        };
        let totp_secret = if self.settings_totp_enabled {
            let s = self.settings_totp_secret.trim().to_uppercase();
            if restdesk_protocol::totp::base32_decode(&s)
                .map(|k| k.is_empty())
                .unwrap_or(true)
            {
                self.settings_message = Some(("双重认证密钥格式无效".to_string(), true));
                return;
            }
            s
        } else {
            String::new()
        };
        new_cfg.fixed_password = fixed;
        new_cfg.totp_secret = totp_secret;
        new_cfg.enable_trusted_devices = self.settings_enable_trusted_devices;
        // 参照 RustDesk：关闭受信任设备会撤销已有信任并使其失效，重新开启后需重新验证并记住设备
        if self.cfg.enable_trusted_devices && !self.settings_enable_trusted_devices {
            new_cfg.trusted_clients.clear();
            new_cfg.trust_tokens.clear();
            new_cfg.trust_tokens_protected.clear();
        }
        new_cfg.one_time_password_len = self.settings_one_time_len;
        new_cfg.allow_numeric_one_time_password = self.settings_allow_numeric_otp;
        new_cfg.verification_method = self.settings_verification;
        new_cfg.approval_mode = self.settings_approval;
        new_cfg.host_permissions = self.settings_permissions;
        new_cfg.ip_whitelist = white;
        new_cfg.ip_blacklist = black;
        new_cfg.id_whitelist = id_whitelist;
        new_cfg.fps = self.settings_fps.clamp(1, 60);
        new_cfg.quality = self.settings_quality.clamp(10, 95);
        new_cfg.dxgi_capture = self.settings_dxgi_capture;
        new_cfg.adaptive_bitrate = self.settings_adaptive_bitrate;
        new_cfg.video_codec_preference = self.settings_video_codec_preference;
        new_cfg.hardware_codec = self.settings_hardware_codec;
        new_cfg.audio_input = self.settings_audio_input.clone();
        new_cfg.auto_record_outgoing = self.settings_auto_record_outgoing;
        new_cfg.auto_record_incoming = self.settings_auto_record_incoming;
        new_cfg.remove_wallpaper_incoming = self.settings_remove_wallpaper_incoming;
        new_cfg.auto_disconnect = self.settings_auto_disconnect;
        new_cfg.auto_disconnect_timeout_minutes = if self.settings_auto_disconnect_timeout == 0 {
            10
        } else {
            self.settings_auto_disconnect_timeout
        };
        new_cfg.only_allow_conn_window_open = self.settings_only_allow_conn_window_open;
        new_cfg.confirm_closing_tabs = self.settings_confirm_closing_tabs;
        new_cfg.enable_open_new_connections_in_tabs =
            self.settings_enable_open_new_connections_in_tabs;
        new_cfg.sync_clipboard_between_sessions = self.settings_sync_clipboard_between_sessions;
        new_cfg.terminal_clipboard_write = if self.settings_terminal_clipboard_write {
            crate::config::TerminalClipboardWritePermission::Allowed
        } else {
            crate::config::TerminalClipboardWritePermission::Denied
        };
        new_cfg.allow_monitor_switch_main_toolbar = self.settings_allow_monitor_switch_main_toolbar;
        new_cfg.allow_multi_edge_toolbar_dock = self.settings_allow_multi_edge_toolbar_dock;
        new_cfg.allow_monitor_switch_min_toolbar = self.settings_allow_monitor_switch_main_toolbar
            && self.settings_allow_monitor_switch_min_toolbar;
        new_cfg.collapse_toolbar = self.settings_collapse_toolbar;
        new_cfg.view_style = self.settings_view_style;
        new_cfg.scroll_style = self.settings_scroll_style;
        new_cfg.edge_scroll_edge_thickness = self.settings_edge_scroll_edge_thickness.clamp(
            crate::config::EDGE_SCROLL_THICKNESS_MIN,
            crate::config::EDGE_SCROLL_THICKNESS_MAX,
        );
        new_cfg.share_rdp = self.settings_share_rdp;
        new_cfg.recording_dir = self.settings_recording_dir.trim().to_string();
        new_cfg.service_recording_dir = self.settings_service_recording_dir.trim().to_string();
        new_cfg.encryption_mode = self.settings_encryption;
        new_cfg.privacy_lock_input = self.settings_privacy_lock;
        new_cfg.keyboard_mode = self.settings_keyboard_mode;
        new_cfg.text_input_mode = self.settings_keyboard_mode == KeyboardMode::Translate;
        new_cfg.keep_awake_outgoing = self.settings_keep_awake_outgoing;
        new_cfg.keep_awake_incoming = self.settings_keep_awake_incoming;
        new_cfg.auto_update_check = self.settings_auto_update;
        new_cfg.minimize_to_tray = self.settings_minimize_tray;
        new_cfg.start_minimized = self.settings_start_minimized;

        // 开机自启：仅当用户改动勾选状态时写注册表
        let mut autostart_note = String::new();
        if self.settings_autostart != self.autostart_current {
            match system_integration::set_autostart(self.settings_autostart) {
                Ok(()) => {
                    self.autostart_current = self.settings_autostart;
                    autostart_note = if self.settings_autostart {
                        "；已开启开机自启".to_string()
                    } else {
                        "；已关闭开机自启".to_string()
                    };
                }
                Err(e) => {
                    self.settings_message = Some((format!("设置开机自启失败：{e}"), true));
                    return;
                }
            }
        }

        let port_changed = new_cfg.control_port != self.cfg.control_port;
        if let Err(e) = new_cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
            self.settings_message = Some((format!("保存配置失败: {e}"), true));
            return;
        }
        // 终端剪贴板写入授权立即同步到所有已打开会话（对应 RustDesk 每次请求读取本地选项）
        for tab in &mut self.sessions {
            tab.view
                .set_terminal_clipboard_write_policy(new_cfg.terminal_clipboard_write);
            tab.view
                .set_allow_monitor_switch_main_toolbar(new_cfg.allow_monitor_switch_main_toolbar);
            tab.view
                .set_allow_multi_edge_toolbar_dock(new_cfg.allow_multi_edge_toolbar_dock);
            tab.view
                .set_allow_monitor_switch_min_toolbar(new_cfg.allow_monitor_switch_min_toolbar);
            // 默认折叠设置只作为新会话/未保存对端状态的缺省值，不覆盖已打开会话；
            // 停靠边缘与沿边位置按对端保存在会话内，设置页保存也不会重置。
        }
        if !new_cfg.allow_multi_edge_toolbar_dock {
            // 参照 RustDesk `_syncDockingOptions`：关闭多边停靠时把当前会话对端的
            // 停靠边缘重置并写回顶部。
            let ids: Vec<u64> = self.sessions.iter().map(|t| t.id).collect();
            for id in ids {
                self.update_peer_toolbar_state(id, |state| {
                    state.edge = Some(crate::config::ToolbarEdge::Top);
                });
            }
        }

        // 服务模式：把配置提交给 worker 重新加载，由 worker 热应用或重建监听
        if let Some(client) = &self.service_client {
            self.cfg = new_cfg;
            match client.reload_config() {
                Ok(()) => {
                    let msg = format!(
                        "设置已保存并生效{}{}",
                        if port_changed {
                            "（控制端口已更新）"
                        } else {
                            ""
                        },
                        autostart_note
                    );
                    self.settings_message = Some((msg, false));
                    self.push_toast("设置已保存", false);
                }
                Err(e) => {
                    self.settings_message =
                        Some((format!("设置已保存，但后台服务应用失败：{e}"), true));
                    self.push_toast("后台服务应用设置失败", true);
                }
            }
            self.refresh_host_snapshot(true);
            return;
        }

        // 无需重启即可生效的项：帧率、质量、密码验证/审批、权限、IP 规则、传输加密
        if let Some(h) = &self.host {
            service::apply_live_settings(&h.state(), &new_cfg);
            // 本地模式下录像目录随设置热更新，后续会话按新目录保存录像。
            h.state().set_recording_dir(&new_cfg.recording_directory());
        }
        self.cfg = new_cfg;
        let msg = format!(
            "{}{}{}",
            if port_changed {
                "已保存：安全、画质与权限设置已立即生效；控制端口修改需重启 RustDeskLocal 后生效"
            } else {
                "设置已保存并生效"
            },
            autostart_note,
            if self.cfg.minimize_to_tray {
                "；关闭窗口将最小化到托盘"
            } else {
                ""
            }
        );
        self.settings_message = Some((msg, false));
        self.push_toast("设置已保存", false);
        self.refresh_host_snapshot(true);
    }

    /// 立即保存录像保存目录（对应 RustDesk `video-save-directory` 选择后即时生效），
    /// 并热更新本地被控端的传入录像目录；服务模式固定使用 ProgramData 服务目录。
    pub(super) fn set_recording_dir_now(&mut self, dir: String) {
        let trimmed = dir.trim().to_string();
        let mut cfg = AppConfig::load(&self.cfg_path);
        cfg.recording_dir = trimmed.clone();
        match cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
            Ok(()) => {
                let directory = cfg.recording_directory();
                self.settings_recording_dir = trimmed;
                self.cfg.recording_dir = cfg.recording_dir;
                if let Some(h) = &self.host {
                    if !self.service_installed {
                        h.state().set_recording_dir(&directory);
                    }
                }
                self.push_toast("录像目录已更新", false);
            }
            Err(e) => {
                self.settings_message = Some((format!("保存录像目录失败: {e}"), true));
                self.push_toast("保存录像目录失败", true);
            }
        }
    }

    /// 立即保存服务模式传入录像目录并通知后台服务热更新。
    pub(super) fn set_service_recording_dir_now(&mut self, dir: String) {
        let trimmed = dir.trim().to_string();
        let mut cfg = AppConfig::load(&self.cfg_path);
        cfg.service_recording_dir = trimmed.clone();
        match cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
            Ok(()) => {
                let service_dir = cfg.service_recording_directory();
                self.settings_service_recording_dir = trimmed;
                self.cfg.service_recording_dir = cfg.service_recording_dir.clone();
                if let Err(e) = self.host_reload_config() {
                    self.settings_message =
                        Some((format!("服务录像目录保存后应用失败: {e}"), true));
                    self.push_toast("后台服务应用录像目录失败", true);
                    return;
                }
                let _ = std::fs::create_dir_all(&service_dir);
                self.push_toast("服务录像目录已更新", false);
            }
            Err(e) => {
                self.settings_message = Some((format!("保存服务录像目录失败: {e}"), true));
                self.push_toast("保存服务录像目录失败", true);
            }
        }
    }

    /// 底部悬浮提示条。
    pub(super) fn show_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = &self.toast else {
            return;
        };
        let now = Instant::now();
        if now >= toast.until {
            self.toast = None;
            return;
        }
        let remaining = toast.until - now;
        let bg = if toast.is_error {
            Color32::from_rgb(127, 29, 29)
        } else {
            Color32::from_rgb(6, 78, 59)
        };
        egui::Area::new(Id::unique("restdesk-toast"))
            .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -26.0])
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(bg)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.label(RichText::new(&toast.text).color(Color32::WHITE));
                    });
            });
        // 到期后自动消失
        ctx.request_repaint_after(remaining);
    }
}
