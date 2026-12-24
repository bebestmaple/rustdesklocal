use super::*;

impl SessionView {
    /// 在后台线程中发送多个文件/目录到被控端（普通“发送文件”，不写入被控端剪贴板）。
    pub(super) fn start_send_files(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        match self.session.send_files(paths, false) {
            Ok(ids) => {
                log::info!(
                    "开始发送 {} 个条目到被控端（传输编号 {:?}）",
                    ids.len(),
                    ids
                );
                self.set_notice(format!("开始发送 {} 个文件/目录…", ids.len()));
            }
            Err(e) => {
                log::warn!("发送文件失败: {e}");
                self.set_notice(format!("发送文件失败：{e}"));
            }
        }
    }

    /// 下载指定远端绝对路径到本机接收目录。
    pub(super) fn download_remote_path(&mut self, path: &str) {
        let save_dir = restdesk_platform::system::default_receive_dir();
        self.download_remote_path_to(path, &save_dir);
    }

    /// 下载指定远端绝对路径到指定本机目录。
    pub(super) fn download_remote_path_to(&mut self, path: &str, save_dir: &Path) {
        let path = path.trim();
        if path.is_empty() {
            self.set_notice("请输入要下载的远端文件绝对路径");
            return;
        }
        match self
            .session
            .pull_remote_file(0, 0, Some(path.to_string()), save_dir, false)
        {
            Ok(id) => {
                log::info!(
                    "开始下载远端文件 {path}（传输编号 {id}）到 {}",
                    save_dir.display()
                );
                self.download_panel = false;
                self.set_notice(format!("开始下载远端文件：{path}"));
            }
            Err(e) => {
                log::warn!("下载远端文件失败: {e}");
                self.set_notice(format!("下载远端文件失败：{e}"));
            }
        }
    }

    /// 下载远端剪贴板批次中的单个文件到本机接收目录。
    pub(super) fn pull_remote_clipboard_one(&mut self, batch: u32, index: u32) {
        let save_dir = restdesk_platform::system::default_receive_dir();
        match self
            .session
            .pull_remote_file(batch, index, None, &save_dir, false)
        {
            Ok(id) => {
                log::info!("开始下载远端剪贴板文件（批次 {batch} 第 {index} 项，传输编号 {id}）");
                self.set_notice(format!("开始下载远端文件（传输编号 {id}）…"));
            }
            Err(e) => {
                log::warn!("下载远端剪贴板文件失败: {e}");
                self.set_notice(format!("下载远端文件失败：{e}"));
            }
        }
    }

    /// 下载当前远端剪贴板中的全部文件到本机接收目录，完成后写入本机剪贴板。
    pub(super) fn download_remote_clipboard_all(&mut self) {
        let Some(rc) = &self.remote_clipboard else {
            self.set_notice("远端剪贴板当前没有文件列表");
            return;
        };
        let batch = rc.batch;
        let files: Vec<RemoteFileEntry> = rc.files.clone();
        let save_dir = restdesk_platform::system::default_receive_dir();
        let mut ids = HashSet::new();
        let mut failed = 0usize;
        for (idx, entry) in files.iter().enumerate() {
            if entry.name.ends_with('/') || entry.name.ends_with('\\') {
                continue;
            }
            match self
                .session
                .pull_remote_file(batch, idx as u32, None, &save_dir, true)
            {
                Ok(id) => {
                    ids.insert(id);
                }
                Err(e) => {
                    failed += 1;
                    log::warn!("拉取远端剪贴板文件 {} 失败: {e}", entry.name);
                }
            }
        }
        if ids.is_empty() {
            self.set_notice("远端剪贴板中没有可下载的文件");
            return;
        }
        self.pending_clipboard_dl = ids.clone();
        self.pending_clipboard_paths.clear();
        self.set_notice(if failed == 0 {
            format!("正在从远端剪贴板下载 {} 个文件…", ids.len())
        } else {
            format!("正在下载 {} 个文件（{} 个拉取失败）…", ids.len(), failed)
        });
    }

    /// 保存当前远端画面为 PNG 截图（参照 RustDesk 的截图/另存为）。
    pub(super) fn save_screenshot(&mut self) {
        let Some(jpeg) = self.pipeline.latest_jpeg() else {
            self.set_notice("暂无远端画面可截图");
            return;
        };
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let default_name = format!("RustDeskLocal-{secs}.png");
        let Some(path) = file_dialog::pick_save_png(&default_name) else {
            return;
        };
        match manager::save_jpeg_as_png(&jpeg, &path) {
            Ok(()) => self.set_notice(format!("截图已保存：{}", path.display())),
            Err(e) => self.set_notice(format!("保存截图失败：{e}")),
        }
    }
}
