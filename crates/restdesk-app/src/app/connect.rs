use super::*;
use crate::config::PeerDisplayState;

/// 重连后根据被控端下发的 Windows 会话列表决定如何处理目标会话。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowsReconnectAction {
    /// 目标会话已是当前 worker 所在会话，直接发送选择消息继续推流
    AutoSelect,
    /// 仍连在旧会话 worker 上，需要再次请求切换并等待重连
    SwitchAgain,
    /// 无需处理（单会话或目标会话已不存在）
    Continue,
}

/// 参照 RustDesk 重连时保留 `selected_windows_session_id` 的行为决定重连后的动作。
pub(super) fn windows_reconnect_action(
    info: &restdesk_protocol::SessionInfo,
    target_sid: u32,
) -> WindowsReconnectAction {
    match info.windows_sessions.as_ref() {
        Some(ws) if ws.current_sid == target_sid => WindowsReconnectAction::AutoSelect,
        Some(ws) if ws.sessions.iter().any(|s| s.sid == target_sid) => {
            WindowsReconnectAction::SwitchAgain
        }
        _ => WindowsReconnectAction::Continue,
    }
}

/// 绘制 Windows 登录会话选择模态框，返回 `(选中的会话编号, 是否继续显示)`。
fn windows_session_dialog_modal(
    ctx: &egui::Context,
    dialog: &WindowsSessionDialog,
) -> (Option<u32>, bool) {
    let mut chosen: Option<u32> = None;
    let mut cancel = false;
    let modal = egui::Modal::new(Id::unique((
        "restdesk-windows-session-dialog",
        dialog.tab_id,
    )))
    .show(ctx, |ui| {
        ui.set_max_width(420.0);
        ui.label(
            RichText::new("发现多个 Windows 登录会话")
                .strong()
                .size(16.0),
        );
        ui.add_space(6.0);
        ui.label(theme::muted("请选择要共享的桌面会话："));
        for s in &dialog.sessions {
            let label = if s.sid == dialog.current_sid {
                format!("{}（当前）", s.name)
            } else {
                s.name.clone()
            };
            if ui.button(label).clicked() {
                chosen = Some(s.sid);
            }
        }
        ui.add_space(6.0);
        if ui.button("取消").clicked() {
            cancel = true;
        }
    });
    (chosen, !cancel && !modal.should_close())
}

/// 在独立会话窗口的界面上下文中绘制 Windows 会话选择对话框。
pub(super) fn show_windows_session_dialog_in_view(
    ui: &mut egui::Ui,
    dialog: &WindowsSessionDialog,
) -> (Option<u32>, bool) {
    windows_session_dialog_modal(ui.ctx(), dialog)
}

impl RustDeskLocalApp {
    /// 某个会话在按对端持久化工具栏状态时使用的键：优先设备码，空时回退主机名。
    pub(super) fn session_toolbar_peer_key(view: &SessionView) -> String {
        let device_id = view.device_id().trim();
        if !device_id.is_empty() {
            return device_id.to_string();
        }
        view.host_name().trim().to_string()
    }

    /// 把全局默认与对该端已保存的工具栏状态应用到会话视图。
    pub(super) fn configure_session_toolbar(&self, view: &mut SessionView) {
        view.set_allow_monitor_switch_main_toolbar(self.cfg.allow_monitor_switch_main_toolbar);
        view.set_allow_multi_edge_toolbar_dock(self.cfg.allow_multi_edge_toolbar_dock);
        view.set_allow_monitor_switch_min_toolbar(self.cfg.allow_monitor_switch_min_toolbar);
        let peer_key = Self::session_toolbar_peer_key(view);
        let state = self.cfg.peer_toolbar_state(&peer_key);
        // 参照 RustDesk：折叠/隐藏/停靠边缘与位置按对端保存在 PeerConfig.options；
        // 未保存过的折叠状态回退到全局默认折叠选项，边缘关闭多边停靠时固定顶部。
        view.apply_toolbar_config(
            state.collapse_toolbar.unwrap_or(self.cfg.collapse_toolbar),
            self.cfg.remote_menubar_pinned,
            state.edge.unwrap_or(ToolbarEdge::Top),
            state.fraction_milli.unwrap_or(500),
            self.cfg.allow_multi_edge_toolbar_dock,
            !state.hide_toolbar.unwrap_or(false),
        );
    }

    /// 把全局默认与对该端已保存的显示样式/滚动设置应用到会话视图。
    pub(super) fn configure_session_display(&self, view: &mut SessionView) {
        let peer_key = Self::session_toolbar_peer_key(view);
        let state = self.cfg.peer_display_state(&peer_key);
        view.apply_display_config(
            state.view_style.unwrap_or(self.cfg.view_style),
            state.custom_scale_percent.unwrap_or(100),
            state.scroll_style.unwrap_or(self.cfg.scroll_style),
            state
                .edge_scroll_edge_thickness
                .unwrap_or(self.cfg.edge_scroll_edge_thickness),
        );
    }

