use super::*;
use restdesk_protocol::filename::{sanitize_relative_path, unique_path};
use std::collections::HashMap;
use std::path::Component;

/// 为批次内某个顶层名称选择不冲突的本地路径：同时避让磁盘上已有条目与同批已预留名称。
fn unique_top_in_batch(save_dir: &Path, name: &str, reserved: &HashSet<String>) -> PathBuf {
    let is_free = |path: &Path| {
        !path.exists()
            && !path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| reserved.contains(n))
    };
    let first = save_dir.join(name);
    if is_free(&first) {
        return first;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => (&name[..idx], Some(&name[idx + 1..])),
        _ => (name, None),
    };
    for n in 1..=9999u32 {
        let candidate_name = match ext {
            Some(ext) => format!("{stem} ({n}).{ext}"),
            None => format!("{stem} ({n})"),
        };
        let path = save_dir.join(&candidate_name);
        if is_free(&path) {
            return path;
        }
    }
    unique_path(save_dir, name)
}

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

    /// 下载当前远端剪贴板中的全部文件/目录到本机接收目录（保留目录结构），
    /// 完成后只把成功下载的顶层文件或目录写入本机剪贴板。
    pub(super) fn download_remote_clipboard_all(&mut self) {
        let Some(rc) = &self.remote_clipboard else {
            self.set_notice("远端剪贴板当前没有文件列表");
            return;
        };
        let batch = rc.batch;
        let files: Vec<RemoteFileEntry> = rc.files.clone();
        let save_dir = restdesk_platform::system::default_receive_dir();
        let mut ids = HashSet::new();
        let mut roots: HashMap<u32, PathBuf> = HashMap::new();
        let mut top_map: HashMap<String, PathBuf> = HashMap::new();
        let mut reserved: HashSet<String> = HashSet::new();
        let mut failed = 0usize;
        for (idx, entry) in files.iter().enumerate() {
            let Some(safe_rel) = sanitize_relative_path(&entry.name) else {
                failed += 1;
                log::warn!("跳过非法的远端剪贴板条目名称: {}", entry.name);
                continue;
            };
            let comps: Vec<_> = safe_rel.components().collect();
            let Some(Component::Normal(first)) = comps.first() else {
                failed += 1;
                continue;
            };
            let top = first.to_string_lossy().to_string();
            let mapped_top = top_map
                .entry(top.clone())
                .or_insert_with(|| {
                    let mapped = unique_top_in_batch(&save_dir, &top, &reserved);
                    if let Some(name) = mapped.file_name().and_then(|s| s.to_str()) {
                        reserved.insert(name.to_string());
                    }
                    mapped
                })
                .clone();
            let mapped_name = mapped_top
                .file_name()
                .map(|s| s.to_os_string())
                .unwrap_or_default();
            let mut local_rel = PathBuf::from(&mapped_name);
            for comp in &comps[1..] {
                if let Component::Normal(seg) = comp {
                    local_rel.push(seg);
                }
            }
            let root = save_dir.join(&mapped_name);
            match self.session.pull_remote_file_with_local_path(
                batch,
                idx as u32,
                None,
                &save_dir,
                true,
                Some(local_rel.as_path()),
            ) {
                Ok(id) => {
                    ids.insert(id);
                    roots.insert(id, root);
                }
                Err(e) => {
                    failed += 1;
                    log::warn!("拉取远端剪贴板条目 {} 失败: {e}", entry.name);
                }
            }
        }
        if ids.is_empty() {
            self.set_notice("远端剪贴板中没有可下载的文件或目录");
            return;
        }
        self.pending_clipboard_dl = ids.clone();
        self.pending_clipboard_roots = roots;
        self.pending_clipboard_paths.clear();
        self.pending_clipboard_failed.clear();
        self.set_notice(if failed == 0 {
            format!("正在从远端剪贴板下载 {} 个条目…", ids.len())
        } else {
            format!("正在下载 {} 个条目（{} 个拉取失败）…", ids.len(), failed)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 顶层目录映射同时避让磁盘与同批预留名称() {
        let base = std::env::temp_dir().join(format!(
            "restdesk-top-map-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(base.join("资料夹")).unwrap();
        let mut reserved = HashSet::new();
        let first = unique_top_in_batch(&base, "资料夹", &reserved);
        assert_eq!(first, base.join("资料夹 (1)"));
        reserved.insert(first.file_name().unwrap().to_string_lossy().to_string());
        let second = unique_top_in_batch(&base, "资料夹 (1)", &reserved);
        assert_eq!(second, base.join("资料夹 (1) (1)"));
        let plain = unique_top_in_batch(&base, "notes.txt", &reserved);
        assert_eq!(plain, base.join("notes.txt"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
