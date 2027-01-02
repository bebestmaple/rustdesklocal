use super::*;

impl SessionView {
    /// 更新指定会话窗口的滚动偏移并计算画面显示矩形与滚动条布局。
    ///
    /// 仅在原始比例或自定义比例且画面溢出画布时生效：滚动条模式处理轨道/滑块拖动与点击，
    /// 边缘滚动模式在指针进入内区激活后按靠近边缘的深度持续滚动。
    pub(super) fn update_remote_scroll_and_layout(
        &mut self,
        ui: &mut egui::Ui,
        canvas_rect: Rect,
        window_key: u64,
        frame_w: u32,
        frame_h: u32,
        hover_pointer: Option<Pos2>,
    ) -> (Rect, Option<(Rect, Rect, Rect, Rect)>) {
        let ppp = ui.ctx().pixels_per_point();
        let stored_scroll = self
            .scroll_offsets
            .get(&window_key)
            .copied()
            .unwrap_or_default();
        let (_, max_scroll) = layout_remote_image(
            canvas_rect,
            frame_w,
            frame_h,
            self.view_style,
            self.custom_scale_percent,
            self.scroll_style,
            ppp,
            egui::Vec2::ZERO,
        );
        let overflow = max_scroll.x > 0.5 || max_scroll.y > 0.5;
        if window_key == 0 {
            self.image_overflow = overflow;
        }
        let mut scroll = stored_scroll;
        let mut bar_layouts = None;
        if matches!(
            self.view_style,
            RemoteViewStyle::Original | RemoteViewStyle::Custom
        ) && overflow
        {
            match self.scroll_style {
                RemoteScrollStyle::Bar => {
                    if let Some((v_track, v_thumb, h_track, h_thumb)) =
                        remote_scrollbar_layout(canvas_rect, max_scroll, scroll)
                    {
                        let base_id = ui
                            .scope_id()
                            .with(("restdesk-remote-scrollbar", window_key));
                        if v_track != Rect::NOTHING {
                            let res = ui.interact(
                                v_track,
                                base_id.with("v"),
                                egui::Sense::click_and_drag(),
                            );
                            let denom = (v_track.height() - v_thumb.height()).max(1.0);
                            if res.dragged() {
                                scroll.y = (scroll.y + res.drag_delta().y * max_scroll.y / denom)
                                    .clamp(0.0, max_scroll.y);
                            }
                            if res.clicked()
                                && let Some(p) = res.interact_pointer_pos()
                            {
                                let f = ((p.y - v_track.top() - v_thumb.height() * 0.5) / denom)
                                    .clamp(0.0, 1.0);
                                scroll.y = f * max_scroll.y;
                            }
                        }
                        if h_track != Rect::NOTHING {
                            let res = ui.interact(
                                h_track,
                                base_id.with("h"),
                                egui::Sense::click_and_drag(),
                            );
                            let denom = (h_track.width() - h_thumb.width()).max(1.0);
                            if res.dragged() {
                                scroll.x = (scroll.x + res.drag_delta().x * max_scroll.x / denom)
                                    .clamp(0.0, max_scroll.x);
                            }
                            if res.clicked()
                                && let Some(p) = res.interact_pointer_pos()
                            {
                                let f = ((p.x - h_track.left() - h_thumb.width() * 0.5) / denom)
                                    .clamp(0.0, 1.0);
                                scroll.x = f * max_scroll.x;
                            }
                        }
                        bar_layouts = remote_scrollbar_layout(canvas_rect, max_scroll, scroll);
                    }
                }
                RemoteScrollStyle::Edge => {
                    if let Some(pos) = hover_pointer
                        && canvas_rect.contains(pos)
                        && !self.toolbar_rect.is_some_and(|rect| rect.contains(pos))
                    {
                        let thickness = self.edge_scroll_edge_thickness as f32;
                        let inner = canvas_rect.shrink2(egui::vec2(thickness, thickness));
                        let mut active = self
                            .edge_scroll_active
                            .get(&window_key)
                            .copied()
                            .unwrap_or(false);
                        if !active && inner.contains(pos) {
                            active = true;
                            self.edge_scroll_active.insert(window_key, true);
                        }
                        if active {
                            let dt = ui.ctx().input(|i| i.stable_dt as f32).clamp(0.0, 0.1);
                            let delta = edge_scroll_delta(pos, canvas_rect, thickness, dt);
                            let next = egui::vec2(
                                (scroll.x + delta.x).clamp(0.0, max_scroll.x),
                                (scroll.y + delta.y).clamp(0.0, max_scroll.y),
                            );
                            if next != scroll {
                                scroll = next;
                                ui.ctx().request_repaint();
                            }
                        }
                    } else {
                        self.edge_scroll_active.remove(&window_key);
                    }
                }
                RemoteScrollStyle::Auto => {}
            }
        }
        if scroll != stored_scroll {
            self.scroll_offsets.insert(window_key, scroll);
        }
        let (img_rect, _) = layout_remote_image(
            canvas_rect,
            frame_w,
            frame_h,
            self.view_style,
            self.custom_scale_percent,
            self.scroll_style,
            ppp,
            scroll,
        );
        (img_rect, bar_layouts)
    }

    /// 依据 RustDesk 的自动折叠规则：工具栏未固定、未折叠、未拖动且指针停留在远程画面上满 5 秒时折叠。
    fn update_toolbar_auto_hide(&mut self, ctx: &egui::Context) {
        if !self.toolbar_visible
            || self.collapse_toolbar
            || self.toolbar_pinned
            || self.toolbar_dragging
        {
            self.toolbar_auto_hide_deadline = None;
            return;
        }
        let pointer = ctx.input(|i| i.pointer.hover_pos().or(i.pointer.interact_pos()));
        let over_toolbar =
            pointer.is_some_and(|p| self.toolbar_rect.is_some_and(|rect| rect.contains(p)));
        let over_image = !over_toolbar
            && pointer.is_some_and(|p| self.remote_image_rect.is_some_and(|r| r.contains(p)));
        if !over_image {
            self.toolbar_auto_hide_deadline = None;
            return;
        }
        let now = Instant::now();
        match self.toolbar_auto_hide_deadline {
            None => {
                self.toolbar_auto_hide_deadline = Some(now + toolbar::TOOLBAR_AUTO_HIDE_DELAY);
                ctx.request_repaint_after(toolbar::TOOLBAR_AUTO_HIDE_DELAY);
            }
            Some(deadline) if now >= deadline => {
                self.collapse_toolbar = true;
                self.toolbar_auto_hide_deadline = None;
            }
            Some(_) => {}
        }
    }

    /// 主工具栏/折叠工具栏显示器循环按钮上的显示标签（合并视图为 `*`）。
    fn monitor_switch_label(&self) -> String {
        let selected_display = if self.current_display == restdesk_protocol::ALL_DISPLAYS_INDEX {
            self.main_display
        } else {
            self.current_display
        };
        let real_displays: Vec<u32> = self
            .displays
            .iter()
            .filter(|d| d.index != restdesk_protocol::ALL_DISPLAYS_INDEX)
            .map(|d| d.index)
            .collect();
        if self.current_display == restdesk_protocol::ALL_DISPLAYS_INDEX {
            "*".to_string()
        } else {
            real_displays
                .iter()
                .position(|&index| index == selected_display)
                .map(|i| (i + 1).to_string())
                .unwrap_or_else(|| "?".to_string())
        }
    }

    /// 水平停靠时的工具栏宽度；垂直停靠时使用窄列宽度。
    fn toolbar_panel_width(screen_width: f32, horizontal: bool) -> f32 {
        if horizontal {
            (screen_width - 16.0).clamp(360.0, 1180.0)
        } else {
            (screen_width - 16.0).clamp(260.0, 420.0)
        }
    }

    /// 计算浮动工具栏左上角/pivot 后所需的屏幕坐标。
    fn toolbar_area_position(
        screen: Rect,
        edge: ToolbarEdge,
        fraction: f32,
        width: f32,
        height: f32,
    ) -> Pos2 {
        let frac = toolbar::clamp_toolbar_fraction(fraction);
        let travel_x = (screen.width() - width).max(0.0);
        let travel_y = (screen.height() - height).max(0.0);
        match edge {
            ToolbarEdge::Top => {
                Pos2::new(screen.left() + 8.0 + travel_x * frac, screen.top() + 6.0)
            }
            ToolbarEdge::Bottom => {
                Pos2::new(screen.left() + 8.0 + travel_x * frac, screen.bottom() - 6.0)
            }
            ToolbarEdge::Left => {
                Pos2::new(screen.left() + 6.0, screen.top() + 8.0 + travel_y * frac)
            }
            ToolbarEdge::Right => {
                Pos2::new(screen.right() - 6.0, screen.top() + 8.0 + travel_y * frac)
            }
        }
    }

    /// 记录工具栏拖动起点相对长轴的抓取偏移（保持指针在工具栏上的相对位置）。
    fn begin_toolbar_drag(&mut self, pointer: Pos2, edge: ToolbarEdge) {
        let horizontal = edge.is_horizontal();
        let rect = self.toolbar_rect.unwrap_or_else(|| {
            Rect::from_min_size(
                Pos2::ZERO,
                self.toolbar_last_size.max(egui::vec2(80.0, 32.0)),
            )
        });
        let extent = if horizontal {
            rect.width().max(80.0)
        } else {
            rect.height().max(60.0)
        };
        let grab = if horizontal {
            pointer.x - rect.left()
        } else {
            pointer.y - rect.top()
        };
        self.toolbar_dragging = true;
        self.toolbar_drag_grab = Some(grab.clamp(0.0, extent));
        // 参照 RustDesk：拖动开始即以当前停靠边缘与比例作为初始预览。
        self.toolbar_preview_edge = Some(edge);
        self.toolbar_preview_fraction = Some(self.toolbar_fraction);
    }

