use super::*;

impl SessionView {
    /// 是否启用了“在独立窗口中显示每个显示器”。
    pub fn displays_as_individual_windows(&self) -> bool {
        self.displays_as_individual_windows
    }

    /// 可单独打开的显示器数量（不含“全部显示器”合并项）。
    pub(super) fn real_display_count(&self) -> usize {
        self.displays
            .iter()
            .filter(|d| d.index != restdesk_protocol::ALL_DISPLAYS_INDEX)
            .count()
    }

    /// 独立显示器窗口在会话内的输入窗口标识（主窗口固定为 0）。
    pub(super) fn detached_window_key(display_index: u32) -> u64 {
        u64::from(display_index) + 1
    }

    /// 独立显示器窗口对应的 egui 视口 ID（加入会话实例 id，避免多会话同显示器序号冲突）。
    fn detached_viewport_id_for(instance_id: u64, display_index: u32) -> egui::ViewportId {
        egui::ViewportId::from_hash_of(("restdesk-local-display", instance_id, display_index))
    }

    /// 当前会话独立显示器窗口对应的 egui 视口 ID。
    pub(super) fn detached_viewport_id(&self, display_index: u32) -> egui::ViewportId {
        Self::detached_viewport_id_for(self.instance_id, display_index)
    }

    /// 设置是否“在独立窗口中显示每个显示器”（参照 RustDesk）。
    ///
    /// 开启后不会立即改变画面，等用户从显示器下拉框选择显示器时再打开独立窗口；
    /// 关闭时会关闭所有独立窗口，并在主窗口仍显示合并画面时切回其原显示器。
    pub(super) fn set_displays_as_individual_windows(&mut self, enabled: bool) {
        if self.view_camera || self.displays_as_individual_windows == enabled {
            return;
        }
        self.displays_as_individual_windows = enabled;
        if enabled {
            return;
        }
        if self.input_owner.is_some_and(|key| key != 0) {
            self.release_all();
            self.input_owner = None;
        }
        let detached = std::mem::take(&mut self.detached_displays);
        for display_index in detached {
            self.egui_ctx.send_viewport_cmd_to(
                self.detached_viewport_id(display_index),
                egui::ViewportCommand::Close,
            );
            self.detached_fullscreen.remove(&display_index);
            self.held_buttons
                .remove(&Self::detached_window_key(display_index));
        }
        if self.current_display == restdesk_protocol::ALL_DISPLAYS_INDEX
            && self.main_display != restdesk_protocol::ALL_DISPLAYS_INDEX
        {
            self.request_display(self.main_display);
        }
    }

    /// 处理显示器下拉框选择。
    ///
    /// 独立窗口模式下选择单个显示器会为它打开（或聚焦）独立窗口，并确保被控端
    /// 采集“全部显示器”合并画面供各窗口裁剪；选择“全部显示器”仍由主窗口整屏显示。
    pub(super) fn select_display(&mut self, ctx: &egui::Context, index: u32) {
        self.reset_remote_scroll();
        if self.view_camera {
            self.request_display(index);
            return;
        }
        if self.displays_as_individual_windows && index != restdesk_protocol::ALL_DISPLAYS_INDEX {
            if self.detached_displays.contains(&index) {
                ctx.send_viewport_cmd_to(
                    self.detached_viewport_id(index),
                    egui::ViewportCommand::Focus,
                );
            } else {
                self.detached_displays.push(index);
                self.detached_displays.sort_unstable();
            }
            if self.current_display != restdesk_protocol::ALL_DISPLAYS_INDEX {
                self.request_display(restdesk_protocol::ALL_DISPLAYS_INDEX);
            }
            return;
        }
        self.main_display = index;
        self.request_display(index);
    }

    /// 根据当前会话状态计算主窗口画布视图（独立窗口模式下从合并画面裁剪主窗口负责的显示器）。
    pub(super) fn main_canvas_view(&self) -> RemoteCanvasView {
        let (fw, fh) = self.texture_size;
        if !self.view_camera && self.current_display == restdesk_protocol::ALL_DISPLAYS_INDEX {
            if let Some(merged) = self
                .displays
                .iter()
                .find(|d| d.index == restdesk_protocol::ALL_DISPLAYS_INDEX)
                .filter(|d| d.width > 0 && d.height > 0)
            {
                if self.main_display != restdesk_protocol::ALL_DISPLAYS_INDEX
                    && let Some(crop) = display_crop_in_merged(&self.displays, self.main_display)
                {
                    return cropped_canvas_view(merged, crop);
                }
                return RemoteCanvasView {
                    uv: Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    view_w: merged.width,
                    view_h: merged.height,
                    offset_x: 0,
                    offset_y: 0,
                };
            }
        }
        if let Some(display) = self
            .displays
            .iter()
            .find(|d| d.index == self.current_display)
            && display.width > 0
            && display.height > 0
        {
            return RemoteCanvasView {
                uv: Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                view_w: display.width,
                view_h: display.height,
                offset_x: 0,
                offset_y: 0,
            };
        }
        RemoteCanvasView::full(fw, fh)
    }

