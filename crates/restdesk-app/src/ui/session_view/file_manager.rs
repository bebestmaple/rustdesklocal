use super::*;

impl SessionView {
    /// 打开独立远程文件管理器窗口（首次打开时请求被控端主目录）。
    pub(super) fn open_file_manager(&mut self) {
        if self.file_manager.is_some() {
            return;
        }
        match self.session.remote_home() {
            Ok(resp) => {
                log::info!("已打开远程文件管理器：{}", resp.path);
                self.file_manager = Some(RemoteFileManager::from_listing(resp));
            }
            Err(e) => {
                log::warn!("打开远程文件管理器失败: {e}");
                self.set_notice(format!("打开远程文件管理器失败：{e}"));
            }
        }
    }

    /// 加载指定远端目录；成功时替换列表，失败时仅更新窗口状态栏。
    pub(super) fn fm_load(&mut self, path: &str, push_history: bool) {
        let previous = self.file_manager.as_ref().map(|f| f.path.clone());
        match self.session.list_remote_dir(path) {
            Ok(resp) => {
                if let Some(fm) = self.file_manager.as_mut() {
                    if push_history {
                        if let Some(prev) = previous {
                            if !prev.is_empty() && prev != resp.path {
                                fm.history.push(prev);
                            }
                        }
                    }
                    fm.apply_listing(resp);
                    fm.status = None;
                }
            }
            Err(e) => {
                log::warn!("打开远程目录失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("打开目录失败：{e}"), false);
                }
            }
        }
    }

    /// 返回上一级目录。
    pub(super) fn fm_up(&mut self) {
        let Some(parent) = self.file_manager.as_ref().and_then(|f| f.parent.clone()) else {
            return;
        };
        self.fm_load(&parent, true);
    }

    /// 返回被控端主目录。
    pub(super) fn fm_home(&mut self) {
        let previous = self.file_manager.as_ref().map(|f| f.path.clone());
        match self.session.remote_home() {
            Ok(resp) => {
                if let Some(fm) = self.file_manager.as_mut() {
                    if let Some(prev) = previous {
                        if !prev.is_empty() && prev != resp.path {
                            fm.history.push(prev);
                        }
                    }
                    fm.apply_listing(resp);
                    fm.status = None;
                }
            }
            Err(e) => {
                log::warn!("返回远程主目录失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("返回主目录失败：{e}"), false);
                }
            }
        }
    }