    /// 拖动中更新预览停靠边缘（开启多边缘时的最近边吸附含 50 像素迟滞）与沿边比例。
    fn update_toolbar_drag(&mut self, pointer: Pos2, screen: Rect) {
        if !self.toolbar_dragging {
            return;
        }
        let previewed = self.toolbar_preview_edge.unwrap_or(self.toolbar_edge);
        let edge = toolbar::nearest_toolbar_edge(
            pointer,
            screen,
            previewed,
            self.allow_multi_edge_toolbar_dock,
        );
        self.toolbar_preview_edge = Some(edge);
        let preview_size = toolbar::toolbar_size_for_edge(edge, self.toolbar_last_size);
        let horizontal = edge.is_horizontal();
        let extent = if horizontal {
            preview_size.x
        } else {
            preview_size.y
        };
        let grab = self
            .toolbar_drag_grab
            .unwrap_or(extent * 0.5)
            .clamp(0.0, extent);
        let fraction = if horizontal {
            toolbar::aligned_drag_fraction(pointer.x, grab, screen.width(), extent)
        } else {
            toolbar::aligned_drag_fraction(pointer.y, grab, screen.height(), extent)
        };
        self.toolbar_preview_fraction = Some(fraction);
    }

    /// 结束拖动，提交预览状态并返回需由主应用按对端持久化的停靠边缘与比例。
    fn finish_toolbar_drag(&mut self) -> Option<SessionAction> {
        if !self.toolbar_dragging {
            return None;
        }
        self.toolbar_dragging = false;
        let preview_edge = self.toolbar_preview_edge.take();
        let preview_fraction = self.toolbar_preview_fraction.take();
        self.toolbar_drag_grab = None;
        if let (Some(edge), Some(fraction)) = (preview_edge, preview_fraction) {
            self.toolbar_edge = edge;
            self.toolbar_fraction = fraction;
        }
        let edge = if self.allow_multi_edge_toolbar_dock {
            self.toolbar_edge
        } else {
            ToolbarEdge::Top
        };
        Some(SessionAction::ToolbarDock(
            edge,
            toolbar::fraction_to_milli(self.toolbar_fraction),
        ))
    }

    /// 拖动期间工具栏预览矩形：按目标边缘方向交换长短轴，复用实际工具栏的定位与对齐方式。
    fn toolbar_drag_preview_rect(&self, screen: Rect) -> Option<Rect> {
        if !self.toolbar_dragging {
            return None;
        }
        let edge = self.toolbar_preview_edge?;
        let fraction = self.toolbar_preview_fraction?;
        let size = toolbar::toolbar_size_for_edge(edge, self.toolbar_last_size);
        let pos = Self::toolbar_area_position(screen, edge, fraction, size.x, size.y);
        let min = match edge {
            ToolbarEdge::Bottom => Pos2::new(pos.x, pos.y - size.y),
            ToolbarEdge::Right => Pos2::new(pos.x - size.x, pos.y),
            ToolbarEdge::Top | ToolbarEdge::Left => pos,
        };
        Some(Rect::from_min_size(min, size))
    }

