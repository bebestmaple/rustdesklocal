use super::*;

use crate::config;
use crate::infra::service::ipc::PendingSwitchView;
use crate::infra::service::{self, HostSnapshot};

use std::net::SocketAddr;
use std::sync::mpsc::TryRecvError;
use std::thread;

use restdesk_protocol::{PermissionKind, TrustedClient};

impl RustDeskLocalApp {
    /// 是否处于后台服务模式。
    pub(super) fn service_mode(&self) -> bool {
        self.service_client.is_some()
    }

    /// 刷新统一的被控端状态快照（服务模式通过 IPC 拉取，本地模式从内存构建）。
    pub(super) fn refresh_host_snapshot(&mut self, force: bool) {
        if !force && self.last_host_poll.elapsed() < Duration::from_millis(200) {
            return;
        }
        self.last_host_poll = Instant::now();
        let snapshot = if let Some(client) = &self.service_client {
            match client.poll() {
                Ok(s) => s,
                Err(e) => {
                    // 后台服务暂不可用：保留设备码等稳定信息，但清空活动态与一次性事件
                    let mut s = self.host_snapshot.clone();
                    s.service_mode = true;
                    s.running = false;
                    s.error = Some(format!("后台服务未就绪：{e}"));
                    s.active = None;
                    s.pending_approval = None;
                    s.pending_voice_call = None;
                    s.voice_call_active = false;
                    s.chat_entries.clear();
                    s.pending_trusted_clients.clear();
                    s.pending_switch = None;
                    s
                }
            }
        } else {
            self.build_local_snapshot()
        };
        self.consume_snapshot_events(&snapshot);
        self.host_snapshot = snapshot;
    }

    /// 本地模式：从进程内被控端与发现设备簿构建快照，并取出一次性事件。
    fn build_local_snapshot(&mut self) -> HostSnapshot {
        let mut snap = HostSnapshot {
            service_mode: false,
            device_id: self.cfg.device_id.clone(),
            hostname: self.hostname.clone(),
            control_port: self.cfg.control_port,
            permanent_password: self.cfg.fixed_password.clone(),
            verification_method: self.cfg.verification_method,
            approval_mode: self.cfg.approval_mode,
            receive_dir: service::local_receive_dir().display().to_string(),
            discovery_enabled: self.cfg.discovery_enabled,
            discovery_running: self.discovery.is_some(),
            discovery_udp_port: self.cfg.discovery_port,
            devices: service::device_views(&self.book),
            ..HostSnapshot::default()
        };
        if let Some(svc) = &self.host {
            service::fill_snapshot_from_service(&mut snap, svc, false);
            let st = svc.state();
            snap.chat_entries = service::chat_entry_views(st.take_chat_entries());
            snap.pending_trusted_clients = st.take_pending_trusted_clients();
        } else {
            snap.running = false;
            snap.error = self.host_error.clone();
        }
        snap
    }