    /// 独立显示器窗口的画布视图；被控端尚未切到合并画面时返回 `None`（窗口先显示空白等待）。
    pub(super) fn detached_canvas_view(&self, display_index: u32) -> Option<RemoteCanvasView> {
        if self.current_display != restdesk_protocol::ALL_DISPLAYS_INDEX {
            return None;
        }
        let merged = self
            .displays
            .iter()
            .find(|d| d.index == restdesk_protocol::ALL_DISPLAYS_INDEX)
            .filter(|d| d.width > 0 && d.height > 0)?;
        let crop = display_crop_in_merged(&self.displays, display_index)?;
        Some(cropped_canvas_view(merged, crop))
    }

    /// 绘制所有已打开的独立显示器窗口，并处理窗口关闭。
    pub(crate) fn show_detached_windows(&mut self, ctx: &egui::Context) {
        if !self.displays_as_individual_windows
            || self.view_camera
            || self.detached_displays.is_empty()
        {
            return;
        }
        let targets = self.detached_displays.clone();
        let mut closed: Vec<u32> = Vec::new();
        for display_index in targets {
            let Some(display) = self
                .displays
                .iter()
                .find(|d| d.index == display_index)
                .cloned()
            else {
                closed.push(display_index);
                continue;
            };
            let title = format!(
                "{} - {} - RustDeskLocal",
                display_label(&display),
                self.info.hostname
            );
            let size = egui::vec2(
                (display.width as f32).clamp(320.0, 3840.0),
                (display.height as f32).clamp(200.0, 2160.0),
            );
            let builder = egui::ViewportBuilder::default()
                .with_title(title)
                .with_inner_size(size)
                .with_min_inner_size([320.0, 200.0]);
            let viewport_id = self.detached_viewport_id(display_index);
            let keep = ctx.show_viewport_immediate(viewport_id, builder, |ui, _class| {
                if ui.input(|i| i.viewport().close_requested()) {
                    return false;
                }
                let view = self.detached_canvas_view(display_index);
                egui::CentralPanel::default()
                    .frame(Frame::NONE.fill(colors::CANVAS))
                    .show(ui, |ui| {
                        let window_key = Self::detached_window_key(display_index);
                        let instance_id = self.instance_id;
                        ui.push_id(("restdesk-remote-canvas", instance_id, window_key), |ui| {
                            self.show_remote_canvas_contents(
                                ui,
                                window_key,
                                view,
                                Some(display_index),
                                None,
                            );
                        });
                    });
                true
            });
            if !keep {
                closed.push(display_index);
            }
        }
        if closed.is_empty() {
            return;
        }
        for display_index in closed {
            let window_key = Self::detached_window_key(display_index);
            if self.input_owner == Some(window_key) {
                self.release_all();
                self.input_owner = None;
            }
            self.detached_displays.retain(|&d| d != display_index);
            self.detached_fullscreen.remove(&display_index);
            self.held_buttons.remove(&window_key);
            ctx.send_viewport_cmd_to(
                self.detached_viewport_id(display_index),
                egui::ViewportCommand::Close,
            );
        }
        if self.displays_as_individual_windows
            && self.current_display == restdesk_protocol::ALL_DISPLAYS_INDEX
            && self.main_display != restdesk_protocol::ALL_DISPLAYS_INDEX
            && self.detached_displays.is_empty()
        {
            self.request_display(self.main_display);
        }
    }
}

/// 把合并画面中的单显示器区域转换为画布视图参数。
fn cropped_canvas_view(merged: &DisplayInfo, crop: DisplayCrop) -> RemoteCanvasView {
    let mw = merged.width.max(1) as f32;
    let mh = merged.height.max(1) as f32;
    let min = Pos2::new(crop.x as f32 / mw, crop.y as f32 / mh);
    let max = Pos2::new(
        (crop.x + crop.width) as f32 / mw,
        (crop.y + crop.height) as f32 / mh,
    );
    RemoteCanvasView {
        uv: Rect::from_min_max(min, max),
        view_w: crop.width,
        view_h: crop.height,
        offset_x: crop.x as i32,
        offset_y: crop.y as i32,
    }
}

impl Drop for SessionView {
    fn drop(&mut self) {
        // 会话结束（断开、异常关闭或应用退出）时一并关闭所有独立显示器窗口
        let instance_id = self.instance_id;
        for display_index in self.detached_displays.drain(..) {
            self.egui_ctx.send_viewport_cmd_to(
                Self::detached_viewport_id_for(instance_id, display_index),
                egui::ViewportCommand::Close,
            );
        }
    }
}