    /// 绘制拖动预览幽灵：主色 0.10 半透明填充、0.55 边框、1.5 像素、圆角 6
    /// （对齐 RustDesk `_buildDragPreview`）。
    fn paint_toolbar_drag_preview(&self, ctx: &egui::Context, screen: Rect) {
        let Some(rect) = self.toolbar_drag_preview_rect(screen) else {
            return;
        };
        let primary = colors::PRIMARY;
        let fill = Color32::from_rgba_unmultiplied(primary.r(), primary.g(), primary.b(), 26);
        let border = Color32::from_rgba_unmultiplied(primary.r(), primary.g(), primary.b(), 140);
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique(("restdesk-toolbar-drag-preview", self.instance_id)),
        ));
        painter.rect_filled(rect, 6.0, fill);
        painter.rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(1.5, border),
            egui::StrokeKind::Inside,
        );
    }

    /// 折叠状态下只显示把手（拖动、可选显示器切换、全屏与展开），对齐 RustDesk `_DraggableShowHide`。
    fn show_collapsed_toolbar(&mut self, ctx: &egui::Context, screen: Rect) -> SessionAction {
        let mut action = SessionAction::None;
        let edge = if self.allow_multi_edge_toolbar_dock {
            self.toolbar_edge
        } else {
            ToolbarEdge::Top
        };
        let horizontal = edge.is_horizontal();
        let width = if horizontal {
            self.toolbar_last_size.x.max(120.0)
        } else {
            42.0
        };
        let height = if horizontal {
            34.0
        } else {
            self.toolbar_last_size.y.max(120.0)
        };
        let pos = Self::toolbar_area_position(screen, edge, self.toolbar_fraction, width, height);
        let pivot = match edge {
            ToolbarEdge::Top => egui::Align2::LEFT_TOP,
            ToolbarEdge::Bottom => egui::Align2::LEFT_BOTTOM,
            ToolbarEdge::Left => egui::Align2::LEFT_TOP,
            ToolbarEdge::Right => egui::Align2::RIGHT_TOP,
        };
        let layout = if horizontal {
            egui::Layout::left_to_right(egui::Align::Center)
        } else {
            egui::Layout::top_down(egui::Align::Center)
        };
        let area = egui::Area::new(egui::Id::unique((
            "restdesk-session-toolbar-collapsed",
            self.instance_id,
        )))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .pivot(pivot)
        .constrain_to(screen)
        .show(ctx, |ui| {
            Frame::NONE
                .fill(colors::PANEL)
                .inner_margin(Margin::same(4))
                .stroke(egui::Stroke::new(1.0, colors::BORDER))
                .corner_radius(egui::CornerRadius::same(6))
                .show(ui, |ui| {
                    ui.with_layout(layout, |ui| {
                        let drag = ui
                            .add(
                                egui::Button::new(RichText::new("⠿").size(15.0))
                                    .frame(false)
                                    .sense(egui::Sense::click_and_drag()),
                            )
                            .on_hover_text("拖动工具栏");
                        if drag.drag_started()
                            && let Some(pointer) = ctx.pointer_interact_pos()
                        {
                            self.begin_toolbar_drag(pointer, edge);
                        }
                        if drag.dragged()
                            && let Some(pointer) = ctx.pointer_interact_pos()
                        {
                            self.update_toolbar_drag(pointer, screen);
                        }
                        if drag.drag_stopped()
                            && let Some(dock) = self.finish_toolbar_drag()
                        {
                            action = dock;
                        }

                        let real_displays = self.real_display_count();
                        if toolbar::should_show_min_toolbar_monitor_switch(
                            self.allow_monitor_switch_main_toolbar,
                            self.allow_monitor_switch_min_toolbar,
                            real_displays,
                        ) {
                            let label = self.monitor_switch_label();
                            if ui
                                .button(format!("🖥 {label}"))
                                .on_hover_text(format!("切换显示器 ({}/{})", label, real_displays))
                                .clicked()
                            {
                                self.cycle_display(ctx, true);
                            }
                        }

                        if ui
                            .button("⛶")
                            .on_hover_text(if self.fullscreen {
                                "退出全屏"
                            } else {
                                "全屏"
                            })
                            .clicked()
                        {
                            self.toggle_fullscreen(ctx);
                        }

                        let expand_icon = toolbar::toolbar_collapse_icon(edge, true);
                        if ui.button(expand_icon).on_hover_text("显示工具栏").clicked() {
                            let next = self.set_collapsed(false);
                            if next != SessionAction::None {
                                action = next;
                            }
                        }
                    });
                });
        });
        self.toolbar_rect = Some(area.response.rect);
        let size = area.response.rect.size();
        if !self.toolbar_dragging && (size - self.toolbar_last_size).length_sq() > 0.25 {
            self.toolbar_last_size = size;
            ctx.request_repaint();
        }
        action
    }

    /// 返回当前采集画面的虚拟桌面原点（与远端光标事件同一坐标系）。
    fn capture_virtual_origin(&self) -> (i32, i32) {
        self.displays
            .iter()
            .find(|d| d.index == self.current_display)
            .map(|d| (d.origin_x, d.origin_y))
            .unwrap_or((0, 0))
    }

    /// 在当前视图上叠加绘制远端鼠标光标；实际绘制返回 `true`。
    fn paint_remote_cursor(
        &self,
        painter: &egui::Painter,
        img_rect: Rect,
        view: &super::RemoteCanvasView,
    ) -> bool {
        if !self.show_remote_cursor {
            return false;
        }
        let Some((x, y, visible)) = self.remote_cursor else {
            return false;
        };
        if !visible {
            return false;
        }
        let Some(shape) = self
            .remote_cursor_shape_id
            .and_then(|id| self.remote_cursor_shapes.get(&id))
        else {
            return false;
        };
        let Some(rect) = remote_cursor_rect(
            (x, y, visible),
            self.capture_virtual_origin(),
            view,
            (shape.hot_x, shape.hot_y),
            (shape.width, shape.height),
            img_rect,
            self.zoom_cursor,
        ) else {
            return false;
        };
        painter.image(
            shape.texture.id(),
            rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );
        true
    }

    /// 绘制会话界面（工具条 + 远程画面），返回用户操作。
    pub fn show(&mut self, ui: &mut egui::Ui) -> SessionAction {
        if self.view_camera {
            return self.show_view_camera(ui);
        }
        if self.file_transfer {
            return self.show_file_transfer(ui);
        }
        if self.terminal {
            return self.show_terminal(ui);
        }
        if self.port_forward {
            return self.show_port_forward(ui);
        }
        let mut action = SessionAction::None;

        // 支持把文件或目录直接拖进窗口发送到被控端
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            let files: Vec<PathBuf> = dropped
                .into_iter()
                .filter(|p| is_sendable_path(p))
                .collect();
            if files.is_empty() {
                self.set_notice("拖入的内容中没有可发送的文件或目录");
            } else {
                self.start_send_files(&files);
            }
        }

        // 工具条内的操作先暂存，绘制结束后统一执行，避免同时可变借用多个字段
        let mut display_changed: Option<u32> = None;
        let mut individual_changed: Option<bool> = None;
        let mut privacy_change: Option<(bool, bool)> = None;
        let mut toggle_sticky_meta = false;
        let mut pull_one: Option<(u32, u32)> = None;
        let mut open_file_manager = false;
        let mut system_action: Option<SystemActionKind> = None;
        let mut toggle_audio = false;
        let mut toggle_voice_call = false;
        let mut toggle_recording = false;
        let mut virtual_display_action: Option<(i32, bool)> = None;

        // ---------- 浮动远程工具条（参照 RustDesk：可停靠四边、折叠把手与自动隐藏） ----------
        self.update_toolbar_auto_hide(ui.ctx());
        self.paint_toolbar_drag_preview(ui.ctx(), ui.ctx().content_rect());
        if self.toolbar_visible && self.collapse_toolbar {
            let act = self.show_collapsed_toolbar(ui.ctx(), ui.ctx().content_rect());
            if act != SessionAction::None {
                action = act;
            }
        } else if self.toolbar_visible {
            let ctx = ui.ctx().clone();
            let screen = ctx.content_rect();
            let edge = if self.allow_multi_edge_toolbar_dock {
                self.toolbar_edge
            } else {
                ToolbarEdge::Top
            };
            self.toolbar_edge = edge;
            let panel_width = Self::toolbar_panel_width(screen.width(), edge.is_horizontal());
            let pos = Self::toolbar_area_position(
                screen,
                edge,
                self.toolbar_fraction,
                panel_width,
                self.toolbar_last_size.y.max(40.0),
            );
            let pivot = match edge {
                ToolbarEdge::Top => egui::Align2::LEFT_TOP,
                ToolbarEdge::Bottom => egui::Align2::LEFT_BOTTOM,
                ToolbarEdge::Left => egui::Align2::LEFT_TOP,
                ToolbarEdge::Right => egui::Align2::RIGHT_TOP,
            };
            let area = egui::Area::new(egui::Id::unique((
                "restdesk-session-toolbar",
                self.instance_id,
            )))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .pivot(pivot)
            .constrain_to(screen)
            .show(&ctx, |ui| {
                Frame::NONE
                    .fill(colors::PANEL)
                    .inner_margin(Margin::symmetric(14, 8))
                    .stroke(egui::Stroke::new(1.0, colors::BORDER))
                    .corner_radius(egui::CornerRadius::same(6))
                    .show(ui, |ui| {
                        ui.set_width((panel_width - 28.0).max(120.0));
                        egui::ScrollArea::vertical()
                            .max_height((screen.height() - 36.0).max(80.0))
                            .show(ui, |ui| {
                // 第一行：拖动把手、连接状态、设备信息、显示器、画质、性能统计与断开/全屏
                ui.horizontal_wrapped(|ui| {
                    let drag_resp = ui
                        .add(
                            egui::Button::new(RichText::new("⠿").size(15.0))
                                .frame(false)
                                .sense(egui::Sense::click_and_drag()),
                        )
                        .on_hover_text(if self.allow_multi_edge_toolbar_dock {
                            "拖动工具栏：可停靠到任意边缘"
                        } else {
                            "拖动工具栏：沿顶部边缘水平移动"
                        });
                    if drag_resp.drag_started()
                        && let Some(pointer) = ctx.pointer_interact_pos()
                    {
                        self.begin_toolbar_drag(pointer, edge);
                    }
                    if drag_resp.dragged()
                        && let Some(pointer) = ctx.pointer_interact_pos()
                    {
                        self.update_toolbar_drag(pointer, screen);
                    }
                    if drag_resp.drag_stopped()
                        && let Some(dock) = self.finish_toolbar_drag()
                    {
                        action = dock;
                    }
                    ui.label(RichText::new("● 已连接").color(colors::SUCCESS).strong());
                    ui.label(
                        RichText::new(format!(
                            "{}  ·  设备码 {}",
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
                    ui.separator();

                    if !self.hide_toolbar.display_settings {
                    // 显示器下拉框（独立窗口模式下主窗口显示自己负责的显示器，其余显示器从下拉框打开）
                    let displays = self.displays.clone();
                    let selected_display = if self.current_display
                        == restdesk_protocol::ALL_DISPLAYS_INDEX
                    {
                        self.main_display
                    } else {
                        self.current_display
                    };
                    // 主工具栏显示器切换按钮（参照 RustDesk `_MainMonitorSwitchButton`）：
                    // 仅在开启本地选项且被控端有多个显示器时显示，点击循环切换显示器；合并视图显示 `*`。
                    let real_displays: Vec<u32> = displays
                        .iter()
                        .filter(|d| d.index != restdesk_protocol::ALL_DISPLAYS_INDEX)
                        .map(|d| d.index)
                        .collect();
                    if self.allow_monitor_switch_main_toolbar && real_displays.len() > 1 {
                        let label = if self.current_display == restdesk_protocol::ALL_DISPLAYS_INDEX {
                            "*".to_string()
                        } else {
                            real_displays
                                .iter()
                                .position(|&index| index == selected_display)
                                .map(|i| (i + 1).to_string())
                                .unwrap_or_else(|| "?".to_string())
                        };
                        let tip = format!("切换显示器 ({}/{})", label, real_displays.len());
                        if ui
                            .button(format!("🖥 {label}"))
                            .on_hover_text(tip)
                            .clicked()
                        {
                            self.cycle_display(ui.ctx(), true);
                        }
                    }
                    let cur_label = displays
                        .iter()
                        .find(|d| d.index == selected_display)
                        .map(display_label)
                        .unwrap_or_else(|| format!("显示器 {}", selected_display + 1));
                    let mut sel = selected_display;
                    egui::ComboBox::from_id_salt("restdesk-display-combo")
                        .selected_text(cur_label)
                        .width(210.0)
                        .show_ui(ui, |ui| {
                            for d in &displays {
                                ui.selectable_value(&mut sel, d.index, display_label(d));
                            }
                        });
                    if sel != selected_display {
                        display_changed = Some(sel);
                    }
                    if self.real_display_count() > 1 {
                        let mut individual = self.displays_as_individual_windows;
                        if ui
                            .checkbox(&mut individual, "在独立窗口中显示每个显示器")
                            .changed()
                        {
                            individual_changed = Some(individual);
                        }
                    }
                    // 显示样式与滚动方式（参照 RustDesk 显示菜单的 viewStyle / scrollStyle / 边缘厚度）
                    let mut display_action: Option<SessionAction> = None;
                    ui.menu_button(
                        format!("显示样式：{}", self.view_style.name()),
                        |ui| {
                            for style in RemoteViewStyle::ALL {
                                if ui
                                    .radio(self.view_style == style, style.name())
                                    .clicked()
                                {
                                    display_action = Some(self.set_view_style(style));
                                }
                            }
                            // 参照 RustDesk 工具条：自定义比例样式下展开 - / 滑块 / + 比例调节，
                            // 拖动或点击时若当前不是自定义比例则同时切换过去
                            if self.view_style == RemoteViewStyle::Custom {
                                ui.separator();
                                ui.set_min_width(260.0);
                                ui.horizontal(|ui| {
                                    let mut percent = self.custom_scale_percent;
                                    let mut changed = false;
                                    if ui
                                        .small_button("－")
                                        .on_hover_text("缩小")
                                        .clicked()
                                    {
                                        percent = clamp_custom_scale_percent(percent as i32 - 1);
                                        changed = true;
                                    }
                                    let mut pos = custom_scale_percent_to_pos(percent);
                                    let res = ui.add(
                                        egui::Slider::new(&mut pos, 0.0..=1.0).show_value(false),
                                    );
                                    if res.changed() {
                                        percent = custom_scale_pos_to_percent(pos);
                                        changed = true;
                                    }
                                    ui.label(format!("{percent}%"));
                                    if ui
                                        .small_button("＋")
                                        .on_hover_text("放大")
                                        .clicked()
                                    {
                                        percent = clamp_custom_scale_percent(percent as i32 + 1);
                                        changed = true;
                                    }
                                    if changed {
                                        display_action =
                                            Some(self.set_custom_scale_percent(percent));
                                    }
                                });
                            }
                            if matches!(
                                self.view_style,
                                RemoteViewStyle::Original | RemoteViewStyle::Custom
                            ) {
                                ui.separator();
                                ui.label(theme::muted("滚动方式"));
                                for style in RemoteScrollStyle::ALL {
                                    let can_select = self.image_overflow;
                                    if ui
                                        .add_enabled(
                                            can_select,
                                            egui::RadioButton::new(
                                                self.scroll_style == style,
                                                style.name(),
                                            ),
                                        )
                                        .clicked()
                                    {
                                        display_action = Some(self.set_scroll_style(style));
                                    }
                                }
                                if self.scroll_style == RemoteScrollStyle::Edge {
                                    ui.horizontal(|ui| {
                                        ui.label("边缘厚度");
                                        let mut thickness =
                                            self.edge_scroll_edge_thickness;
                                        if ui
                                            .add_enabled(
                                                self.image_overflow,
                                                egui::Slider::new(
                                                    &mut thickness,
                                                    crate::config::EDGE_SCROLL_THICKNESS_MIN
                                                        ..=crate::config::EDGE_SCROLL_THICKNESS_MAX,
                                                )
                                                .suffix(" px"),
                                            )
                                            .changed()
                                        {
                                            display_action = Some(
                                                self.set_edge_scroll_edge_thickness(thickness),
                                            );
                                        }
                                    });
                                }
                            }
                        },
                    );
                    if let Some(a) = display_action {
                        action = a;
                    }
                    // 参照 RustDesk 显示菜单中的虚拟显示器子菜单：Amyuni 方案为数量加减与“拔出全部”，
                    // 隐私屏开启时禁用操作
                    if self.can_manage_virtual_display() {
                        let count = self.virtual_display_count;
                        let busy = self.privacy_requested || self.privacy_input_locked;
                        ui.menu_button(format!("虚拟显示器 ({count})"), |ui| {
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !busy && count > 0,
                                        egui::Button::new("−"),
                                    )
                                    .on_hover_text("移除一块虚拟显示器")
                                    .clicked()
                                {
                                    virtual_display_action = Some((0, false));
                                    ui.close();
                                }
                                ui.label(count.to_string());
                                if ui
                                    .add_enabled(
                                        !busy && count < 4,
                                        egui::Button::new("+"),
                                    )
                                    .on_hover_text("添加一块虚拟显示器")
                                    .clicked()
                                {
                                    virtual_display_action = Some((0, true));
                                    ui.close();
                                }
                            });
                            ui.separator();
                            if ui
                                .add_enabled(!busy && count > 0, egui::Button::new("拔出全部"))
                                .on_hover_text("拔出全部虚拟显示器")
                                .clicked()
                            {
                                virtual_display_action = Some((-1, false));
                                ui.close();
                            }
                        })
                        .response
                        .on_hover_text("虚拟显示器（参照 RustDesk，仅后台服务模式支持）");
                    }

                    // 画质预设下拉框
                    let mut preset = self.preset;
                    let mut preset_changed = None;
                    egui::ComboBox::from_id_salt("restdesk-quality-preset")
                        .selected_text(QUALITY_PRESETS[preset.min(QUALITY_PRESETS.len() - 1)].0)
                        .width(130.0)
                        .show_ui(ui, |ui| {
                            for (i, &(name, _, _, _)) in QUALITY_PRESETS.iter().enumerate() {
                                if ui.selectable_value(&mut preset, i, name).clicked() {
                                    preset_changed = Some(i);
                                }
                            }
                        });
                    if let Some(i) = preset_changed {
                        self.set_quality_preset(i);
                    } else {
                        self.preset = preset;
                    }
                    if ui
                        .selectable_label(self.quality_panel, "画质微调")
                        .clicked()
                    {
                        self.quality_panel = !self.quality_panel;
                    }
                    if self.video_codec_switchable {
                        ui.separator();
                        ui.label(theme::muted("编码"));
                        let mut codec_pref = self.video_codec_preference;
                        let combo = egui::ComboBox::from_id_salt("restdesk-video-codec-combo")
                            .selected_text(codec_pref.name())
                            .width(76.0)
                            .show_ui(ui, |ui| {
                                for pref in VideoCodecPreference::ALL {
                                    ui.selectable_value(&mut codec_pref, pref, pref.name());
                                }
                            });
                        combo.response.on_hover_text(
                            "切换视频编码（会话内即时生效，对应 RustDesk 的编解码器偏好）",
                        );
                        if codec_pref != self.video_codec_preference {
                            let next = self.set_video_codec_preference(codec_pref);
                            if next != SessionAction::None {
                                action = next;
                            }
                        }
                        let mut hardware = self.hardware_codec_enabled;
                        if ui
                            .checkbox(&mut hardware, "硬件")
                            .on_hover_text(
                                "启用硬件编解码（H.264/H.265）；关闭后改用软件 AV1/VP9/VP8，会话内即时生效",
                            )
                            .changed()
                        {
                            let next = self.set_hardware_codec_enabled(hardware);
                            if next != SessionAction::None {
                                action = next;
                            }
                        }
                        let mut i444 = self.prefer_i444;
                        if ui
                            .checkbox(&mut i444, "真彩色 (4:4:4)")
                            .on_hover_text("仅软件 VP9/AV1 支持，会话内即时生效")
                            .changed()
                        {
                            let next = self.set_i444_enabled(i444);
                            if next != SessionAction::None {
                                action = next;
                            }
                        }
                        ui.label(theme::muted(format!(
                            "当前 {}",
                            self.current_video_codec.name()
                        )));
                    }
                    }

                    ui.separator();
                    ui.label(theme::muted(format!(
                        "{}×{}",
                        self.texture_size.0, self.texture_size.1
                    )));
                    ui.label(theme::muted(format!("{}×{}", self.fps, self.quality)));
                    ui.label(theme::muted(format!("缩放 {}%", self.scale)));
                    ui.label(theme::muted(format!("{:.0} fps", self.stats.fps)));
                    ui.label(theme::muted(format!("{:.0} kbps", self.stats.kbps)));
                    ui.label(theme::muted(format!("延迟 {} ms", self.stats.latency_ms)));
                    if self
                        .clipboard_flash
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
                    {
                        ui.label(RichText::new("剪贴板已同步").color(colors::SUCCESS).small());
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
                        let full_label = if self.fullscreen {
                            "退出全屏 (F11)"
                        } else {
                            "全屏 (F11)"
                        };
                        if ui.button(full_label).clicked() {
                            self.toggle_fullscreen(ui.ctx());
                        }
                        if ui
                            .button("📌")
                            .on_hover_text(if self.toolbar_pinned {
                                "取消固定工具栏"
                            } else {
                                "固定工具栏"
                            })
                            .clicked()
                        {
                            let next = self.toggle_toolbar_pinned();
                            if next != SessionAction::None {
                                action = next;
                            }
                        }
                        if ui
                            .button(toolbar::toolbar_collapse_icon(edge, false))
                            .on_hover_text("隐藏工具栏")
                            .clicked()
                        {
                            let next = self.set_collapsed(true);
                            if next != SessionAction::None {
                                action = next;
                            }
                        }
                        if !self.hide_toolbar.screenshot && ui.button("截图").clicked() {
                            self.save_screenshot();
                        }
                        let rec_label = if self.recording {
                            RichText::new("● 录制中").color(colors::DANGER)
                        } else {
                            RichText::new("录制")
                        };
                        let rec_resp = ui.add_enabled(
                            self.recording_allowed,
                            egui::Button::new(rec_label),
                        );
                        let rec_resp = if self.recording_allowed {
                            rec_resp.on_hover_text(if self.recording {
                                "停止会话录制"
                            } else {
                                "开始会话录制"
                            })
                        } else {
                            rec_resp.on_disabled_hover_text("被控端未授予会话录制权限")
                        };
                        if rec_resp.clicked() {
                            toggle_recording = true;
                        }
                        ui.menu_button("鼠标", |ui| {
                            let enabled = !self.read_only;
                            let mut swap = self.swap_left_right_mouse;
                            let swap_resp = ui.add_enabled(
                                enabled,
                                egui::Checkbox::new(&mut swap, "交换鼠标左右键"),
                            );
                            let swap_resp = if enabled {
                                swap_resp
                            } else {
                                swap_resp.on_disabled_hover_text("只读模式下不可用")
                            };
                            if swap_resp.changed() {
                                self.set_swap_left_right_mouse(swap);
                            }
                            let mut reverse = self.reverse_mouse_wheel;
                            let reverse_resp = ui.add_enabled(
                                enabled,
                                egui::Checkbox::new(&mut reverse, "鼠标滚轮反向"),
                            );
                            let reverse_resp = if enabled {
                                reverse_resp
                            } else {
                                reverse_resp.on_disabled_hover_text("只读模式下不可用")
                            };
                            if reverse_resp.changed() {
                                self.set_reverse_mouse_wheel(reverse);
                            }
                            if self.can_follow_remote_display() {
                                ui.separator();
                                let mut follow_cursor = self.follow_remote_cursor;
                                if ui
                                    .checkbox(&mut follow_cursor, "跟随远端光标")
                                    .changed()
                                {
                                    self.set_follow_remote_cursor(follow_cursor);
                                }
                                let mut follow_window = self.follow_remote_window;
                                if ui
                                    .checkbox(&mut follow_window, "跟随远端窗口焦点")
                                    .changed()
                                {
                                    self.set_follow_remote_window(follow_window);
                                }
                            }
                            ui.separator();
                            let mut zoom_cursor = self.zoom_cursor;
                            if ui
                                .checkbox(&mut zoom_cursor, "缩放光标")
                                .on_hover_text("光标随远程画面缩放；关闭时保持本机大小")
                                .changed()
                            {
                                self.set_zoom_cursor(zoom_cursor);
                            }
                        });
                        ui.menu_button("操作", |ui| {
                            if !self.hide_toolbar.switch_sides
                                && ui.button("切换控制端…").clicked()
                            {
                                self.switch_confirm = true;
                                ui.close();
                            }
                            ui.separator();
                            if ui.button("Ctrl+Alt+Del").clicked() {
                                system_action = Some(SystemActionKind::CtrlAltDel);
                                ui.close();
                            }
                            if ui.button("锁定远端").clicked() {
                                system_action = Some(SystemActionKind::Lock);
                                ui.close();
                            }
                            if ui.button("重启远端…").clicked() {
                                self.system_action_confirm = Some(SystemActionKind::Restart);
                                ui.close();
                            }
                        });
                    });
                });

                // 第二行：隐私屏、剪贴板、文本直传、Win 键与文件传输入口
                ui.horizontal_wrapped(|ui| {
                    let mut privacy = self.privacy_requested;
                    let mut lock_input = self.privacy_lock_input;
                    let privacy_resp = ui.checkbox(&mut privacy, "隐私屏");
                    if privacy_resp.changed() {
                        privacy_change = Some((privacy, lock_input && privacy));
                    }
                    let lock_resp = ui.add_enabled(
                        privacy,
                        egui::Checkbox::new(&mut lock_input, "锁定被控端键鼠"),
                    );
                    if lock_resp.changed() {
                        privacy_change = Some((privacy, lock_input));
                    }
                    if self.privacy_input_locked {
                        ui.label(
                            RichText::new("被控端键鼠已锁定（Ctrl+P 解除）")
                                .color(colors::WARN)
                                .small(),
                        );
                    } else if let Some(msg) = &self.privacy_message {
                        if self.privacy_requested {
                            ui.label(theme::muted(msg.clone()).small());
                        }
                    }
                    if self.block_input_allowed {
                        let label = if self.block_input_active {
                            "解除阻止用户输入"
                        } else {
                            "阻止用户输入"
                        };
                        let enabled = !self.read_only || self.block_input_active;
                        let resp = ui
                            .add_enabled(enabled, egui::Button::new(label))
                            .on_hover_text("临时阻止被控端本机用户操作键鼠（参照 RustDesk Block user input）");
                        if resp.clicked() {
                            self.toggle_block_input();
                        }
                        if self.block_input_active {
                            ui.label(
                                RichText::new("被控端本机用户输入已阻止")
                                    .color(colors::WARN)
                                    .small(),
                            );
                        }
                    }
                    ui.separator();
                    let clipboard_allowed = self.clipboard_allowed;
                    let mut clipboard_sync = self.clipboard_sync;
                    let clipboard_resp = ui
                        .add_enabled_ui(clipboard_allowed, |ui| {
                            ui.checkbox(&mut clipboard_sync, "剪贴板同步")
                        })
                        .inner;
                    let clipboard_resp = if clipboard_allowed {
                        clipboard_resp.on_hover_text("允许在主控端与被控端之间同步文本、图片与文件剪贴板")
                    } else {
                        clipboard_resp.on_disabled_hover_text("被控端未授予剪贴板同步权限")
                    };
                    if clipboard_resp.changed() {
                        self.set_clipboard_sync(clipboard_sync);
                    }
                    let file_copy_paste_enabled = !self.read_only && self.file_transfer_allowed;
                    let mut file_copy_paste = self.file_copy_paste;
                    let file_copy_paste_resp = ui
                        .add_enabled_ui(file_copy_paste_enabled, |ui| {
                            ui.checkbox(&mut file_copy_paste, "文件复制粘贴")
                        })
                        .inner;
                    let file_copy_paste_resp = if file_copy_paste_enabled {
                        file_copy_paste_resp.on_hover_text("允许通过剪贴板在两台电脑之间复制和粘贴文件")
                    } else if self.read_only {
                        file_copy_paste_resp.on_disabled_hover_text("只读模式下不可用")
                    } else {
                        file_copy_paste_resp.on_disabled_hover_text("被控端未授予文件传输权限")
                    };
                    if file_copy_paste_resp.changed() {
                        self.set_file_copy_paste(file_copy_paste);
                    }
                    let mut show_remote_cursor = self.show_remote_cursor;
                    let show_remote_resp = ui
                        .add_enabled_ui(!self.follow_remote_cursor, |ui| {
                            ui.checkbox(&mut show_remote_cursor, "显示远端光标")
                        })
                        .inner;
                    if show_remote_resp.changed() {
                        self.show_remote_cursor = show_remote_cursor;
                    }
                    let show_remote_resp = if self.follow_remote_cursor {
                        show_remote_resp.on_disabled_hover_text("跟随远端光标时需要显示远端光标")
                    } else {
                        show_remote_resp
                    };
                    let _ = show_remote_resp;
                    let mut show_my_cursor = self.show_my_cursor;
                    if ui
                        .checkbox(&mut show_my_cursor, "显示我的光标")
                        .on_hover_text("在被控端本机屏幕上显示我的光标位置与名称")
                        .changed()
                    {
                        self.set_show_my_cursor(show_my_cursor);
                    }
                    let mut show_quality_monitor = self.show_quality_monitor;
                    if ui
                        .checkbox(&mut show_quality_monitor, "质量监测")
                        .on_hover_text(
                            "显示质量监测面板（实时速率、帧率、延迟、目标码率与编码格式）",
                        )
                        .changed()
                    {
                        self.show_quality_monitor = show_quality_monitor;
                    }
                    let audio_resp = ui
                        .add_enabled_ui(self.audio_allowed, |ui| {
                            ui.selectable_label(self.audio_enabled, "声音")
                        })
                        .inner;
                    let audio_resp = if self.audio_allowed {
                        audio_resp.on_hover_text("播放被控端系统声音")
                    } else {
                        audio_resp.on_disabled_hover_text("被控端未授予远程音频权限")
                    };
                    if audio_resp.clicked() {
                        toggle_audio = true;
                    }
                    if !self.hide_toolbar.voice_call {
                        let voice_label = if self.voice_calling {
                            RichText::new("● 通话中").color(colors::SUCCESS)
                        } else if self.voice_pending {
                            RichText::new("等待接听…").color(colors::WARN)
                        } else {
                            RichText::new("语音通话")
                        };
                        let voice_resp =
                            ui.add_enabled(self.audio_allowed, egui::Button::new(voice_label));
                        let voice_resp = if self.audio_allowed {
                            voice_resp
                        } else {
                            voice_resp.on_disabled_hover_text("被控端未授予远程音频权限")
                        };
                        if voice_resp.clicked() {
                            toggle_voice_call = true;
                        }
                    }
                    if !self.hide_toolbar.keyboard_settings {
                        let mut kb_mode = self.keyboard_mode;
                        egui::ComboBox::from_id_salt("restdesk-session-kb-mode")
                            .selected_text(kb_mode.zh_name())
                            .width(96.0)
                            .show_ui(ui, |ui| {
                                for mode in KeyboardMode::ALL {
                                    ui.selectable_value(&mut kb_mode, mode, mode.zh_name());
                                }
                            });
                        theme::help_icon(
                            ui,
                            "键盘模式：1:1 传输按被控端布局映射物理键位；翻译模式直接发送本机生成的 Unicode 字符；传统模式发送虚拟键码。",
                        );
                        self.apply_keyboard_mode(kb_mode);
                        if ui
                            .selectable_label(self.meta_sticky, "Win 键")
                            .on_hover_text(
                                "粘滞 Win 键：开启后组合键会带上 Win 键，例如 Win+R；再次点击关闭",
                            )
                            .clicked()
                        {
                            toggle_sticky_meta = true;
                        }
                    }
                    ui.separator();
                    let mut lock_after = self.lock_after_session_end;
                    let lock_resp = ui
                        .add_enabled(
                            !self.read_only,
                            egui::Checkbox::new(&mut lock_after, "会话结束后锁定"),
                        )
                        .on_hover_text("会话断开后自动锁定被控端");
                    if lock_resp.changed() {
                        self.set_lock_after_session_end(lock_after);
                    }
                    let mut read_only = self.read_only;
                    let ro = ui
                        .checkbox(&mut read_only, "只读")
                        .on_hover_text("仅观看，不发送键鼠与文本输入");
                    if ro.changed() {
                        self.set_read_only(read_only);
                    }
                    let chat_label = if self.chat_unread > 0 {
                        format!("聊天 ({})", self.chat_unread)
                    } else {
                        "聊天".to_string()
                    };
                    if ui.button(chat_label).clicked() {
                        self.open_chat();
                    }
                    ui.separator();
                    if ui.button("发送文件").clicked() {
                        let paths = file_dialog::pick_files();
                        self.start_send_files(&paths);
                    }
                    if ui.button("发送目录").clicked() {
                        let paths = file_dialog::pick_folder();
                        self.start_send_files(&paths);
                    }
                    if ui
                        .button("文件管理器")
                        .on_hover_text("文件管理器")
                        .clicked()
                    {
                        open_file_manager = true;
                    }
                    let path_label = if self.download_panel {
                        "收起远端下载"
                    } else {
                        "下载远端文件"
                    };
                    if ui.button(path_label).clicked() {
                        self.download_panel = !self.download_panel;
                    }
                    let remote_count = self
                        .remote_clipboard
                        .as_ref()
                        .map(|r| r.files.len())
                        .unwrap_or(0);
                    let pull_label = format!("下载远端剪贴板文件 ({remote_count})");
                    if ui
                        .add_enabled(remote_count > 0, egui::Button::new(pull_label))
                        .clicked()
                    {
                        self.download_remote_clipboard_all();
                    }
                });

                // 画质微调面板（按需展开）
                if self.quality_panel {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(theme::muted("帧率"));
                        ui.add(egui::Slider::new(&mut self.fps, 5..=60).suffix(" fps"));
                        ui.label(theme::muted("JPEG 质量"));
                        ui.add(egui::Slider::new(&mut self.quality, 10..=95));
                        ui.label(theme::muted("缩放"));
                        ui.add(egui::Slider::new(&mut self.scale, 25..=100).suffix("%"));
                        if ui.add(theme::primary_button("应用画质")).clicked() {
                            self.apply_quality();
                        }
                    });
                }

                // 下载远端文件面板（按需展开）
                if self.download_panel {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(theme::muted("远端文件路径："));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.download_path)
                                .hint_text("例如 C:\\Users\\Public\\报告.pdf")
                                .desired_width(340.0),
                        );
                        if ui.add(theme::primary_button("下载到本机")).clicked() {
                            let p = self.download_path.clone();
                            self.download_remote_path(&p);
                        }
                        ui.label(
                            theme::muted(format!(
                                "保存到：{}",
                                restdesk_platform::system::default_receive_dir().display()
                            ))
                            .small(),
                        );
                    });
                }

                // 远端剪贴板文件列表（最多展示前 20 项）
                if let Some(rc) = &self.remote_clipboard {
                    ui.add_space(4.0);
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("远端剪贴板文件（批次 {}）", rc.batch))
                                .strong()
                                .small(),
                        );
                        for (i, f) in rc.files.iter().take(20).enumerate() {
                            if f.is_dir {
                                ui.label(theme::muted(format!("{}（目录）", f.name)).small());
                            } else {
                                ui.label(
                                    theme::muted(format!(
                                        "{} ({})",
                                        f.name,
                                        theme::format_bytes(f.size)
                                    ))
                                    .small(),
                                );
                                if ui.small_button("下载").clicked() {
                                    pull_one = Some((rc.batch, i as u32));
                                }
                            }
                        }
                    });
                }

                self.show_transfer_rows(ui);
                            });
                    });
            });
            let rect = area.response.rect;
            self.toolbar_rect = Some(rect);
            let size = rect.size();
            if !self.toolbar_dragging && (size - self.toolbar_last_size).length_sq() > 0.25 {
                self.toolbar_last_size = size;
                ctx.request_repaint();
            }
        } else {
            self.toolbar_rect = None;
        }

        // 应用工具条中暂存的操作
        if let Some((enabled, lock)) = privacy_change {
            self.request_privacy(enabled, lock);
        }
        if toggle_sticky_meta {
            self.meta_sticky = !self.meta_sticky;
            self.set_notice(if self.meta_sticky {
                "Win 键已粘滞：点击远端画面后按其它键即可组成 Win 组合键"
            } else {
                "Win 键粘滞已关闭"
            });
        }
        if let Some(enabled) = individual_changed {
            self.set_displays_as_individual_windows(enabled);
        }
        if let Some(index) = display_changed {
            self.select_display(ui.ctx(), index);
        }
        if let Some((display, on)) = virtual_display_action {
            self.toggle_virtual_display(display, on);
        }
        if let Some((batch, index)) = pull_one {
            self.pull_remote_clipboard_one(batch, index);
        }
        if let Some(action) = system_action {
            self.send_system_action(action);
        }
        if toggle_audio {
            self.toggle_audio();
        }
        if toggle_voice_call {
            self.toggle_voice_call();
        }
        if toggle_recording {
            self.toggle_recording();
        }
        if open_file_manager {
            self.open_file_manager();
        }

        // ---------- 中央远程画面 ----------
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(colors::CANVAS))
            .show(ui, |ui| {
                let view = self.main_canvas_view();
                let instance_id = self.instance_id;
                ui.push_id(("restdesk-remote-canvas", instance_id, 0u64), |ui| {
                    self.show_remote_canvas_contents(
                        ui,
                        0,
                        Some(view),
                        None,
                        Some("正在等待远程画面…"),
                    );
                });
            });

        // 独立远程文件管理器窗口（打开时显示在远程画面之上）
        self.show_file_manager(ui.ctx());
        // 文字聊天窗口
        self.show_chat_window(ui.ctx());
        if self.system_action_confirm == Some(SystemActionKind::Restart) {
            egui::Window::new("远程重启")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ui.ctx(), |ui| {
                    ui.label("确定重启远端电脑？");
                    ui.horizontal(|ui| {
                        if ui.add(theme::primary_button("重启")).clicked() {
                            self.system_action_confirm = None;
                            self.send_system_action(SystemActionKind::Restart);
                        }
                        if ui.button("取消").clicked() {
                            self.system_action_confirm = None;
                        }
                    });
                });
        }
        if self.switch_confirm {
            egui::Window::new("切换控制端")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ui.ctx(), |ui| {
                    ui.label("确认将本机桌面共享给对端？");
                    ui.horizontal(|ui| {
                        if ui.add(theme::primary_button("确定")).clicked() {
                            self.switch_confirm = false;
                            action = SessionAction::SwitchSides;
                        }
                        if ui.button("取消").clicked() {
                            self.switch_confirm = false;
                        }
                    });
                });
        }

        // 独立显示器窗口（在主窗口之后绘制，各自裁剪显示对应显示器画面）
        self.show_detached_windows(ui.ctx());

        if action == SessionAction::None
            && let Some(pending) = self.pending_persist_action.take()
        {
            action = pending;
        }
        action
    }

    /// 绘制远程画面画布并处理鼠标、滚轮、键盘与文本输入。
    ///
    /// `window_key` 区分主窗口与各独立显示器窗口（0 为主窗口）；`view` 为 `None` 时
    /// 表示被控端画面尚未切换就绪，仅显示空白等待；`detached_display` 用于让 F11/Esc
    /// 只切换所属独立窗口的全屏状态。
    pub(super) fn show_remote_canvas_contents(
        &mut self,
        ui: &mut egui::Ui,
        window_key: u64,
        view: Option<super::RemoteCanvasView>,
        detached_display: Option<u32>,
        waiting_text: Option<&str>,
    ) {
        let avail = ui.available_size();
        let (response, painter) = ui.allocate_painter(avail, egui::Sense::click_and_drag());
        let canvas_rect = response.rect;
        painter.rect_filled(canvas_rect, 0.0, colors::CANVAS);

        let tex_id = view.and_then(|_| self.texture.as_ref().map(|t| t.id()));
        let (Some(view), Some(tex_id)) = (view, tex_id) else {
            if window_key == 0 {
                self.remote_image_rect = None;
            }
            if let Some(text) = waiting_text {
                painter.text(
                    canvas_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    text,
                    egui::FontId::proportional(18.0),
                    colors::MUTED,
                );
            }
            return;
        };

        let hover_pointer = response
            .hover_pos()
            .or_else(|| ui.ctx().input(|i| i.pointer.hover_pos()));
        let (img_rect, bar_layouts) = self.update_remote_scroll_and_layout(
            ui,
            canvas_rect,
            window_key,
            view.view_w,
            view.view_h,
            hover_pointer,
        );
        let pointer_on_scrollbar = |pos: Pos2| {
            bar_layouts.is_some_and(|(v_track, _, h_track, _)| {
                v_track.contains(pos) || h_track.contains(pos)
            })
        };
        if window_key == 0 {
            self.remote_image_rect = Some(img_rect);
        }
        let clipped_painter = painter.with_clip_rect(canvas_rect);
        clipped_painter.image(tex_id, img_rect, view.uv, Color32::WHITE);

        // 远端鼠标光标叠加绘制（参照 RustDesk show_remote_cursor）：仅在远端光标可见且
        // 落在当前视图范围内时绘制，并在画面上隐藏本地系统光标
        let drew_remote_cursor = self.paint_remote_cursor(&clipped_painter, img_rect, &view);
        draw_remote_scrollbars(&painter, bar_layouts);
        if drew_remote_cursor
            && let Some(pointer) = response.hover_pos()
            && img_rect.contains(pointer)
            && canvas_rect.contains(pointer)
            && !pointer_on_scrollbar(pointer)
            && !self.toolbar_rect.is_some_and(|rect| rect.contains(pointer))
        {
            ui.output_mut(|o| o.cursor_icon = egui::CursorIcon::None);
        }

        // 模态对话框打开期间不向远端转发任何键鼠输入，避免在对话框中输入的内容泄漏到远控会话
        if self.input_blocked {
            if self.input_owner.is_some() {
                self.release_all();
                self.input_owner = None;
            }
            return;
        }

        // 点击画面后获取键盘焦点（有焦点才转发键盘事件）；点在浮动工具条或滚动条上时不抢焦点
        let toolbar_rect = self.toolbar_rect;
        let pointer_on_toolbar = |pos: Pos2| toolbar_rect.is_some_and(|rect| rect.contains(pos));
        let pointer_on_toolbar_now = response
            .hover_pos()
            .or_else(|| response.interact_pointer_pos())
            .is_some_and(pointer_on_toolbar);
        let pointer_on_scrollbar_now = response
            .hover_pos()
            .or_else(|| response.interact_pointer_pos())
            .is_some_and(pointer_on_scrollbar);
        if !pointer_on_toolbar_now
            && !pointer_on_scrollbar_now
            && (response.clicked() || response.is_pointer_button_down_on())
        {
            response.request_focus();
        }
        let has_focus = response.has_focus();
        // 多窗口共享同一远端会话：焦点切换到另一个窗口前先释放旧窗口按下的键鼠
        if has_focus {
            if self.input_owner != Some(window_key) {
                self.release_all();
                self.input_owner = Some(window_key);
            }
        } else if self.input_owner == Some(window_key) {
            self.release_all();
            self.input_owner = None;
        }
        let is_fullscreen =
            detached_display.map_or(self.fullscreen, |d| self.detached_fullscreen.contains(&d));
        let toggle_fullscreen_here = |this: &mut Self, ctx: &egui::Context| {
            if let Some(display_index) = detached_display {
                this.toggle_detached_fullscreen(ctx, display_index);
            } else {
                this.toggle_fullscreen(ctx);
            }
        };

        // 鼠标移动
        let hover = response
            .hover_pos()
            .or_else(|| response.interact_pointer_pos());
        if let Some(pos) = hover {
            if pointer_on_toolbar(pos) || pointer_on_scrollbar(pos) {
                // 指针在浮动工具条或滚动条上时只操作对应控件，不向远端发送移动
            } else if let Some((rx, ry)) = map_pos_to_view(
                pos,
                img_rect,
                view.view_w,
                view.view_h,
                view.offset_x,
                view.offset_y,
            ) {
                if self.last_mouse.get(&window_key).copied() != Some((rx, ry)) {
                    self.last_mouse.insert(window_key, (rx, ry));
                    // 开启“显示我的光标”后仍正常发送鼠标移动，由被控端同时注入输入并更新白板覆盖层
                    self.send(InputEvent::MouseMove { x: rx, y: ry });
                }
            }
        }

        // 鼠标按键 / 滚轮 / 键盘 / 文本事件
        let (events, mods) = ui.ctx().input(|i| (i.events.clone(), i.modifiers));
        let text_passthrough = self.keyboard_mode == KeyboardMode::Translate
            && !mods.ctrl
            && !mods.alt
            && !self.meta_sticky;
        // 本帧按键被快捷键吞掉时，不把同一按键产生的 Unicode 文本发给远端
        let mut shortcut_consumed_text = false;
        for event in events {
            match event {
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    let Some(mb) = map_pointer_button(button) else {
                        continue;
                    };
                    // 交换鼠标左右键时按物理键位在发送前映射，held_buttons 记录映射后的按键保证抬起成对
                    let mb = swap_mouse_button(mb, self.swap_left_right_mouse);
                    if pressed {
                        if pointer_on_toolbar(pos) || pointer_on_scrollbar(pos) {
                            // 按在浮动工具条或滚动条上的点击由对应控件处理，不转发到远端
                            continue;
                        }
                        if let Some((rx, ry)) = map_pos_to_view(
                            pos,
                            img_rect,
                            view.view_w,
                            view.view_h,
                            view.offset_x,
                            view.offset_y,
                        ) {
                            self.held_buttons.entry(window_key).or_default().insert(mb);
                            self.last_mouse.insert(window_key, (rx, ry));
                            self.send(InputEvent::MouseButton {
                                button: mb,
                                pressed: true,
                                x: rx,
                                y: ry,
                            });
                        }
                    } else {
                        let was_held = self
                            .held_buttons
                            .get_mut(&window_key)
                            .is_some_and(|set| set.remove(&mb));
                        if was_held {
                            // 抬起：即使指针已移出画面也必须在远端释放按键，坐标夹紧到画面边缘
                            let (rx, ry) = clamp_pos_to_view(
                                pos,
                                img_rect,
                                view.view_w,
                                view.view_h,
                                view.offset_x,
                                view.offset_y,
                            );
                            self.last_mouse.insert(window_key, (rx, ry));
                            self.send(InputEvent::MouseButton {
                                button: mb,
                                pressed: false,
                                x: rx,
                                y: ry,
                            });
                        }
                    }
                }
                egui::Event::MouseWheel { unit, delta, .. } => {
                    if (response.hovered() || has_focus)
                        && !pointer_on_toolbar_now
                        && !pointer_on_scrollbar_now
                    {
                        let d = reverse_wheel_delta(
                            wheel_to_delta(unit, delta.y),
                            self.reverse_mouse_wheel,
                        );
                        if d != 0 {
                            let pos = self.last_mouse.get(&window_key).copied().or_else(|| {
                                response.hover_pos().and_then(|p| {
                                    map_pos_to_view(
                                        p,
                                        img_rect,
                                        view.view_w,
                                        view.view_h,
                                        view.offset_x,
                                        view.offset_y,
                                    )
                                })
                            });
                            if let Some((rx, ry)) = pos {
                                self.send(InputEvent::MouseWheel {
                                    delta: d,
                                    x: rx,
                                    y: ry,
                                });
                            }
                        }
                    }
                }
                egui::Event::Text(text) => {
                    // Unicode / 输入法文本直传：绕开主控端键盘布局与输入法，直接注入字符
                    if has_focus
                        && self.keyboard_mode == KeyboardMode::Translate
                        && !text.is_empty()
                        && !shortcut_consumed_text
                        && !mods.ctrl
                        && !mods.alt
                        && !self.meta_sticky
                    {
                        self.send(InputEvent::Text { text });
                    }
                }
                egui::Event::Key {
                    key,
                    physical_key,
                    pressed,
                    repeat,
                    modifiers: key_modifiers,
                } => {
                    // 已触发的快捷键：吞掉自动重复与抬起，避免远端收到半截组合键
                    if !pressed {
                        if self.fired_shortcut_keys.remove(&key) {
                            continue;
                        }
                    } else if self.fired_shortcut_keys.contains(&key) {
                        continue;
                    }
                    // F11 由主控端本地处理（切换所属窗口全屏），不转发到远端
                    if key == egui::Key::F11 && pressed && !repeat {
                        toggle_fullscreen_here(self, ui.ctx());
                        continue;
                    }
                    // 全屏时 Esc 退出全屏，不转发到远端
                    if key == egui::Key::Escape && pressed && is_fullscreen && !repeat {
                        toggle_fullscreen_here(self, ui.ctx());
                        continue;
                    }
                    // 远程会话键盘快捷键：命中后本机执行动作并吞掉该按键（即使画面未聚焦，
                    // 只要会话窗口处于活动状态也响应，与 RustDesk 会话级快捷键一致）
                    if pressed && !repeat {
                        let key_name = crate::shortcuts::key_name_for_event(key, physical_key);
                        let event_mods = crate::shortcuts::mods_from_egui(&key_modifiers);
                        let matched = key_name.and_then(|name| {
                            self.shortcuts
                                .match_event(name, &event_mods)
                                .map(ShortcutAction::from_id)
                        });
                        if let Some(action) = matched {
                            self.fire_shortcut(key, action, ui.ctx(), detached_display);
                            shortcut_consumed_text = true;
                            continue;
                        }
                    }
                    if !has_focus || repeat {
                        continue;
                    }
                    if pressed {
                        // 若快捷键触发后仍按住组合键继续按其它键，先恢复远端修饰键状态
                        if self.suppress_shortcut_modifiers {
                            self.suppress_shortcut_modifiers = false;
                            self.sync_modifiers(ui.ctx());
                        }
                        // 文本直传开启且未按 Ctrl/Alt 时，可打印字符交给 Event::Text，避免重复输入
                        if text_passthrough && is_text_input_key(key) {
                            continue;
                        }
                        if let Some(code) = map_key(key) {
                            self.pressed_keys.insert(key, code);
                            self.send(InputEvent::Key {
                                code,
                                pressed: true,
                                mode: self.keyboard_mode,
                            });
                        }
                    } else if let Some(code) = self.pressed_keys.remove(&key) {
                        self.send(InputEvent::Key {
                            code,
                            pressed: false,
                            mode: self.keyboard_mode,
                        });
                    }
                }
                _ => {}
            }
        }

        // 修饰键同步；焦点不在画面时释放全部按键，避免远端“卡键”
        if has_focus {
            self.sync_modifiers(ui.ctx());
            self.poll_extra_keys(true);
        } else if self.input_owner == Some(window_key) || self.input_owner.is_none() {
            self.release_all();
            if self.input_owner == Some(window_key) {
                self.input_owner = None;
            }
        }

        // 画质监测浮层（参照 RustDesk QualityMonitor）：画面右上角显示速率、帧率、延迟、
        // 目标码率、编码格式与色度采样；不拦截鼠标操作。
        if self.show_quality_monitor {
            self.show_quality_monitor_overlay(ui.ctx(), canvas_rect, window_key);
        }

        // 仅在主窗口画面底部显示简短状态提示
        if detached_display.is_none() && has_focus {
            let hint = if self.read_only {
                "只读模式：仅观看画面，不发送键鼠输入 · F11 全屏".to_string()
            } else {
                format!(
                    "已接管键鼠 · 键盘模式: {} · Win 键: {} · F11 全屏",
                    self.keyboard_mode.zh_name(),
                    if self.meta_sticky { "粘滞" } else { "关" }
                )
            };
            painter.text(
                Pos2::new(canvas_rect.center().x, canvas_rect.max.y - 12.0),
                egui::Align2::CENTER_BOTTOM,
                hint,
                egui::FontId::proportional(12.0),
                Color32::from_rgba_unmultiplied(148, 163, 184, 150),
            );
        }
    }

    /// 在远程画面右上角绘制画质监测浮层（参照 RustDesk `QualityMonitor` 浮层）。
    fn show_quality_monitor_overlay(
        &self,
        ctx: &egui::Context,
        canvas_rect: Rect,
        window_key: u64,
    ) {
        let speed = super::format_quality_speed(self.stats.kbps);
        let fps = format!("{:.0}", self.stats.fps);
        let delay = super::format_quality_delay(self.quality_delay_ms, self.stats.fps);
        let target_bitrate = super::format_quality_target_bitrate(self.quality_target_bitrate_kbps);
        let codec = self.current_video_codec.name().to_string();
        let chroma = super::quality_chroma(self.current_video_codec, self.current_chroma_444);
        let width = 200.0_f32;
        let x = (canvas_rect.max.x - 10.0 - width).max(canvas_rect.min.x + 10.0);
        let y = canvas_rect.min.y + 10.0;
        egui::Area::new(egui::Id::unique(("restdesk-quality-monitor", window_key)))
            .order(egui::Order::Foreground)
            .fixed_pos(Pos2::new(x, y))
            .interactable(false)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(Color32::from_rgba_unmultiplied(30, 34, 42, 150))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.set_width(width);
                        let row = |ui: &mut egui::Ui,
                                   name: &str,
                                   value: String,
                                   color: Option<Color32>| {
                            ui.label(RichText::new(name).color(colors::MUTED).small());
                            let value_text = match color {
                                Some(color) => RichText::new(value).color(color).small().strong(),
                                None => RichText::new(value).small(),
                            };
                            ui.label(value_text);
                            ui.end_row();
                        };
                        egui::Grid::new(egui::Id::unique((
                            "restdesk-quality-monitor-grid",
                            window_key,
                        )))
                        .num_columns(2)
                        .show(ui, |ui| {
                            row(ui, "Speed", speed.clone(), None);
                            row(ui, "FPS", fps.clone(), None);
                            row(ui, "Delay", delay, Some(colors::SUCCESS));
                            row(ui, "Target Bitrate", target_bitrate, None);
                            row(ui, "Codec", codec.clone(), None);
                            row(ui, "Chroma", chroma.to_string(), None);
                        });
                    });
            });
    }

    /// 查看摄像头会话界面（参照 RustDesk View Camera）：仅显示画面、摄像头切换、录制与截图。
    fn show_view_camera(&mut self, ui: &mut egui::Ui) -> SessionAction {
        let mut action = SessionAction::None;
        let mut display_changed: Option<u32> = None;
        let mut toggle_recording = false;

        let (f11, esc) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::F11),
                i.key_pressed(egui::Key::Escape),
            )
        });
        if f11 {
            self.toggle_fullscreen(ui.ctx());
        }
        if esc && self.fullscreen {
            self.toggle_fullscreen(ui.ctx());
        }

        // 摄像头会话复用同一浮动远程工具栏行为（停靠、折叠把手、自动隐藏与隐藏状态）
        self.update_toolbar_auto_hide(ui.ctx());
        self.paint_toolbar_drag_preview(ui.ctx(), ui.ctx().content_rect());
        if self.toolbar_visible && self.collapse_toolbar {
            let act = self.show_collapsed_toolbar(ui.ctx(), ui.ctx().content_rect());
            if act != SessionAction::None {
                action = act;
            }
        } else if self.toolbar_visible {
            let ctx = ui.ctx().clone();
            let screen = ctx.content_rect();
            let edge = if self.allow_multi_edge_toolbar_dock {
                self.toolbar_edge
            } else {
                ToolbarEdge::Top
            };
            self.toolbar_edge = edge;
            let panel_width = Self::toolbar_panel_width(screen.width(), edge.is_horizontal());
            let pos = Self::toolbar_area_position(
                screen,
                edge,
                self.toolbar_fraction,
                panel_width,
                self.toolbar_last_size.y.max(40.0),
            );
            let pivot = match edge {
                ToolbarEdge::Top => egui::Align2::LEFT_TOP,
                ToolbarEdge::Bottom => egui::Align2::LEFT_BOTTOM,
                ToolbarEdge::Left => egui::Align2::LEFT_TOP,
                ToolbarEdge::Right => egui::Align2::RIGHT_TOP,
            };
            let area = egui::Area::new(egui::Id::unique((
                "restdesk-session-toolbar-camera",
                self.instance_id,
            )))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .pivot(pivot)
            .constrain_to(screen)
            .show(&ctx, |ui| {
                Frame::NONE
                    .fill(colors::PANEL)
                    .inner_margin(Margin::symmetric(14, 8))
                    .stroke(egui::Stroke::new(1.0, colors::BORDER))
                    .corner_radius(egui::CornerRadius::same(6))
                    .show(ui, |ui| {
                        ui.set_width((panel_width - 28.0).max(120.0));
                        egui::ScrollArea::vertical()
                            .max_height((screen.height() - 36.0).max(80.0))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let drag_resp = ui
                                        .add(
                                            egui::Button::new(RichText::new("⠿").size(15.0))
                                                .frame(false)
                                                .sense(egui::Sense::click_and_drag()),
                                        )
                                        .on_hover_text(if self.allow_multi_edge_toolbar_dock {
                                            "拖动工具栏：可停靠到任意边缘"
                                        } else {
                                            "拖动工具栏：沿顶部边缘水平移动"
                                        });
                                    if drag_resp.drag_started()
                                        && let Some(pointer) = ctx.pointer_interact_pos()
                                    {
                                        self.begin_toolbar_drag(pointer, edge);
                                    }
                                    if drag_resp.dragged()
                                        && let Some(pointer) = ctx.pointer_interact_pos()
                                    {
                                        self.update_toolbar_drag(pointer, screen);
                                    }
                                    if drag_resp.drag_stopped()
                                        && let Some(dock) = self.finish_toolbar_drag()
                                    {
                                        action = dock;
                                    }
                                    ui.label(
                                        RichText::new("● 已连接").color(colors::SUCCESS).strong(),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{}  ·  设备码 {}",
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
                                    ui.separator();

                                    // 摄像头下拉框
                                    let displays = self.displays.clone();
                                    let cur_label = displays
                                        .iter()
                                        .find(|d| d.index == self.current_display)
                                        .map(camera_label)
                                        .unwrap_or_else(|| {
                                            format!("摄像头 {}", self.current_display + 1)
                                        });
                                    let mut sel = self.current_display;
                                    egui::ComboBox::from_id_salt("restdesk-camera-combo")
                                        .selected_text(cur_label)
                                        .width(230.0)
                                        .show_ui(ui, |ui| {
                                            for d in &displays {
                                                ui.selectable_value(
                                                    &mut sel,
                                                    d.index,
                                                    camera_label(d),
                                                );
                                            }
                                        });
                                    if sel != self.current_display {
                                        display_changed = Some(sel);
                                    }

                                    ui.separator();
                                    ui.label(theme::muted(format!(
                                        "{}×{}",
                                        self.texture_size.0, self.texture_size.1
                                    )));
                                    ui.label(theme::muted(format!("{:.0} fps", self.stats.fps)));
                                    ui.label(theme::muted(format!("{:.0} kbps", self.stats.kbps)));
                                    ui.label(theme::muted(format!(
                                        "延迟 {} ms",
                                        self.stats.latency_ms
                                    )));
                                    // 与桌面会话共用 show-quality-monitor 本地选项（参照 RustDesk 摄像头页 QualityMonitor）
                                    let mut show_quality_monitor = self.show_quality_monitor;
                                    if ui
                        .checkbox(&mut show_quality_monitor, "质量监测")
                        .on_hover_text(
                            "显示质量监测面板（实时速率、帧率、延迟、目标码率与编码格式）",
                        )
                        .changed()
                    {
                        self.show_quality_monitor = show_quality_monitor;
                    }
                                    if let Some((text, until)) = &self.notice {
                                        if Instant::now() < *until {
                                            ui.label(
                                                RichText::new(text.clone())
                                                    .color(colors::WARN)
                                                    .small(),
                                            );
                                        }
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.add(theme::danger_button("断开连接")).clicked()
                                            {
                                                self.session.close();
                                                action = SessionAction::Disconnect;
                                            }
                                            let full_label = if self.fullscreen {
                                                "退出全屏 (F11)"
                                            } else {
                                                "全屏 (F11)"
                                            };
                                            if ui.button(full_label).clicked() {
                                                self.toggle_fullscreen(ui.ctx());
                                            }
                                            if ui
                                                .button("📌")
                                                .on_hover_text(if self.toolbar_pinned {
                                                    "取消固定工具栏"
                                                } else {
                                                    "固定工具栏"
                                                })
                                                .clicked()
                                            {
                                                let next = self.toggle_toolbar_pinned();
                                                if next != SessionAction::None {
                                                    action = next;
                                                }
                                            }
                                            if ui
                                                .button(toolbar::toolbar_collapse_icon(edge, false))
                                                .on_hover_text("隐藏工具栏")
                                                .clicked()
                                            {
                                                let next = self.set_collapsed(true);
                                                if next != SessionAction::None {
                                                    action = next;
                                                }
                                            }
                                            if !self.hide_toolbar.screenshot
                                                && ui.button("截图").clicked()
                                            {
                                                self.save_screenshot();
                                            }
                                            let rec_label = if self.recording {
                                                RichText::new("● 录制中").color(colors::DANGER)
                                            } else {
                                                RichText::new("录制")
                                            };
                                            let rec_resp = ui.add_enabled(
                                                self.recording_allowed,
                                                egui::Button::new(rec_label),
                                            );
                                            let rec_resp = if self.recording_allowed {
                                                rec_resp.on_hover_text(if self.recording {
                                                    "停止会话录制"
                                                } else {
                                                    "开始会话录制"
                                                })
                                            } else {
                                                rec_resp.on_disabled_hover_text(
                                                    "被控端未授予会话录制权限",
                                                )
                                            };
                                            if rec_resp.clicked() {
                                                toggle_recording = true;
                                            }
                                        },
                                    );
                                });
                            });
                    });
            });
            let rect = area.response.rect;
            self.toolbar_rect = Some(rect);
            let size = rect.size();
            if !self.toolbar_dragging && (size - self.toolbar_last_size).length_sq() > 0.25 {
                self.toolbar_last_size = size;
                ctx.request_repaint();
            }
        } else {
            self.toolbar_rect = None;
        }

        if let Some(index) = display_changed {
            self.request_display(index);
        }
        if toggle_recording {
            self.toggle_recording();
        }

        let tex_id = self.texture.as_ref().map(|t| t.id());
        let (fw, fh) = self.texture_size;
        if tex_id.is_none() {
            self.remote_image_rect = None;
        }
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(colors::CANVAS))
            .show(ui, |ui| {
                let avail = ui.available_size();
                let (response, painter) = ui.allocate_painter(avail, egui::Sense::click_and_drag());
                let canvas_rect = response.rect;
                painter.rect_filled(canvas_rect, 0.0, colors::CANVAS);
                let Some(tex_id) = tex_id else {
                    painter.text(
                        canvas_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "正在等待摄像头画面…",
                        egui::FontId::proportional(18.0),
                        colors::MUTED,
                    );
                    return;
                };
                let hover_pointer = response
                    .hover_pos()
                    .or_else(|| ui.ctx().input(|i| i.pointer.hover_pos()));
                let (img_rect, bar_layouts) =
                    self.update_remote_scroll_and_layout(ui, canvas_rect, 0, fw, fh, hover_pointer);
                self.remote_image_rect = Some(img_rect);
                let clipped = painter.with_clip_rect(canvas_rect);
                clipped.image(
                    tex_id,
                    img_rect,
                    Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
                draw_remote_scrollbars(&painter, bar_layouts);
                // 摄像头画面右上角同样显示画质监测浮层（参照 RustDesk view_camera_page.dart）
                if self.show_quality_monitor {
                    self.show_quality_monitor_overlay(ui.ctx(), canvas_rect, 0);
                }
            });

        action
    }
}
/// 计算远端光标在当前视图上的绘制矩形。
///
/// `cursor` 为被控端下发的虚拟桌面绝对坐标与可见性，`capture_origin` 为当前采集画面
/// 的虚拟桌面原点，`view.offset_x/y` 为视图相对采集画面的偏移（“全部显示器”裁剪或单屏
/// 显示），再按画面缩放比例与热点换算到界面坐标；不可见、形状无效或落在视图外时返回
/// `None`。
/// `zoom_cursor` 为 `true` 时光标随画面缩放（参照 RustDesk `zoom-cursor`）；
/// 为 `false` 时保持本机像素尺寸，仅把热点对齐到远端光标位置。
pub(super) fn remote_cursor_rect(
    cursor: (i32, i32, bool),
    capture_origin: (i32, i32),
    view: &super::RemoteCanvasView,
    hot: (u32, u32),
    size: (u32, u32),
    img_rect: Rect,
    zoom_cursor: bool,
) -> Option<Rect> {
    let (x, y, visible) = cursor;
    if !visible || size.0 == 0 || size.1 == 0 || view.view_w == 0 || view.view_h == 0 {
        return None;
    }
    let local_x = x - (capture_origin.0 + view.offset_x);
    let local_y = y - (capture_origin.1 + view.offset_y);
    if local_x < 0 || local_y < 0 || local_x >= view.view_w as i32 || local_y >= view.view_h as i32
    {
        return None;
    }
    let scale_x = img_rect.width() / view.view_w as f32;
    let scale_y = img_rect.height() / view.view_h as f32;
    let pointer_x = img_rect.min.x + local_x as f32 * scale_x;
    let pointer_y = img_rect.min.y + local_y as f32 * scale_y;
    let (hot_x, hot_y) = if zoom_cursor {
        (hot.0 as f32 * scale_x, hot.1 as f32 * scale_y)
    } else {
        (hot.0 as f32, hot.1 as f32)
    };
    let min = egui::pos2(pointer_x - hot_x, pointer_y - hot_y);
    let rect_size = if zoom_cursor {
        egui::vec2(size.0 as f32 * scale_x, size.1 as f32 * scale_y)
    } else {
        egui::vec2(size.0 as f32, size.1 as f32)
    };
    Some(Rect::from_min_size(min, rect_size))
}