    /// 更新并保存指定会话对应对端的显示设置。
    pub(super) fn update_peer_display_state(
        &mut self,
        session_id: u64,
        update: impl FnOnce(&mut PeerDisplayState),
    ) {
        let Some(tab) = self.sessions.iter().find(|t| t.id == session_id) else {
            return;
        };
        let peer_key = Self::session_toolbar_peer_key(&tab.view);
        if peer_key.is_empty() {
            return;
        }
        let mut state = self.cfg.peer_display_state(&peer_key);
        update(&mut state);
        self.cfg.set_peer_display_state(&peer_key, state);
        if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
            log::warn!("保存显示设置对端状态失败: {e}");
        }
    }

    /// 更新并保存指定会话对应对端的工具栏状态。
    pub(super) fn update_peer_toolbar_state(
        &mut self,
        session_id: u64,
        update: impl FnOnce(&mut PeerToolbarState),
    ) {
        let Some(tab) = self.sessions.iter().find(|t| t.id == session_id) else {
            return;
        };
        let peer_key = Self::session_toolbar_peer_key(&tab.view);
        if peer_key.is_empty() {
            return;
        }
        let mut state = self.cfg.peer_toolbar_state(&peer_key);
        update(&mut state);
        self.cfg.set_peer_toolbar_state(&peer_key, state);
        if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
            log::warn!("保存工具栏对端状态失败: {e}");
        }
    }

    /// 选择非当前 Windows 会话后等待旧会话断开，再按原连接参数自动重连并选择目标会话。
    pub(super) fn poll_windows_reconnect(&mut self, ctx: &egui::Context) {
        let Some(mut pending) = self.windows_reconnect.take() else {
            return;
        };
        match &mut pending.state {
            WindowsReconnectState::WaitingDisconnect {
                tab_id,
                disconnected_at,
                deadline,
            } => {
                let tab_exists = self.sessions.iter().any(|t| t.id == *tab_id);
                if !tab_exists && disconnected_at.is_none() {
                    // 用户在等待期间手动关闭了该会话标签，取消自动重连
                    log::info!("Windows 会话自动重连已取消：原会话标签已关闭");
                    return;
                }
                if !tab_exists {
                    // 原会话已断开并关闭，等待被控端后台服务完成 worker 切换
                    if disconnected_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(800)) {
                        self.start_windows_reconnect(pending);
                    } else {
                        self.windows_reconnect = Some(pending);
                    }
                } else if Instant::now() >= *deadline {
                    self.push_toast(
                        "等待被控端切换 Windows 会话超时，请检查被控端服务后重试",
                        true,
                    );
                } else {
                    self.windows_reconnect = Some(pending);
                }
                return;
            }
            WindowsReconnectState::WaitingDelay { ready_at } => {
                if Instant::now() >= *ready_at {
                    self.start_windows_reconnect(pending);
                } else {
                    self.windows_reconnect = Some(pending);
                }
                return;
            }
            WindowsReconnectState::Connecting { rx } => match rx.try_recv() {
                Ok(Ok(session)) => {
                    let info = session.info().clone();
                    let id = self.allocate_session_id();
                    let mut view = SessionView::new(
                        session,
                        ctx,
                        self.cfg.keyboard_mode,
                        self.cfg.privacy_lock_input,
                        self.cfg.recording_directory(),
                        self.cfg.displays_as_individual_windows,
                        self.cfg.allow_monitor_switch_main_toolbar,
                        self.cfg.keyboard_shortcuts.clone(),
                        self.cfg.terminal_clipboard_write,
                        Vec::new(),
                        None,
                        id,
                    );
                    self.configure_session_toolbar(&mut view);
                    self.configure_session_display(&mut view);
                    if self.cfg.auto_record_outgoing {
                        view.auto_start_recording();
                    }
                    let action = windows_reconnect_action(&info, pending.target_sid);
                    log::info!(
                        "Windows 会话切换重连成功（第 {} 次尝试），目标会话 {}，处理动作 {:?}",
                        pending.attempts,
                        pending.target_sid,
                        action
                    );
                    self.add_session_tab(
                        ctx,
                        id,
                        view,
                        Some(pending.options.clone()),
                        pending.detached_window,
                    );
                    match action {
                        WindowsReconnectAction::AutoSelect => {
                            if let Some(tab) = self.sessions.iter().find(|t| t.id == id) {
                                if let Err(e) = tab.view.send_selected_sid(pending.target_sid) {
                                    self.push_toast(format!("选择会话失败：{e}"), true);
                                } else {
                                    self.push_toast("已重新连接到所选 Windows 会话", false);
                                }
                            }
                        }
                        WindowsReconnectAction::SwitchAgain => {
                            if pending.attempts >= 5 {
                                self.push_toast(
                                    "多次重试仍未能切换到所选 Windows 会话，请稍后手动重新连接",
                                    true,
                                );
                                return;
                            }
                            if let Some(tab) = self.sessions.iter().find(|t| t.id == id) {
                                if let Err(e) = tab.view.send_selected_sid(pending.target_sid) {
                                    self.push_toast(format!("选择会话失败：{e}"), true);
                                    return;
                                }
                            }
                            pending.attempts += 1;
                            pending.state = WindowsReconnectState::WaitingDisconnect {
                                tab_id: id,
                                disconnected_at: None,
                                deadline: Instant::now() + Duration::from_secs(5),
                            };
                            self.windows_reconnect = Some(pending);
                            self.push_toast("正在切换到所选 Windows 会话…", false);
                        }
                        WindowsReconnectAction::Continue => {}
                    }
                }
                Ok(Err(e)) => {
                    log::warn!(
                        "Windows 会话切换后自动重连失败（第 {} 次尝试）: {}",
                        pending.attempts,
                        e.zh_message()
                    );
                    if pending.attempts < 5 {
                        pending.attempts += 1;
                        pending.state = WindowsReconnectState::WaitingDelay {
                            ready_at: Instant::now() + Duration::from_millis(1500),
                        };
                        self.windows_reconnect = Some(pending);
                    } else {
                        self.push_toast(
                            format!("自动重连所选 Windows 会话失败：{}", e.zh_message()),
                            true,
                        );
                    }
                }
                Err(TryRecvError::Empty) => {
                    self.windows_reconnect = Some(pending);
                }
                Err(TryRecvError::Disconnected) => {
                    self.push_toast("Windows 会话自动重连线程异常退出", true);
                }
            },
        }
    }

    /// 启动 Windows 会话切换后的自动重连后台线程。
    fn start_windows_reconnect(&mut self, mut pending: WindowsSessionReconnect) {
        let opts = pending.options.clone();
        let (tx, rx) = mpsc::channel::<Result<ClientSession, ConnectError>>();
        let spawned = std::thread::Builder::new()
            .name("restdesk-windows-reconnect".to_string())
            .spawn(move || {
                let result = ClientSession::connect(opts);
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                log::info!(
                    "正在自动重连并切换到 Windows 会话 {}（第 {} 次尝试）",
                    pending.target_sid,
                    pending.attempts
                );
                pending.state = WindowsReconnectState::Connecting { rx };
                self.windows_reconnect = Some(pending);
            }
            Err(e) => {
                self.push_toast(format!("无法创建自动重连线程：{e}"), true);
            }
        }
    }

    /// 检查切换控制端反向回连线程的结果。
    pub(super) fn poll_switch_connect(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.switch_connecting else {
            return;
        };
        match pending.rx.try_recv() {
            Ok(Ok(session)) => {
                let info = session.info().clone();
                let peer_name = pending.peer_name.clone();
                log::info!(
                    "切换控制端回连成功（原控制方 {}）：{}（{}）",
                    peer_name,
                    info.hostname,
                    info.device_id
                );
                // 切换回连同样遵循身份固定（TOFU）：首次连接或一致时记录公钥，不匹配时连接阶段已拒绝
                let pubkey = session.host_identity_pub().to_string();
                if !info.device_id.is_empty()
                    && self
                        .cfg
                        .pinned_host_identities
                        .get(&info.device_id)
                        .map(String::as_str)
                        != Some(pubkey.as_str())
                {
                    self.cfg
                        .pinned_host_identities
                        .insert(info.device_id.clone(), pubkey);
                    if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                        log::warn!("保存被控端身份公钥失败: {e}");
                    }
                }
                self.switch_connecting = None;
                let id = self.allocate_session_id();
                let initial_port_forward_rules = if session.is_port_forward() {
                    let key = crate::config::AppConfig::port_forward_peer_key(
                        &info.device_id,
                        session.remote_addr(),
                    );
                    self.cfg.port_forward_rules(&key)
                } else {
                    Vec::new()
                };
                let mut view = SessionView::new(
                    session,
                    ctx,
                    self.cfg.keyboard_mode,
                    self.cfg.privacy_lock_input,
                    self.cfg.recording_directory(),
                    self.cfg.displays_as_individual_windows,
                    self.cfg.allow_monitor_switch_main_toolbar,
                    self.cfg.keyboard_shortcuts.clone(),
                    self.cfg.terminal_clipboard_write,
                    initial_port_forward_rules,
                    None,
                    id,
                );
                self.configure_session_toolbar(&mut view);
                self.configure_session_display(&mut view);
                if self.cfg.auto_record_outgoing {
                    view.auto_start_recording();
                }
                let detached_window = super::windows::should_open_in_new_window(
                    self.cfg.enable_open_new_connections_in_tabs,
                    info.conn_type,
                );
                self.add_session_tab(ctx, id, view, None, detached_window);
                self.push_toast("已切换控制端", false);
            }
            Ok(Err(e)) => {
                let msg = e.zh_message();
                log::warn!("切换控制端回连失败: {msg}");
                self.switch_connecting = None;
                self.push_toast(format!("切换控制端失败：{msg}"), true);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.switch_connecting = None;
                self.push_toast("切换控制端连接线程异常退出", true);
            }
        }
    }

    /// 对指定会话标签发起切换控制端：先在本机被控端登记一次性 UUID，再把请求发给被控端并结束该标签会话。
    ///
    /// `automatic` 为真表示响应对方下发的 SwitchBack（切回控制端），不弹确认框。
    pub(super) fn request_switch_sides_for(
        &mut self,
        ctx: &egui::Context,
        id: u64,
        automatic: bool,
    ) {
        let Some(index) = self.sessions.iter().position(|t| t.id == id) else {
            return;
        };
        let remote_device_id = self.sessions[index].view.device_id().to_string();
        let control_port = self.host_snapshot.control_port;
        if !self.host_snapshot.running || control_port == 0 {
            self.push_toast("本机被控端未运行，无法切换控制端", true);
            return;
        }
        let uuid = restdesk_protocol::generate_switch_uuid();
        if let Err(e) = self.host_register_switch_expect(&remote_device_id, &uuid) {
            self.push_toast(format!("切换控制端失败：{e}"), true);
            return;
        }
        match self.sessions[index]
            .view
            .send_switch_sides_request(&uuid, control_port)
        {
            Ok(()) => {
                self.close_session(ctx, id);
                self.push_toast(
                    if automatic {
                        "已收到切回请求，正在切换控制端…"
                    } else {
                        "已请求切换控制端，等待对方回连…"
                    },
                    false,
                );
            }
            Err(e) => self.push_toast(format!("切换控制端失败：{e}"), true),
        }
    }

    /// 检查后台连接线程的结果。
    pub(super) fn drain_connect_result(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.connecting else {
            return;
        };
        match pending.rx.try_recv() {
            Ok(Ok(session)) => {
                let info = session.info().clone();
                let encrypted = session.is_encrypted();
                let addr = pending.addr.clone();
                let rdp = pending.rdp.clone();
                let port_forward_auth = pending.port_forward_auth.clone();
                log::info!(
                    "已连接到 {}（{}）@ {}×{}，加密={}",
                    info.hostname,
                    info.device_id,
                    info.screen_width,
                    info.screen_height,
                    if encrypted { "开" } else { "关" }
                );
                // 写入最近连接并持久化
                self.cfg
                    .record_recent(&addr, &info.hostname, Self::now_ms());
                // 保存本次新授予的受信任设备令牌（30 天免 2FA）
                if let Some(grant) = session.trust_grant().cloned() {
                    if !info.device_id.is_empty() {
                        let now = Self::now_secs();
                        self.cfg.trust_tokens.retain(|_, g| g.expires_at > now);
                        self.cfg.trust_tokens.insert(info.device_id.clone(), grant);
                    }
                }
                // 首次连接按 TOFU 固定被控端身份公钥；已固定设备公钥变化会在握手阶段被直接拒绝
                if !info.device_id.is_empty() {
                    let pubkey = session.host_identity_pub().to_string();
                    if self
                        .cfg
                        .pinned_host_identities
                        .get(&info.device_id)
                        .map(String::as_str)
                        != Some(pubkey.as_str())
                    {
                        log::info!(
                            "已固定被控端 {} 的身份指纹 {}",
                            info.device_id,
                            session
                                .host_identity_fingerprint()
                                .unwrap_or_else(|| "未知".to_string())
                        );
                        self.cfg
                            .pinned_host_identities
                            .insert(info.device_id.clone(), pubkey);
                    }
                }
                // 参照 RustDesk peer option：记住该地址最近一次 RDP 端口/用户名与加密保存的密码
                if let Some(rdp) = &rdp {
                    self.cfg.set_rdp_settings(
                        &addr,
                        crate::config::RdpSettings {
                            port: rdp.port,
                            username: rdp.username.clone(),
                            password: rdp.password.clone(),
                        },
                    );
                }
                if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                    log::warn!("保存最近连接失败: {e}");
                }
                let reconnect_options = pending.reconnect_options.clone();
                self.connecting = None;
                self.connect_dialog = None;
                let id = self.allocate_session_id();
                let initial_port_forward_rules = if session.is_port_forward() && !session.is_rdp() {
                    let key = crate::config::AppConfig::port_forward_peer_key(
                        &info.device_id,
                        session.remote_addr(),
                    );
                    self.cfg.port_forward_rules(&key)
                } else {
                    Vec::new()
                };
                let mut view = SessionView::new(
                    session,
                    ctx,
                    self.cfg.keyboard_mode,
                    self.cfg.privacy_lock_input,
                    self.cfg.recording_directory(),
                    self.cfg.displays_as_individual_windows,
                    self.cfg.allow_monitor_switch_main_toolbar,
                    self.cfg.keyboard_shortcuts.clone(),
                    self.cfg.terminal_clipboard_write,
                    initial_port_forward_rules,
                    port_forward_auth,
                    id,
                );
                self.configure_session_toolbar(&mut view);
                self.configure_session_display(&mut view);
                if let Some(rdp) = rdp {
                    view.start_rdp(rdp.username, rdp.password);
                }
                if self.cfg.auto_record_outgoing {
                    view.auto_start_recording();
                }
                let detached_window = super::windows::should_open_in_new_window(
                    self.cfg.enable_open_new_connections_in_tabs,
                    info.conn_type,
                );
                self.add_session_tab(ctx, id, view, Some(reconnect_options), detached_window);
                if let Some(ws) = info.windows_sessions.as_ref()
                    && ws.sessions.len() > 1
                {
                    self.windows_session_dialog = Some(WindowsSessionDialog {
                        tab_id: id,
                        sessions: ws.sessions.clone(),
                        current_sid: ws.current_sid,
                    });
                }
            }
            Ok(Err(e)) => {
                log::warn!("连接失败: {e}");
                self.connecting = None;
                let msg = e.zh_message();
                if let Some(dialog) = &mut self.connect_dialog {
                    dialog.busy = false;
                    if matches!(
                        e,
                        ConnectError::Auth(AuthFail::TotpRequired | AuthFail::BadTotp)
                    ) {
                        dialog.totp_required = true;
                    }
                    dialog.error = Some(msg);
                } else {
                    self.push_toast(msg, true);
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.connecting = None;
                if let Some(dialog) = &mut self.connect_dialog {
                    dialog.busy = false;
                    dialog.error = Some("连接线程异常退出".to_string());
                }
            }
        }
    }

    /// 检查是否允许主动发起传出连接（仅被控模式禁止，切换控制端反向回连除外）。
    pub(super) fn ensure_can_connect_outgoing(&mut self) -> bool {
        if self.conn_mode.is_incoming_only() {
            self.push_toast("仅被控模式：不允许主动连接其他设备", true);
            false
        } else {
            true
        }
    }

    /// 参照 RustDesk `newSession`：开启新标签页且没有其他远程窗口时不检查重复；
    /// 关闭标签页选项或已有独立/非活动窗口时，优先聚焦同对端已有会话而不重复连接。
    fn try_focus_existing_from_dialog(
        &mut self,
        ctx: &egui::Context,
        dialog: &ConnectDialog,
    ) -> bool {
        let Ok(addr) = parse_target(dialog.addr.trim(), DEFAULT_CONTROL_PORT) else {
            return false;
        };
        let conn_type = if dialog.view_camera {
            restdesk_protocol::ConnType::ViewCamera
        } else if dialog.file_transfer {
            restdesk_protocol::ConnType::FileTransfer
        } else if dialog.terminal {
            restdesk_protocol::ConnType::Terminal
        } else if dialog.rdp {
            restdesk_protocol::ConnType::Rdp
        } else if dialog.port_forward {
            restdesk_protocol::ConnType::PortForward
        } else {
            restdesk_protocol::ConnType::Desktop
        };
        let open_in_tabs = self.cfg.enable_open_new_connections_in_tabs
            || conn_type != restdesk_protocol::ConnType::Desktop;
        let has_other_windows = self.sessions.iter().any(|t| t.detached_window)
            || !self.inactive_detached_windows.is_empty();
        if !super::windows::should_check_existing_session(open_in_tabs, has_other_windows) {
            return false;
        }
        let addr_text = addr.to_string();
        let Some(id) = self.find_existing_session(&addr_text, conn_type) else {
            return false;
        };
        if self.focus_existing_session(ctx, id) {
            self.push_toast("已切换到该设备的现有会话", false);
            true
        } else {
            false
        }
    }

    /// 提交连接对话框：解析地址并在后台线程连接（避免阻塞界面）。
    pub(super) fn submit_connect(&mut self, dialog: &mut ConnectDialog) {
        if self.conn_mode.is_incoming_only() {
            dialog.busy = false;
            dialog.error = Some("仅被控模式：不允许主动连接其他设备".to_string());
            return;
        }
        let addr_text = dialog.addr.trim();
        if addr_text.is_empty() {
            dialog.error = Some("请输入被控端地址（例如 192.168.1.20:21118）".to_string());
            return;
        }
        let addr = match parse_target(addr_text, DEFAULT_CONTROL_PORT) {
            Ok(a) => a,
            Err(msg) => {
                dialog.error = Some(msg);
                return;
            }
        };
        // 严禁本机连本机：拒绝回环地址与本机任一网卡地址
        let local_ips = discovery::local_ipv4_addresses();
        if let Err(msg) = validate_target_not_self(addr, &local_ips) {
            dialog.error = Some(msg);
            return;
        }
        let password = dialog.password.trim().to_string();
        let totp_code = dialog.totp_code.trim().to_string();
        // 被控端可设置为“点击同意”模式，此时无需输入密码，留空即可
        let client_name = format!("{} (RustDeskLocal)", self.hostname);
        let encryption = dialog.encryption;
        let view_camera = dialog.view_camera;
        let file_transfer = dialog.file_transfer;
        let terminal = dialog.terminal;
        let terminal_persistent = dialog.terminal_persistent;
        // 独立端口转发连接：登录时绑定唯一远端目标（参照 RustDesk Port Forward）
        let (port_forward_host, port_forward_port) = if dialog.port_forward {
            let port_text = dialog.port_forward_port.trim();
            let port = match port_text.parse::<u32>() {
                Ok(p) if (1..=65_535).contains(&p) => p,
                _ => {
                    dialog.error = Some("端口转发目标端口必须是 1-65535".to_string());
                    return;
                }
            };
            match restdesk_protocol::port_forward::normalize_target(
                dialog.port_forward_host.trim(),
                port,
            ) {
                Ok((host, port, _)) => (host, port),
                Err(msg) => {
                    dialog.error = Some(msg);
                    return;
                }
            }
        } else {
            (String::new(), 0)
        };
        let port_forward_flag = dialog.port_forward;
        if dialog.port_forward {
            dialog.port_forward_host = port_forward_host.clone();
        }
        // RDP 连接：协议上复用端口转发隧道，登录目标为被控端 localhost:<rdp_port>；
        // 本机连接成功后再监听临时回环端口并启动 mstsc（参照 RustDesk RDP 连接）
        let rdp_info = if dialog.rdp {
            let port = match dialog.rdp_port.trim().parse::<u32>() {
                Ok(p) if (1..=65_535).contains(&p) => p as u16,
                _ => {
                    dialog.error = Some("RDP 端口必须是 1-65535".to_string());
                    return;
                }
            };
            Some(RdpConnectInfo {
                port,
                username: dialog.rdp_username.trim().to_string(),
                password: dialog.rdp_password.clone(),
            })
        } else {
            None
        };
        let (port_forward_host, port_forward_port) = if let Some(rdp) = &rdp_info {
            (String::new(), u32::from(rdp.port))
        } else {
            (port_forward_host, port_forward_port)
        };
        let rdp_flag = rdp_info.is_some();
        // 已经与该地址建立过持久终端时，重连自动携带上次的终端服务编号以恢复原 shell；
        // 关闭“断线后保留终端会话”时不再恢复旧服务，并清理该地址的旧映射
        let terminal_service_id = if terminal && terminal_persistent {
            self.cfg.terminal_service_id(&addr.to_string())
        } else {
            if terminal && self.cfg.set_terminal_service(&addr.to_string(), "") {
                if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                    log::warn!("清理远程终端服务编号失败: {e}");
                }
            }
            String::new()
        };
        let client_device_id = self.cfg.device_id.clone();
        let now = Self::now_secs();
        let trust_tokens: std::collections::HashMap<String, restdesk_protocol::TrustGrant> = self
            .cfg
            .trust_tokens
            .iter()
            .filter(|(_, g)| g.expires_at > now)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let remember_device = dialog.remember_device;
        let pinned_host_identities = self.cfg.pinned_host_identities.clone();
        let video_codec_preference = self.cfg.video_codec_preference;
        let hardware_codec = self.cfg.hardware_codec;
        let i444 = self.cfg.i444;
        // 端口转发会话保存创建跨目标映射独立登录所需的连接参数模板
        let port_forward_auth = if port_forward_flag {
            Some(crate::session::port_forward::PortForwardAuthTemplate {
                addr,
                password: password.clone(),
                client_name: client_name.clone(),
                encryption,
                client_device_id: client_device_id.clone(),
                trust_tokens: trust_tokens.clone(),
                remember_device,
                pinned_host_identities: pinned_host_identities.clone(),
            })
        } else {
            None
        };
        let addr_text = addr.to_string();
        let mut opts = ConnectOptions::new(addr, password, client_name);
        opts.encryption = encryption;
        opts.totp_code = totp_code;
        opts.client_device_id = client_device_id;
        opts.trust_tokens = trust_tokens;
        opts.remember_device = remember_device;
        opts.pinned_host_identities = pinned_host_identities;
        // 桌面端默认启用视频编解码协商；自动偏好顺序 H.265 > H.264 > AV1 > VP9 > VP8，
        // 偏好与硬件编解码开关来自设置页，双方无共同格式时回退 JPEG
        opts.video_codecs_enabled = true;
        opts.hardware_codec_enabled = hardware_codec;
        opts.video_codec_preference = video_codec_preference;
        opts.prefer_i444 = i444;
        opts.conn_type = if view_camera {
            restdesk_protocol::ConnType::ViewCamera
        } else if file_transfer {
            restdesk_protocol::ConnType::FileTransfer
        } else if terminal {
            restdesk_protocol::ConnType::Terminal
        } else if rdp_flag {
            restdesk_protocol::ConnType::Rdp
        } else if port_forward_flag {
            restdesk_protocol::ConnType::PortForward
        } else {
            restdesk_protocol::ConnType::Desktop
        };
        opts.port_forward_host = port_forward_host;
        opts.port_forward_port = port_forward_port;
        opts.terminal_service_id = terminal_service_id;
        opts.terminal_persistent = terminal_persistent;
        let reconnect_options = opts.clone();
        let (tx, rx) = mpsc::channel::<Result<ClientSession, ConnectError>>();
        let spawned = std::thread::Builder::new()
            .name("restdesk-app-connect".to_string())
            .spawn(move || {
                let result = ClientSession::connect(opts);
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                log::info!("正在连接 {addr} …");
                self.connecting = Some(PendingConnect {
                    rx,
                    addr: addr_text,
                    rdp: rdp_info,
                    port_forward_auth,
                    reconnect_options,
                });
                dialog.busy = true;
                dialog.error = None;
            }
            Err(e) => {
                dialog.error = Some(format!("无法创建连接线程: {e}"));
            }
        }
    }

    /// 为某台设备打开连接对话框。
    pub(super) fn open_connect_dialog(&mut self, title: String, addr: String) {
        if !self.ensure_can_connect_outgoing() {
            return;
        }
        // 参照 RustDesk peer option：打开对话框时预填该地址上次保存的 RDP 设置
        let rdp = self.cfg.rdp_settings(&addr);
        self.connect_dialog = Some(ConnectDialog {
            title,
            addr,
            password: String::new(),
            totp_code: String::new(),
            totp_required: false,
            remember_device: true,
            encryption: self.cfg.encryption_mode,
            view_camera: false,
            file_transfer: false,
            terminal: false,
            terminal_persistent: true,
            port_forward: false,
            port_forward_host: "localhost".to_string(),
            port_forward_port: "3389".to_string(),
            rdp: false,
            rdp_port: rdp.port.to_string(),
            rdp_username: rdp.username,
            rdp_password: rdp.password,
            error: None,
            busy: false,
        });
    }

    /// 右键设备卡片选择「RDP」：打开连接对话框并预选 RDP 与已保存的 RDP 设置。
    pub(super) fn open_rdp_connect_dialog(&mut self, title: String, addr: String) {
        self.open_connect_dialog(title, addr);
        if let Some(dialog) = &mut self.connect_dialog {
            dialog.rdp = true;
            dialog.view_camera = false;
            dialog.file_transfer = false;
            dialog.terminal = false;
            dialog.port_forward = false;
        }
    }

    /// 右键设备卡片选择「RDP 设置…」：打开独立的 RDP 设置对话框。
    pub(super) fn open_rdp_settings_dialog(&mut self, title: String, addr: String) {
        let rdp = self.cfg.rdp_settings(&addr);
        self.rdp_settings_dialog = Some(RdpSettingsDialog {
            title,
            addr,
            port: rdp.port.to_string(),
            username: rdp.username,
            password: rdp.password,
            password_visible: false,
            error: None,
        });
    }

    /// 显示多 Windows 登录会话选择对话框（参照 RustDesk “Multiple Windows sessions found”）。
    /// 独立窗口会话的对话框在其自身窗口中绘制，主窗口只处理标签页会话。
    pub(super) fn show_windows_session_dialog(&mut self, ctx: &egui::Context) {
        if self.windows_session_dialog.as_ref().is_some_and(|dialog| {
            self.sessions
                .iter()
                .any(|tab| tab.id == dialog.tab_id && tab.detached_window)
        }) {
            return;
        }
        let Some(dialog) = self.windows_session_dialog.take() else {
            return;
        };
        let (chosen, keep) = windows_session_dialog_modal(ctx, &dialog);
        self.finish_windows_session_dialog(dialog, chosen, keep);
    }

    /// 处理 Windows 登录会话选择结果；`keep` 为真时保留对话框等待下次绘制。
    pub(super) fn finish_windows_session_dialog(
        &mut self,
        dialog: WindowsSessionDialog,
        chosen: Option<u32>,
        keep: bool,
    ) {
        if let Some(sid) = chosen {
            let reconnect_options = self
                .sessions
                .iter()
                .find(|t| t.id == dialog.tab_id)
                .and_then(|t| t.reconnect.clone());
            if let Some(tab) = self.sessions.iter().find(|t| t.id == dialog.tab_id) {
                if let Err(e) = tab.view.send_selected_sid(sid) {
                    self.push_toast(format!("选择会话失败：{e}"), true);
                } else if sid != dialog.current_sid {
                    if let Some(options) = reconnect_options {
                        self.windows_reconnect = Some(WindowsSessionReconnect {
                            options,
                            target_sid: sid,
                            attempts: 1,
                            detached_window: tab.detached_window,
                            state: WindowsReconnectState::WaitingDisconnect {
                                tab_id: dialog.tab_id,
                                disconnected_at: None,
                                deadline: Instant::now() + Duration::from_secs(5),
                            },
                        });
                        self.push_toast(
                            "已请求被控端切换到所选 Windows 会话，正在等待切换并自动重连…",
                            false,
                        );
                    } else {
                        self.push_toast("已请求被控端切换到所选会话，请稍后重新连接", false);
                    }
                }
            }
            return;
        }
        if keep {
            self.windows_session_dialog = Some(dialog);
        }
    }

    /// 独立的 RDP 设置对话框（参照 RustDesk peer 卡片右键菜单的「RDP Settings」）。
    pub(super) fn show_rdp_settings_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.rdp_settings_dialog.take() else {
            return;
        };
        // 0 = 保持打开，1 = 取消关闭，2 = 保存并关闭
        let mut outcome = 0u8;
        let modal = egui::Modal::new(Id::unique("restdesk-rdp-settings-dialog")).show(ctx, |ui| {
            ui.set_min_width(380.0);
            ui.heading("RDP 设置");
            ui.add_space(6.0);
            ui.label(theme::muted(format!("设备：{}", dialog.title)));
            ui.label(theme::muted(format!("地址：{}", dialog.addr)));
            ui.add_space(8.0);
            ui.label(RichText::new("端口").size(13.0));
            let enter_from_port = ui
                .add(
                    egui::TextEdit::singleline(&mut dialog.port)
                        .hint_text("3389")
                        .desired_width(f32::INFINITY),
                )
                .lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add_space(4.0);
            ui.label(RichText::new("用户名").size(13.0));
            ui.add(
                egui::TextEdit::singleline(&mut dialog.username)
                    .hint_text("可选")
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(4.0);
            ui.label(RichText::new("密码").size(13.0));
            ui.add(
                egui::TextEdit::singleline(&mut dialog.password)
                    .password(!dialog.password_visible)
                    .hint_text("可选")
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(4.0);
            ui.checkbox(&mut dialog.password_visible, "显示密码");
            if let Some(err) = &dialog.error {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("× {err}")).color(colors::DANGER));
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.add(theme::primary_button("保存")).clicked() || enter_from_port {
                        outcome = 2;
                    }
                    if ui.button("取消").clicked() {
                        outcome = 1;
                    }
                });
            });
        });
        if modal.should_close() {
            outcome = 1;
        }
        match outcome {
            1 => {}
            2 => {
                let port = match dialog.port.trim().parse::<u32>() {
                    Ok(p) if (1..=65_535).contains(&p) => p as u16,
                    _ => {
                        dialog.error = Some("RDP 端口必须是 1-65535".to_string());
                        self.rdp_settings_dialog = Some(dialog);
                        return;
                    }
                };
                let settings = crate::config::RdpSettings {
                    port,
                    username: dialog.username.trim().to_string(),
                    password: dialog.password.clone(),
                };
                let changed = self.cfg.set_rdp_settings(&dialog.addr, settings);
                if changed {
                    if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                        log::warn!("保存 RDP 设置失败: {e}");
                        self.push_toast(format!("保存 RDP 设置失败：{e}"), true);
                    } else {
                        self.push_toast("RDP 设置已保存", false);
                    }
                } else {
                    self.push_toast("RDP 设置已保存", false);
                }
            }
            _ => {
                self.rdp_settings_dialog = Some(dialog);
            }
        }
    }

    /// 连接对话框（模态窗口）。
    pub(super) fn show_connect_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.connect_dialog.take() else {
            return;
        };
        // 0 = 保持打开，1 = 取消关闭，2 = 提交连接
        let mut outcome = 0u8;
        let modal = egui::Modal::new(Id::unique("restdesk-connect-dialog")).show(ctx, |ui| {
            ui.set_min_width(430.0);
            ui.heading("连接到远程设备");
            ui.add_space(6.0);
            ui.label(theme::muted(format!("目标：{}", dialog.title)));
            ui.add_space(6.0);

            ui.label(RichText::new("设备地址").size(13.0));
            ui.add(
                egui::TextEdit::singleline(&mut dialog.addr)
                    .hint_text("IP:端口")
                    .desired_width(f32::INFINITY)
                    .interactive(!dialog.busy),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("访问密码").size(13.0));
                theme::help_icon(
                    ui,
                    "输入被控端的一次性密码或永久密码；被控端设为“点击同意”时可留空。",
                );
            });
            let pwd_edit = ui.add(
                egui::TextEdit::singleline(&mut dialog.password)
                    .password(true)
                    .hint_text("密码")
                    .desired_width(f32::INFINITY)
                    .interactive(!dialog.busy),
            );
            let enter_pressed = !dialog.busy
                && pwd_edit.lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if dialog.totp_required {
                ui.add_space(4.0);
                ui.label(RichText::new("双重认证验证码").size(13.0));
                ui.add(
                    egui::TextEdit::singleline(&mut dialog.totp_code)
                        .hint_text("6 位动态验证码")
                        .desired_width(f32::INFINITY)
                        .interactive(!dialog.busy),
                );
                ui.add_space(4.0);
                ui.add_enabled(
                    !dialog.busy,
                    egui::Checkbox::new(&mut dialog.remember_device, "记住此设备（30 天）"),
                );
            }
            let enter_pressed = enter_pressed
                || (!dialog.busy
                    && dialog.totp_required
                    && ui.input(|i| i.key_pressed(egui::Key::Enter)));

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let cam = ui
                    .add_enabled(
                        !dialog.busy,
                        egui::Checkbox::new(&mut dialog.view_camera, "查看摄像头"),
                    )
                    .on_hover_text("连接后仅查看被控端摄像头画面，不进入桌面控制");
                if cam.changed() && dialog.view_camera {
                    dialog.file_transfer = false;
                    dialog.terminal = false;
                    dialog.port_forward = false;
                    dialog.rdp = false;
                }
                let ft = ui.add_enabled(
                    !dialog.busy,
                    egui::Checkbox::new(&mut dialog.file_transfer, "传输文件"),
                );
                if ft.changed() && dialog.file_transfer {
                    dialog.view_camera = false;
                    dialog.terminal = false;
                    dialog.port_forward = false;
                    dialog.rdp = false;
                }
                let term = ui.add_enabled(
                    !dialog.busy,
                    egui::Checkbox::new(&mut dialog.terminal, "远程终端"),
                );
                if term.changed() && dialog.terminal {
                    dialog.view_camera = false;
                    dialog.file_transfer = false;
                    dialog.port_forward = false;
                    dialog.rdp = false;
                }
                let pf = ui
                    .add_enabled(
                        !dialog.busy,
                        egui::Checkbox::new(&mut dialog.port_forward, "端口转发"),
                    )
                    .on_hover_text("连接后仅建立端口转发隧道，不进入桌面控制");
                if pf.changed() && dialog.port_forward {
                    dialog.view_camera = false;
                    dialog.file_transfer = false;
                    dialog.terminal = false;
                    dialog.rdp = false;
                }
                let rdp = ui
                    .add_enabled(!dialog.busy, egui::Checkbox::new(&mut dialog.rdp, "RDP"))
                    .on_hover_text("通过被控端转发 RDP 端口并用本机 mstsc 打开（仅 Windows）");
                if rdp.changed() && dialog.rdp {
                    dialog.view_camera = false;
                    dialog.file_transfer = false;
                    dialog.terminal = false;
                    dialog.port_forward = false;
                }
                if dialog.terminal {
                    ui.add_enabled(
                        !dialog.busy,
                        egui::Checkbox::new(&mut dialog.terminal_persistent, "断线后保留终端会话"),
                    )
                    .on_hover_text("重新连接同一地址时恢复原 shell，并重放断线前的最近输出");
                }
            });
            if dialog.rdp {
                ui.add_space(4.0);
                ui.label(RichText::new("RDP 设置").size(13.0));
                ui.horizontal(|ui| {
                    ui.label("端口");
                    ui.add_enabled(
                        !dialog.busy,
                        egui::TextEdit::singleline(&mut dialog.rdp_port)
                            .hint_text("3389")
                            .desired_width(70.0),
                    );
                    ui.label("用户名");
                    ui.add_enabled(
                        !dialog.busy,
                        egui::TextEdit::singleline(&mut dialog.rdp_username)
                            .hint_text("可选")
                            .desired_width(130.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("密码");
                    ui.add_enabled(
                        !dialog.busy,
                        egui::TextEdit::singleline(&mut dialog.rdp_password)
                            .password(true)
                            .hint_text("可选")
                            .desired_width(130.0),
                    );
                });
            }
            if dialog.port_forward {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("转发目标").size(13.0));
                    ui.add_enabled(
                        !dialog.busy,
                        egui::TextEdit::singleline(&mut dialog.port_forward_host)
                            .hint_text("远端主机，留空为 localhost")
                            .desired_width(190.0),
                    );
                    ui.label(":");
                    ui.add_enabled(
                        !dialog.busy,
                        egui::TextEdit::singleline(&mut dialog.port_forward_port)
                            .hint_text("端口")
                            .desired_width(70.0),
                    );
                });
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("传输加密").size(13.0));
                theme::help_icon(
                    ui,
                    "任一方“强制”且另一方“关闭”时拒绝连接，其余情况按优先加密处理。",
                );
            });
            ui.add_enabled_ui(!dialog.busy, |ui| {
                ui.horizontal(|ui| {
                    ui.radio_value(&mut dialog.encryption, EncryptionMode::Off, "关闭");
                    ui.radio_value(
                        &mut dialog.encryption,
                        EncryptionMode::Preferred,
                        "优先加密",
                    );
                    ui.radio_value(&mut dialog.encryption, EncryptionMode::Required, "强制加密");
                });
            });

            if let Some(err) = &dialog.error {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("× {err}")).color(colors::DANGER));
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if dialog.busy {
                        ui.label(theme::muted("正在连接…"));
                        ui.add(egui::Spinner::new());
                    } else {
                        if ui.add(theme::primary_button("连接")).clicked() || enter_pressed {
                            outcome = 2;
                        }
                        if ui.button("取消").clicked() {
                            outcome = 1;
                        }
                    }
                });
            });
        });
        // 点击遮罩或按 Esc 关闭（连接进行中时不响应）
        if modal.should_close() && !dialog.busy {
            outcome = 1;
        }

        match outcome {
            1 => {
                // 用户取消：关闭对话框
            }
            2 => {
                if !self.try_focus_existing_from_dialog(ctx, &dialog) {
                    self.submit_connect(&mut dialog);
                    self.connect_dialog = Some(dialog);
                }
            }
            _ => {
                self.connect_dialog = Some(dialog);
            }
        }
    }
}