    /// 后退到历史目录。
    pub(super) fn fm_back(&mut self) {
        let Some(target) = self
            .file_manager
            .as_ref()
            .and_then(|f| f.history.last().cloned())
        else {
            return;
        };
        match self.session.list_remote_dir(&target) {
            Ok(resp) => {
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.history.pop();
                    fm.apply_listing(resp);
                    fm.status = None;
                }
            }
            Err(e) => {
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("返回上级失败：{e}"), false);
                }
            }
        }
    }

    /// 刷新当前目录。
    pub(super) fn fm_refresh(&mut self) {
        let Some(path) = self.file_manager.as_ref().map(|f| f.path.clone()) else {
            return;
        };
        self.fm_load(&path, false);
    }

    /// 在当前远端目录下新建文件夹。
    pub(super) fn fm_create_dir(&mut self, name: &str) {
        let Some((current, target)) = self.file_manager.as_ref().map(|f| {
            (
                f.path.clone(),
                Path::new(&f.path)
                    .join(name.trim())
                    .to_string_lossy()
                    .to_string(),
            )
        }) else {
            return;
        };
        let name = name.trim().to_string();
        if name.is_empty() {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.set_status("请输入文件夹名称", false);
            }
            return;
        }
        match self.session.create_remote_dir(&target) {
            Ok(_) => {
                log::info!("已在被控端创建目录：{target}");
                self.fm_refresh_to(&current);
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.new_folder = false;
                    fm.new_folder_name.clear();
                    fm.selected = Some(target);
                    fm.set_status(format!("已创建文件夹：{name}"), true);
                }
            }
            Err(e) => {
                log::warn!("新建远端文件夹失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("新建文件夹失败：{e}"), false);
                }
            }
        }
    }

    /// 刷新指定目录但不清空调用方随后要设置的状态栏。
    pub(super) fn fm_refresh_to(&mut self, path: &str) {
        if let Ok(resp) = self.session.list_remote_dir(path) {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.apply_listing(resp);
            }
        }
    }

    /// 重命名当前选中的远端条目。
    pub(super) fn fm_rename_selected(&mut self, new_name: &str) {
        let Some((path, old_name, current)) = self.file_manager.as_ref().and_then(|f| {
            f.selected_entry()
                .map(|e| (e.path.clone(), e.name.clone(), f.path.clone()))
        }) else {
            return;
        };
        let name = new_name.trim().to_string();
        if name.is_empty() {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.set_status("请输入新名称", false);
            }
            return;
        }
        if name == old_name {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.rename = false;
                fm.rename_name.clear();
            }
            return;
        }
        match self.session.rename_remote_path(&path, &name) {
            Ok(resp) => {
                log::info!("已将远端条目重命名：{path} -> {name}");
                self.fm_refresh_to(&current);
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.rename = false;
                    fm.rename_name.clear();
                    fm.selected = Some(resp.path);
                    fm.set_status(format!("已重命名为：{name}"), true);
                }
            }
            Err(e) => {
                log::warn!("重命名远端条目失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("重命名失败：{e}"), false);
                }
            }
        }
    }

    /// 删除当前选中的远端文件或目录（界面已完成二次确认）。
    pub(super) fn fm_delete_selected(&mut self) {
        let Some((path, name, current)) = self.file_manager.as_ref().and_then(|f| {
            f.selected_entry()
                .map(|e| (e.path.clone(), e.name.clone(), f.path.clone()))
        }) else {
            return;
        };
        match self.session.delete_remote_path(&path) {
            Ok(_) => {
                log::info!("已删除被控端条目：{path}");
                self.fm_refresh_to(&current);
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.confirm_delete = false;
                    fm.set_status(format!("已删除：{name}"), true);
                }
            }
            Err(e) => {
                log::warn!("删除远端条目失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.confirm_delete = false;
                    fm.set_status(format!("删除失败：{e}"), false);
                }
            }
        }
    }

    /// 文件管理器下载的保存目录：优先使用左栏当前本地目录，否则回退到接收目录。
    pub(super) fn fm_download_target_dir(&self) -> PathBuf {
        self.file_manager
            .as_ref()
            .filter(|fm| !fm.local_dir.as_os_str().is_empty() && fm.local_dir.is_dir())
            .map(|fm| fm.local_dir.clone())
            .unwrap_or_else(restdesk_platform::system::default_receive_dir)
    }

    /// 从文件管理器下载选中文件到本机当前目录。
    pub(super) fn fm_download(&mut self, path: &str) {
        let save_dir = self.fm_download_target_dir();
        self.download_remote_path_to(path, &save_dir);
        if let Some(fm) = self.file_manager.as_mut() {
            fm.set_status(format!("已开始下载到 {}", save_dir.display()), true);
            fm.local_go(&save_dir);
            fm.set_local_status(format!("已开始下载：{path}"), true);
        }
    }

    /// 从文件管理器下载选中的远端目录到本机接收目录（保留目录结构）。
    ///
    /// 先递归列出远端目录，再逐个文件发起下载；限制目录数与文件数，避免误选超大目录卡住界面。
    pub(super) fn fm_download_dir(&mut self, path: &str) {
        const MAX_DIRS: usize = 64;
        const MAX_FILES: usize = 300;
        let root_name = Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(restdesk_protocol::filename::sanitize_file_name)
            .unwrap_or_else(|| "remote_dir".to_string());
        let save_root = self.fm_download_target_dir().join(root_name);
        let mut stack = vec![(path.to_string(), save_root.clone())];
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        let mut dirs = 0usize;
        let mut error: Option<String> = None;
        while let Some((remote, local)) = stack.pop() {
            if dirs >= MAX_DIRS || files.len() >= MAX_FILES {
                error = Some(format!(
                    "目录过大，已限制为最多 {MAX_DIRS} 个目录 / {MAX_FILES} 个文件"
                ));
                break;
            }
            dirs += 1;
            let resp = match self.session.list_remote_dir(&remote) {
                Ok(resp) => resp,
                Err(e) => {
                    error = Some(format!("列出目录失败：{e}"));
                    break;
                }
            };
            if let Err(e) = std::fs::create_dir_all(&local) {
                error = Some(format!("创建本机目录失败：{e}"));
                break;
            }
            for entry in resp.entries {
                let Some(safe_name) = restdesk_protocol::filename::sanitize_file_name(&entry.name)
                else {
                    continue;
                };
                let child_local = local.join(safe_name);
                if entry.is_dir {
                    stack.push((entry.path, child_local));
                } else if files.len() < MAX_FILES {
                    files.push((entry.path, local.clone()));
                } else {
                    error = Some(format!(
                        "文件数量超过上限 {MAX_FILES}，仅下载前 {MAX_FILES} 个文件"
                    ));
                    break;
                }
            }
        }
        let mut started = 0usize;
        let mut failed = 0usize;
        for (remote, local_dir) in &files {
            match self
                .session
                .pull_remote_file(0, 0, Some(remote.clone()), local_dir, false)
            {
                Ok(_) => started += 1,
                Err(e) => {
                    log::warn!("下载目录内文件失败 {remote}: {e}");
                    failed += 1;
                }
            }
        }
        let msg = match (&error, failed) {
            (Some(err), _) => format!("已开始下载 {started} 个文件（{err}）"),
            (None, 0) => format!("已开始下载 {started} 个文件到 {}", save_root.display()),
            (None, _) => format!("已开始下载 {started} 个文件，{failed} 个提交失败"),
        };
        self.set_notice(msg.clone());
        if let Some(fm) = self.file_manager.as_mut() {
            fm.set_status(msg, failed == 0 && error.is_none());
        }
        if failed == 0 && error.is_none() {
            self.fm_local_refresh();
        }
    }

    /// 从文件管理器选择本地文件上传到被控端当前所在目录。
    pub(super) fn fm_send_local(&mut self) {
        let paths = file_dialog::pick_files();
        if paths.is_empty() {
            return;
        }
        self.fm_upload_paths(&paths);
    }

    /// 选择本地文件夹上传到被控端当前所在目录。
    pub(super) fn fm_send_local_folder(&mut self) {
        let paths = file_dialog::pick_folder();
        if paths.is_empty() {
            return;
        }
        self.fm_upload_paths(&paths);
    }

    /// 上传左栏选中的本地条目到被控端当前目录。
    pub(super) fn fm_upload_selected(&mut self) {
        let Some(path) = self
            .file_manager
            .as_ref()
            .and_then(|fm| fm.selected_local().map(|e| e.path.clone()))
        else {
            return;
        };
        self.fm_upload_paths(&[path]);
    }

    /// 把若干本地路径上传到被控端当前目录。
    pub(super) fn fm_upload_paths(&mut self, paths: &[PathBuf]) {
        let Some(current) = self.file_manager.as_ref().map(|f| f.path.clone()) else {
            return;
        };
        match self.session.send_files_to(paths, &current, false) {
            Ok(ids) => {
                log::info!(
                    "开始上传 {} 个条目到被控端目录 {current}（传输编号 {:?}）",
                    ids.len(),
                    ids
                );
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("已上传 {} 个条目到当前目录", ids.len()), true);
                }
            }
            Err(e) => {
                log::warn!("上传文件到远端目录失败: {e}");
                if let Some(fm) = self.file_manager.as_mut() {
                    fm.set_status(format!("上传失败：{e}"), false);
                }
            }
        }
    }

    /// 刷新本地栏当前目录。
    pub(super) fn fm_local_refresh(&mut self) {
        if let Some(fm) = self.file_manager.as_mut() {
            let dir = if fm.local_dir.as_os_str().is_empty() {
                local_home_dir()
            } else {
                fm.local_dir.clone()
            };
            fm.local_go(&dir);
        }
    }

    /// 本地栏切换到指定目录。
    pub(super) fn fm_local_go(&mut self, dir: &Path) {
        if !local_dir_exists(dir) {
            if let Some(fm) = self.file_manager.as_mut() {
                fm.set_local_status(format!("目录不存在：{}", dir.display()), false);
            }
            return;
        }
        if let Some(fm) = self.file_manager.as_mut() {
            fm.local_go(dir);
        }
    }

    /// 本地栏返回上级目录。
    pub(super) fn fm_local_up(&mut self) {
        let Some(parent) = self
            .file_manager
            .as_ref()
            .and_then(|fm| fm.local_parent.clone())
        else {
            return;
        };
        self.fm_local_go(&parent);
    }

    /// 本地栏回到用户主目录。
    pub(super) fn fm_local_home(&mut self) {
        self.fm_local_go(&local_home_dir());
    }
}