    /// 处理快照携带的一次性事件：聊天记录与受信任设备。
    fn consume_snapshot_events(&mut self, snapshot: &HostSnapshot) {
        if !snapshot.chat_entries.is_empty() {
            if snapshot.chat_entries.iter().any(|e| e.from_controller) {
                self.host_chat_open = true;
            }
            self.host_chat_log
                .extend(snapshot.chat_entries.iter().cloned());
            if self.host_chat_log.len() > 500 {
                let drop_n = self.host_chat_log.len() - 500;
                self.host_chat_log.drain(..drop_n);
            }
        }
        if !snapshot.pending_trusted_clients.is_empty() {
            let mut changed = false;
            for rec in &snapshot.pending_trusted_clients {
                self.cfg
                    .trusted_clients
                    .retain(|c| c.device_id != rec.device_id);
                self.cfg.trusted_clients.push(rec.clone());
                changed = true;
            }
            if changed {
                let now = Self::now_secs();
                self.cfg.trusted_clients.retain(|c| c.expires_at > now);
                if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                    log::warn!("保存受信任设备失败: {e}");
                }
            }
        }
        if let Some(req) = &snapshot.pending_switch {
            self.start_switch_connect(req.clone());
        }
    }

    /// 收到对端切换控制端请求后，后台反向连接对方并自动打开发起方桌面会话。
    fn start_switch_connect(&mut self, req: PendingSwitchView) {
        if self.switch_connecting.is_some() {
            log::warn!("正在切换控制端，忽略新的切换回连请求");
            return;
        }
        let mut opts = match build_switch_connect_options(
            &req,
            &self.hostname,
            &self.cfg.device_id,
            self.cfg.pinned_host_identities.clone(),
        ) {
            Ok(o) => o,
            Err(msg) => {
                log::warn!("切换控制端失败：{msg}");
                self.push_toast(msg, true);
                return;
            }
        };
        // 切换回连沿用本机主控端的编解码器偏好与硬件开关
        opts.hardware_codec_enabled = self.cfg.hardware_codec;
        opts.video_codec_preference = self.cfg.video_codec_preference;
        opts.prefer_i444 = self.cfg.i444;
        let peer_name = req.peer_name.clone();
        let (tx, rx) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("restdesk-app-switch-connect".to_string())
            .spawn(move || {
                let result = ClientSession::connect(opts);
                let _ = tx.send(result);
            });
        match spawned {
            Ok(_) => {
                log::info!("正在回连 {} 以切换控制端…", req.target_addr);
                self.switch_connecting = Some(PendingSwitchConnect { rx, peer_name });
            }
            Err(e) => {
                log::warn!("创建切换控制端连接线程失败: {e}");
                self.push_toast(format!("切换控制端失败：{e}"), true);
            }
        }
    }

    /// 轮询后台服务安装/卸载结果，并定期刷新服务状态。
    pub(super) fn poll_service_status(&mut self) {
        if let Some(rx) = &self.service_action_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.service_action_rx = None;
                    self.service_busy = false;
                    self.service_state = service::query_state();
                    self.service_installed = self.service_state != ServiceState::NotInstalled;
                    self.service_state_checked_at = Instant::now();
                    match result {
                        Ok(ServiceOutcome::Installed) => {
                            self.switch_to_service_mode();
                            self.settings_message =
                                Some(("后台服务已安装并启用".to_string(), false));
                            self.push_toast("后台服务已安装", false);
                        }
                        Ok(ServiceOutcome::Uninstalled) => {
                            if self.service_client.is_some() {
                                self.switch_to_local_mode();
                                self.settings_message =
                                    Some(("后台服务已卸载，已切回本地模式".to_string(), false));
                            } else {
                                self.settings_message = Some(("后台服务已卸载".to_string(), false));
                            }
                            self.push_toast("后台服务已卸载", false);
                        }
                        Err(e) => {
                            log::warn!("后台服务操作失败: {e}");
                            // 安装前已暂停本地被控端以让出控制端口；失败或取消时恢复本地模式
                            if self.service_client.is_none() && self.host.is_none() {
                                self.start_host();
                                if self.cfg.discovery_enabled {
                                    self.start_discovery();
                                } else {
                                    self.stop_local_discovery();
                                }
                            }
                            self.settings_message = Some((format!("后台服务操作失败：{e}"), true));
                            self.push_toast("后台服务操作失败", true);
                        }
                    }
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.service_action_rx = None;
                    self.service_busy = false;
                }
            }
        }
        if self.service_state_checked_at.elapsed() >= Duration::from_secs(2) {
            self.service_state_checked_at = Instant::now();
            self.service_state = service::query_state();
            self.service_installed = self.service_state != ServiceState::NotInstalled;
        }
    }

    /// 发起后台服务安装或卸载（通过 UAC 提权，在后台线程等待结果）。
    pub(super) fn start_service_action(&mut self, install: bool) {
        if self.service_busy {
            return;
        }
        if install {
            if let Err(e) = self.cfg.save_scoped(&self.cfg_path, self.cfg_scope) {
                self.settings_message = Some((format!("保存配置失败：{e}"), true));
                return;
            }
        }
        let args: Vec<String> = if install {
            // 先让出控制端口与发现端口，避免后台服务拉起 worker 时端口冲突
            if self.service_client.is_none() {
                self.stop_local_discovery();
                self.stop_local_host();
            }
            vec![
                "--install-service".to_string(),
                "--from-config".to_string(),
                self.cfg_path.display().to_string(),
            ]
        } else {
            vec!["--uninstall-service".to_string()]
        };
        let elevated = service::win::run_elevated_async(&args);
        let (tx, rx) = mpsc::channel();
        self.service_action_rx = Some(rx);
        self.service_busy = true;
        let spawned = thread::Builder::new()
            .name("restdesk-service-action".to_string())
            .spawn(move || {
                let result = match elevated.recv() {
                    Ok(Ok(())) => Ok(if install {
                        ServiceOutcome::Installed
                    } else {
                        ServiceOutcome::Uninstalled
                    }),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err("管理员操作线程异常退出".to_string()),
                };
                let _ = tx.send(result);
            });
        if let Err(e) = spawned {
            self.service_action_rx = None;
            self.service_busy = false;
            self.settings_message = Some((format!("启动管理员操作线程失败：{e}"), true));
        }
    }

    /// 安装成功后切换到服务模式（与 worker 共用共享配置）。
    fn switch_to_service_mode(&mut self) {
        self.stop_local_discovery();
        self.stop_local_host();
        self.cfg_scope = SecretScope::Machine;
        self.cfg_path = config::service_config_path();
        self.cfg = AppConfig::load_scoped(&self.cfg_path, SecretScope::Machine);
        self.service_client = Some(ServiceHostClient::new());
        self.service_installed = true;
        self.service_state = service::query_state();
        self.book = Arc::new(DeviceBook::new());
        self.host_snapshot = HostSnapshot::default();
        self.last_host_poll = Instant::now() - Duration::from_secs(1);
        self.refresh_host_snapshot(true);
    }

    /// 卸载成功后切回本地模式（把共享配置带回用户作用域并恢复本地被控端）。
    fn switch_to_local_mode(&mut self) {
        self.service_client = None;
        self.service_installed = service::is_installed();
        self.service_state = service::query_state();
        let user_path = config::config_path();
        let svc_path = config::service_config_path();
        if svc_path.exists() {
            let cfg = AppConfig::load_scoped(&svc_path, SecretScope::Machine);
            if let Err(e) = cfg.save_scoped(&user_path, SecretScope::User) {
                log::warn!("写回本地配置失败: {e}");
            }
            self.cfg = cfg;
        }
        self.cfg_path = user_path;
        self.cfg_scope = SecretScope::User;
        self.host_snapshot = HostSnapshot::default();
        self.start_host();
        if self.cfg.discovery_enabled {
            self.start_discovery();
        } else {
            self.stop_local_discovery();
        }
        self.last_host_poll = Instant::now() - Duration::from_secs(1);
        self.refresh_host_snapshot(true);
    }

    /// 停止本地发现服务（幂等）。
    pub(super) fn stop_local_discovery(&mut self) {
        if let Some(mut d) = self.discovery.take() {
            d.stop();
        }
        self.book = Arc::new(DeviceBook::new());
    }

    /// 停止本地被控端（幂等）。
    pub(super) fn stop_local_host(&mut self) {
        if let Some(mut h) = self.host.take() {
            h.stop();
        }
    }

    // ============================== 被控端命令（统一本地/服务模式） ==============================

    /// 轮换一次性密码。
    pub(super) fn host_refresh_password(&mut self) -> Result<(), String> {
        let res = if let Some(c) = &self.service_client {
            c.refresh_password()
        } else if let Some(h) = &self.host {
            h.state().refresh_password();
            Ok(())
        } else {
            Err("被控端未启动".to_string())
        };
        if res.is_ok() {
            self.refresh_host_snapshot(true);
        }
        res
    }

    /// 暂停/恢复接受新连接。
    pub(super) fn host_set_paused(&mut self, paused: bool) -> Result<(), String> {
        let res = if let Some(c) = &self.service_client {
            c.set_paused(paused)
        } else if let Some(h) = &self.host {
            h.state().set_paused(paused);
            self.sync_discovery();
            Ok(())
        } else {
            Err("被控端未启动".to_string())
        };
        if res.is_ok() {
            self.refresh_host_snapshot(true);
        }
        res
    }

    /// 响应连接审批请求。
    pub(super) fn host_respond_approval(
        &mut self,
        token: u64,
        accept: bool,
    ) -> Result<bool, String> {
        let res = if let Some(c) = &self.service_client {
            c.respond_approval(token, accept)
        } else if let Some(h) = &self.host {
            Ok(h.state().respond_approval(token, accept))
        } else {
            Ok(false)
        };
        self.refresh_host_snapshot(true);
        res
    }

    /// 接听/拒绝主控端语音通话请求。
    pub(super) fn host_respond_voice_call(&mut self, accept: bool) -> Result<bool, String> {
        let res = if let Some(c) = &self.service_client {
            c.respond_voice_call(accept)
        } else if let Some(h) = &self.host {
            Ok(h.state().respond_voice_call(accept))
        } else {
            Ok(false)
        };
        self.refresh_host_snapshot(true);
        res
    }

    /// 实时切换当前会话权限。
    pub(super) fn host_set_active_permission(
        &mut self,
        kind: PermissionKind,
        enabled: bool,
    ) -> Result<bool, String> {
        let res = if let Some(c) = &self.service_client {
            c.set_active_permission(kind, enabled)
        } else if let Some(h) = &self.host {
            Ok(h.state().set_active_permission(kind, enabled))
        } else {
            Ok(false)
        };
        self.refresh_host_snapshot(true);
        res
    }

    /// 向当前远程会话发送聊天消息。
    pub(super) fn host_send_chat(&mut self, text: &str) -> Result<(), String> {
        let res = if let Some(c) = &self.service_client {
            c.send_chat(text)
        } else if let Some(h) = &self.host {
            h.state().send_chat(text).map(|_| ())
        } else {
            Err("被控端未启动".to_string())
        };
        if res.is_ok() {
            self.refresh_host_snapshot(true);
        }
        res
    }

    /// 更新受信任设备列表（本地模式直接热更新；服务模式由配置重载生效）。
    pub(super) fn host_set_trusted_clients(&mut self, list: Vec<TrustedClient>) {
        if let Some(h) = &self.host {
            h.state().set_trusted_clients(list);
        }
    }

    /// 服务模式下通知 worker 重新加载共享配置（本地模式无操作）。
    pub(super) fn host_reload_config(&mut self) -> Result<(), String> {
        let res = if let Some(c) = &self.service_client {
            c.reload_config()
        } else {
            Ok(())
        };
        if res.is_ok() {
            self.refresh_host_snapshot(true);
        }
        res
    }

    /// 主动发送一次局域网发现查询。
    pub(super) fn host_discover_refresh(&mut self) -> Result<usize, String> {
        if let Some(c) = &self.service_client {
            c.discover_refresh()
        } else if let Some(d) = &self.discovery {
            Ok(d.query())
        } else {
            Err("局域网发现服务未启动".to_string())
        }
    }

    /// 添加单播发现目标。
    pub(super) fn host_discover_add_target(&mut self, addr: SocketAddr) -> Result<(), String> {
        if let Some(c) = &self.service_client {
            c.discover_add_target(&addr.to_string())
        } else if let Some(d) = &self.discovery {
            d.add_target(addr);
            Ok(())
        } else {
            Err("局域网发现服务未启动".to_string())
        }
    }

    /// 登记切换控制端期望（等待对端携带一次性 UUID 回连）。
    pub(super) fn host_register_switch_expect(
        &mut self,
        peer_device_id: &str,
        uuid: &str,
    ) -> Result<(), String> {
        if let Some(c) = &self.service_client {
            c.register_switch_expect(peer_device_id, uuid)
        } else if let Some(h) = &self.host {
            h.state().register_switch_expect(peer_device_id, uuid)
        } else {
            Err("被控端未启动".to_string())
        }
    }

    /// 在通过切换回连建立的被控会话中，向新控制端发送一次切回控制端请求。
    pub(super) fn host_send_switch_back(&mut self) -> Result<(), String> {
        if let Some(c) = &self.service_client {
            c.send_switch_back()
        } else if let Some(h) = &self.host {
            h.state().send_switch_back()
        } else {
            Err("被控端未启动".to_string())
        }
    }
}

/// 根据服务/本地快照中的待回连任务构造主控端连接参数。
///
/// 回连必须携带一次性 UUID 且不填写密码（由被控端按 UUID 校验放行），同时沿用设备码身份固定表。
pub(crate) fn build_switch_connect_options(
    req: &PendingSwitchView,
    hostname: &str,
    device_id: &str,
    pinned_host_identities: std::collections::HashMap<String, String>,
) -> Result<ConnectOptions, String> {
    let addr: SocketAddr = req
        .target_addr
        .parse()
        .map_err(|e| format!("切换控制端失败：回连地址无效（{e}）"))?;
    let mut opts = ConnectOptions::new(addr, "", format!("{hostname} (RustDeskLocal)"));
    opts.client_device_id = device_id.to_string();
    opts.switch_uuid = req.uuid.clone();
    opts.pinned_host_identities = pinned_host_identities;
    opts.video_codecs_enabled = true;
    Ok(opts)
}
