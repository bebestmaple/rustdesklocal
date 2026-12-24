use super::*;

impl SessionView {
    /// 绘制独立远程文件管理器窗口。
    pub(super) fn show_file_manager(&mut self, ctx: &egui::Context) {
        let Some(mut fm) = self.file_manager.take() else {
            return;
        };
        let mut open = true;
        let mut actions: Vec<FmAction> = Vec::new();
        egui::Window::new("文件管理器")
            .open(&mut open)
            .default_size([1040.0, 620.0])
            .min_size([760.0, 420.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                // 第一行：历史导航、主页、刷新与地址栏
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(!fm.history.is_empty(), egui::Button::new("← 返回"))
                        .clicked()
                    {
                        actions.push(FmAction::Back);
                    }
                    if ui
                        .add_enabled(fm.parent.is_some(), egui::Button::new("↑ 上级"))
                        .clicked()
                    {
                        actions.push(FmAction::Up);
                    }
                    if ui.button("🏠 主目录").clicked() {
                        actions.push(FmAction::Home);
                    }
                    if ui.button("刷新").clicked() {
                        actions.push(FmAction::Refresh);
                    }
                    ui.separator();
                    ui.label(theme::muted("路径"));
                    let path_edit = ui.add(
                        egui::TextEdit::singleline(&mut fm.path_input)
                            .hint_text("被控端绝对路径")
                            .desired_width(360.0),
                    );
                    let enter =
                        path_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("跳转").clicked() || enter {
                        let path = fm.path_input.trim().to_string();
                        if !path.is_empty() && path != fm.path {
                            actions.push(FmAction::Go(path));
                        }
                    }
                });

                // 第二行：文件操作
                ui.horizontal_wrapped(|ui| {
                    if ui.button("新建文件夹").clicked() {
                        fm.new_folder = !fm.new_folder;
                        fm.new_folder_name.clear();
                        fm.confirm_delete = false;
                        fm.rename = false;
                    }
                    let selected = fm.selected_entry().map(|e| (e.path.clone(), e.is_dir));
                    if ui
                        .add_enabled(selected.is_some(), egui::Button::new("重命名"))
                        .clicked()
                    {
                        actions.push(FmAction::AskRename);
                    }
                    if !fm.confirm_delete {
                        if ui
                            .add_enabled(selected.is_some(), egui::Button::new("删除"))
                            .on_hover_text("删除选中的文件或文件夹")
                            .clicked()
                        {
                            actions.push(FmAction::AskDelete);
                        }
                    } else {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("确认删除").color(Color32::WHITE))
                                    .fill(colors::DANGER),
                            )
                            .clicked()
                        {
                            actions.push(FmAction::ConfirmDelete);
                        }
                        if ui.button("取消").clicked() {
                            actions.push(FmAction::Cancel);
                        }
                    }
                    if ui
                        .add_enabled(selected.is_some(), egui::Button::new("下载"))
                        .on_hover_text("保存到左栏当前本地目录")
                        .clicked()
                    {
                        if let Some((path, is_dir)) = selected {
                            actions.push(FmAction::Download(path, is_dir));
                        }
                    }
                    ui.separator();
                    ui.checkbox(&mut fm.show_hidden, "显示隐藏文件");
                });

                // 重命名输入行
                if fm.rename {
                    ui.horizontal(|ui| {
                        ui.label(theme::muted("新名称"));
                        let name_edit = ui.add(
                            egui::TextEdit::singleline(&mut fm.rename_name).desired_width(220.0),
                        );
                        let enter =
                            name_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.add(theme::primary_button("重命名")).clicked() || enter {
                            actions.push(FmAction::ConfirmRename);
                        }
                        if ui.button("取消").clicked() {
                            actions.push(FmAction::Cancel);
                        }
                    });
                }

                // 删除二次确认提示
                if fm.confirm_delete {
                    if let Some(entry) = fm.selected_entry() {
                        let warn = if entry.is_dir {
                            format!(
                                "确认递归删除目录“{}”及其全部内容？此操作不可撤销。",
                                entry.name
                            )
                        } else {
                            format!("确认删除文件“{}”？此操作不可撤销。", entry.name)
                        };
                        ui.label(RichText::new(warn).color(colors::DANGER));
                    }
                }

                // 新建文件夹输入行
                if fm.new_folder {
                    ui.horizontal(|ui| {
                        ui.label(theme::muted("文件夹名称"));
                        let name_edit = ui.add(
                            egui::TextEdit::singleline(&mut fm.new_folder_name)
                                .hint_text("例如 资料")
                                .desired_width(220.0),
                        );
                        let enter =
                            name_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if ui.add(theme::primary_button("创建")).clicked() || enter {
                            actions.push(FmAction::CreateDir);
                        }
                        if ui.button("取消").clicked() {
                            actions.push(FmAction::Cancel);
                        }
                    });
                }

                // 状态栏
                if let Some((text, ok)) = &fm.status {
                    let color = if *ok { colors::SUCCESS } else { colors::DANGER };
                    ui.label(RichText::new(text).color(color).small());
                }

                ui.separator();

                // 双栏：左侧本机目录，右侧被控端目录（参照 RustDesk 文件管理器）
                ui.separator();
                ui.columns(2, |cols| {
                    // ---------- 左栏：本地 ----------
                    let ui = &mut cols[0];
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(fm.local_parent.is_some(), egui::Button::new("↑"))
                            .on_hover_text("上级目录")
                            .clicked()
                        {
                            actions.push(FmAction::LocalUp);
                        }
                        if ui.button("🏠").on_hover_text("主目录").clicked() {
                            actions.push(FmAction::LocalHome);
                        }
                        if ui.button("刷新").clicked() {
                            actions.push(FmAction::LocalRefresh);
                        }
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut fm.local_path_input)
                                .hint_text("本地路径")
                                .desired_width(ui.available_width()),
                        );
                        if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            let path = PathBuf::from(fm.local_path_input.trim());
                            if !path.as_os_str().is_empty() {
                                actions.push(FmAction::LocalGo(path));
                            }
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(
                                fm.local_selected.is_some(),
                                egui::Button::new("上传选中 →"),
                            )
                            .clicked()
                        {
                            actions.push(FmAction::LocalUpload);
                        }
                        if ui.button("上传文件…").clicked() {
                            actions.push(FmAction::LocalPickFiles);
                        }
                        if ui.button("上传文件夹…").clicked() {
                            actions.push(FmAction::LocalPickFolder);
                        }
                        if ui.checkbox(&mut fm.local_show_hidden, "隐藏文件").changed() {
                            actions.push(FmAction::LocalRefresh);
                        }
                    });
                    if let Some((text, ok)) = &fm.local_status {
                        let color = if *ok { colors::SUCCESS } else { colors::DANGER };
                        ui.label(RichText::new(text).color(color).small());
                    }
                    egui::ScrollArea::vertical()
                        .id_salt("restdesk-local-file-scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("restdesk-local-file-grid")
                                .num_columns(2)
                                .striped(true)
                                .min_col_width(60.0)
                                .show(ui, |ui| {
                                    ui.strong("本地");
                                    ui.strong("大小");
                                    ui.end_row();
                                    if fm.local_parent.is_some() {
                                        if ui.selectable_label(false, "📁 ..").clicked() {
                                            actions.push(FmAction::LocalUp);
                                        }
                                        ui.label("--");
                                        ui.end_row();
                                    }
                                    let rows = fm.local_entries.clone();
                                    if rows.is_empty() {
                                        ui.label(theme::muted("（空目录）"));
                                        ui.label("");
                                        ui.end_row();
                                    }
                                    for entry in &rows {
                                        let is_selected = fm.local_selected.as_deref()
                                            == Some(entry.path.as_path());
                                        let icon = if entry.is_dir { "📁" } else { "📄" };
                                        let resp = ui
                                            .selectable_label(
                                                is_selected,
                                                format!("{icon} {}", entry.name),
                                            )
                                            .on_hover_text(format!(
                                                "{}\n修改时间：{}",
                                                entry.path.display(),
                                                entry
                                                    .modified_ms
                                                    .map(logger::format_file_time_ms)
                                                    .unwrap_or_else(|| "--".to_string())
                                            ));
                                        if resp.clicked() {
                                            fm.local_selected = Some(entry.path.clone());
                                        }
                                        if resp.double_clicked() && entry.is_dir {
                                            actions.push(FmAction::LocalGo(entry.path.clone()));
                                        }
                                        let size = if entry.is_dir {
                                            "--".to_string()
                                        } else {
                                            theme::format_bytes(entry.size)
                                        };
                                        ui.label(RichText::new(size).small());
                                        ui.end_row();
                                    }
                                });
                        });

                    // ---------- 右栏：被控端 ----------
                    let ui = &mut cols[1];
                    ui.horizontal(|ui| {
                        ui.strong("被控端");
                        ui.label(theme::muted(&fm.path));
                    });
                    egui::ScrollArea::vertical()
                        .id_salt("restdesk-remote-file-scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("restdesk-remote-file-grid")
                                .num_columns(3)
                                .striped(true)
                                .min_col_width(55.0)
                                .show(ui, |ui| {
                                    ui.strong("名称");
                                    ui.strong("修改时间");
                                    ui.strong("大小");
                                    ui.end_row();

                                    // “..” 返回上级条目
                                    if fm.parent.is_some() {
                                        if ui.selectable_label(false, "📁 ..").clicked() {
                                            actions.push(FmAction::Up);
                                        }
                                        ui.label("--");
                                        ui.label("--");
                                        ui.end_row();
                                    }

                                    let selected_path = fm.selected.clone();
                                    // 先复制可见条目，避免循环内修改选中状态时与不可变借用冲突
                                    let rows: Vec<DirEntryInfo> =
                                        fm.visible_entries().cloned().collect();
                                    if rows.is_empty() {
                                        ui.label(theme::muted("（空目录）"));
                                        ui.label("");
                                        ui.label("");
                                        ui.end_row();
                                    }
                                    for entry in &rows {
                                        let is_selected =
                                            selected_path.as_deref() == Some(entry.path.as_str());
                                        let icon = if entry.is_dir { "📁" } else { "📄" };
                                        let label = format!("{icon} {}", entry.name);
                                        let resp = ui
                                            .selectable_label(is_selected, label)
                                            .on_hover_text(&entry.path);
                                        if resp.clicked() {
                                            fm.selected = Some(entry.path.clone());
                                            fm.confirm_delete = false;
                                            fm.rename = false;
                                        }
                                        if resp.double_clicked() && entry.is_dir {
                                            actions.push(FmAction::Go(entry.path.clone()));
                                        }
                                        let modified =
                                            logger::format_file_time_ms(entry.modified_ms);
                                        ui.label(RichText::new(modified).small());
                                        let size = if entry.is_dir {
                                            "--".to_string()
                                        } else {
                                            theme::format_bytes(entry.size)
                                        };
                                        ui.label(RichText::new(size).small());
                                        ui.end_row();
                                    }
                                });
                        });
                });
            });

        if open {
            self.file_manager = Some(fm);
        }
        // 统一执行窗口内产生的操作
        for action in actions {
            if !open {
                break;
            }
            match action {
                FmAction::Back => self.fm_back(),
                FmAction::Up => self.fm_up(),
                FmAction::Home => self.fm_home(),
                FmAction::Refresh => self.fm_refresh(),
                FmAction::Go(path) => self.fm_load(&path, true),
                FmAction::CreateDir => {
                    let name = self
                        .file_manager
                        .as_ref()
                        .map(|f| f.new_folder_name.clone())
                        .unwrap_or_default();
                    self.fm_create_dir(&name);
                }
                FmAction::AskRename => {
                    if let Some(fm) = self.file_manager.as_mut() {
                        if let Some(entry_name) =
                            fm.selected_entry().map(|entry| entry.name.clone())
                        {
                            fm.rename = true;
                            fm.rename_name = entry_name;
                            fm.confirm_delete = false;
                            fm.new_folder = false;
                        }
                    }
                }
                FmAction::ConfirmRename => {
                    let name = self
                        .file_manager
                        .as_ref()
                        .map(|f| f.rename_name.clone())
                        .unwrap_or_default();
                    self.fm_rename_selected(&name);
                }
                FmAction::AskDelete => {
                    if let Some(fm) = self.file_manager.as_mut() {
                        fm.confirm_delete = true;
                        fm.new_folder = false;
                        fm.rename = false;
                    }
                }
                FmAction::ConfirmDelete => self.fm_delete_selected(),
                FmAction::Cancel => {
                    if let Some(fm) = self.file_manager.as_mut() {
                        fm.confirm_delete = false;
                        fm.new_folder = false;
                        fm.new_folder_name.clear();
                        fm.rename = false;
                        fm.rename_name.clear();
                    }
                }
                FmAction::Download(path, is_dir) => {
                    if is_dir {
                        self.fm_download_dir(&path);
                    } else {
                        self.fm_download(&path);
                    }
                }
                FmAction::LocalGo(dir) => self.fm_local_go(&dir),
                FmAction::LocalUp => self.fm_local_up(),
                FmAction::LocalHome => self.fm_local_home(),
                FmAction::LocalRefresh => self.fm_local_refresh(),
                FmAction::LocalUpload => self.fm_upload_selected(),
                FmAction::LocalPickFiles => self.fm_send_local(),
                FmAction::LocalPickFolder => self.fm_send_local_folder(),
            }
        }
    }
}
