//! 独立远程文件管理器的目录操作（参照 RustDesk 文件传输界面的目录导航、新建文件夹与删除）。
//!
//! 所有操作都在被控端执行，且要求绝对路径，避免相对路径误操作到被控端进程工作目录。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use restdesk_protocol::{DirEntryInfo, DirOp, DirRequest, DirResponse};

/// 获取被控端用户主目录。
pub fn host_home_dir() -> PathBuf {
    let from_env = if cfg!(windows) {
        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
    } else {
        std::env::var_os("HOME")
    };
    if let Some(dir) = from_env {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// 规范化显示路径：尽量去掉 Windows 的 `\\?\` 扩展前缀，统一目录分隔符。
fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy().to_string();
    text.strip_prefix(r"\\?\").unwrap_or(&text).to_string()
}

/// 校验目标路径必须为绝对路径。
fn require_absolute(path: &str) -> Result<PathBuf, String> {
    if path.trim().is_empty() {
        return Err("路径不能为空".to_string());
    }
    let p = PathBuf::from(path);
    if !p.is_absolute() {
        return Err("路径必须为绝对路径".to_string());
    }
    Ok(p)
}

/// 判断条目是否带隐藏属性：Windows 看隐藏属性位，其它平台看是否以 `.` 开头。
fn is_hidden(name: &str, path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if name.starts_with('.') {
            return true;
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            /// FILE_ATTRIBUTE_HIDDEN
            const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
            return meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0;
        }
        false
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        name.starts_with('.')
    }
}

/// 修改时间转换成 Unix 毫秒；不可用时返回 0。
fn modified_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 列出目录内容：文件夹优先，其次按名称忽略大小写排序。
pub fn list_directory(path: &Path) -> Result<(Option<String>, Vec<DirEntryInfo>), String> {
    let meta =
        fs::metadata(path).map_err(|e| format!("无法访问目录 {}：{e}", display_path(path)))?;
    if !meta.is_dir() {
        return Err(format!("{} 不是目录", display_path(path)));
    }
    let mut entries = Vec::new();
    let iter = fs::read_dir(path).map_err(|e| format!("读取目录失败：{e}"))?;
    for item in iter.flatten() {
        let entry_path = item.path();
        let name = item.file_name().to_string_lossy().to_string();
        // 元数据读取失败时仍展示条目，但大小/时间按 0 处理
        let (is_dir, size, modified) = match fs::metadata(&entry_path) {
            Ok(m) => (
                m.is_dir(),
                if m.is_dir() { 0 } else { m.len() },
                modified_ms(&m),
            ),
            Err(_) => (item.file_type().map(|t| t.is_dir()).unwrap_or(false), 0, 0),
        };
        entries.push(DirEntryInfo {
            hidden: is_hidden(&name, &entry_path),
            name,
            path: display_path(&entry_path),
            is_dir,
            size,
            modified_ms: modified,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(display_path);
    Ok((parent, entries))
}

/// 校验新建目录名是否符合 Windows 常见文件命名限制。
fn validate_new_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name == "." || name == ".." {
        return Err("目录名无效".to_string());
    }
    if name
        .chars()
        .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
    {
        return Err("目录名包含非法字符".to_string());
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err("目录名不能以空格或点结尾".to_string());
    }
    Ok(())
}

/// 在指定父目录下创建子目录（仅创建一级，父目录必须已存在）。
pub fn create_directory(target: &Path) -> Result<(), String> {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| "目标路径缺少目录名".to_string())?;
    validate_new_name(&name)?;
    let parent = target
        .parent()
        .ok_or_else(|| "目标路径缺少父目录".to_string())?;
    if !parent.is_dir() {
        return Err(format!("父目录不存在：{}", display_path(parent)));
    }
    if target.exists() {
        return Err(format!("同名文件或文件夹已存在：{name}"));
    }
    fs::create_dir(target).map_err(|e| format!("创建目录失败：{e}"))
}

/// 删除文件或目录（目录递归删除；拒绝删除磁盘/共享根目录）。
pub fn delete_path(target: &Path) -> Result<(), String> {
    if target.parent().is_none() {
        return Err("拒绝删除根目录".to_string());
    }
    let meta = fs::symlink_metadata(target).map_err(|e| format!("目标不存在或无法访问：{e}"))?;
    // 符号链接只删除链接本身，不递归跟随目标
    if meta.file_type().is_symlink() {
        if meta.is_dir() {
            fs::remove_dir(target).map_err(|e| format!("删除链接失败：{e}"))
        } else {
            fs::remove_file(target).map_err(|e| format!("删除链接失败：{e}"))
        }
    } else if meta.is_dir() {
        fs::remove_dir_all(target).map_err(|e| format!("删除目录失败：{e}"))
    } else {
        fs::remove_file(target).map_err(|e| format!("删除文件失败：{e}"))
    }
}

/// 重命名文件或目录（仅允许修改同一父目录下的名称，拒绝覆盖已存在目标）。
pub fn rename_path(source: &Path, new_name: &str) -> Result<PathBuf, String> {
    let parent = source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| "拒绝重命名根目录".to_string())?;
    if !source.exists() {
        return Err("目标不存在或无法访问".to_string());
    }
    validate_new_name(new_name)?;
    let target = parent.join(new_name);
    if target == source {
        return Ok(target);
    }
    if target.exists() {
        return Err(format!("同名文件或文件夹已存在：{new_name}"));
    }
    fs::rename(source, &target).map_err(|e| format!("重命名失败：{e}"))?;
    Ok(target)
}

/// 在给定主目录下处理一次文件管理器请求。
pub fn handle_request_with_home(req: &DirRequest, home: &Path) -> DirResponse {
    let home_text = display_path(home);
    let mut resp = DirResponse {
        id: req.id,
        ok: true,
        home: home_text.clone(),
        ..DirResponse::default()
    };
    match req.op {
        DirOp::Home => match list_directory(home) {
            Ok((parent, entries)) => {
                resp.path = home_text;
                resp.parent = parent;
                resp.entries = entries;
            }
            Err(e) => return DirResponse::failure(req.id, e),
        },
        DirOp::List => {
            let target = if req.path.trim().is_empty() {
                home.to_path_buf()
            } else {
                match require_absolute(&req.path) {
                    Ok(p) => p,
                    Err(e) => return DirResponse::failure(req.id, e),
                }
            };
            match list_directory(&target) {
                Ok((parent, entries)) => {
                    resp.path = display_path(&target);
                    resp.parent = parent;
                    resp.entries = entries;
                }
                Err(e) => return DirResponse::failure(req.id, e),
            }
        }
        DirOp::CreateDir => {
            let target = match require_absolute(&req.path) {
                Ok(p) => p,
                Err(e) => return DirResponse::failure(req.id, e),
            };
            if let Err(e) = create_directory(&target) {
                return DirResponse::failure(req.id, e);
            }
            resp.path = display_path(&target);
        }
        DirOp::Delete => {
            let target = match require_absolute(&req.path) {
                Ok(p) => p,
                Err(e) => return DirResponse::failure(req.id, e),
            };
            if let Err(e) = delete_path(&target) {
                return DirResponse::failure(req.id, e);
            }
            resp.path = display_path(&target);
        }
        DirOp::Rename => {
            let source = match require_absolute(&req.path) {
                Ok(p) => p,
                Err(e) => return DirResponse::failure(req.id, e),
            };
            match rename_path(&source, req.target.trim()) {
                Ok(target) => {
                    resp.path = display_path(&target);
                    resp.parent = target.parent().map(display_path);
                }
                Err(e) => return DirResponse::failure(req.id, e),
            }
        }
    }
    resp
}

/// 处理被控端收到的文件管理器请求。
pub fn handle_request(req: &DirRequest) -> DirResponse {
    handle_request_with_home(req, &host_home_dir())
}

/// 返回给主控端的权限不足响应。
pub fn denied_response(id: u32) -> DirResponse {
    DirResponse::failure(id, "被控端未授予文件传输权限")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::SystemTime;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!(
                "restdesk-dir-{tag}-{}-{}-{n}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&base).unwrap();
            Self(base)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn 列出目录_文件夹优先且过滤隐藏项由界面处理() {
        let tmp = TempDir::new("list");
        fs::create_dir(tmp.0.join("zeta")).unwrap();
        fs::create_dir(tmp.0.join("Alpha")).unwrap();
        fs::write(tmp.0.join("b.txt"), b"hello").unwrap();
        fs::write(tmp.0.join(".secret"), b"x").unwrap();
        let resp = handle_request_with_home(
            &DirRequest::new(1, DirOp::List, tmp.0.to_string_lossy()),
            &tmp.0,
        );
        assert!(resp.ok, "{:?}", resp.error);
        assert_eq!(resp.home, tmp.0.to_string_lossy());
        let names: Vec<&str> = resp.entries.iter().map(|e| e.name.as_str()).collect();
        // 文件夹优先且忽略大小写排序，隐藏文件依然返回（由界面“显示隐藏文件”控制）
        assert_eq!(names, vec!["Alpha", "zeta", ".secret", "b.txt"]);
        let dir = resp.entries.iter().find(|e| e.name == "Alpha").unwrap();
        assert!(dir.is_dir);
        assert_eq!(dir.size, 0);
        assert_eq!(
            resp.parent.as_deref(),
            Some(tmp.0.parent().unwrap().to_string_lossy().as_ref())
        );
        let file = resp.entries.iter().find(|e| e.name == "b.txt").unwrap();
        assert!(!file.is_dir);
        assert_eq!(file.size, 5);
        assert!(!file.hidden);
        let secret = resp.entries.iter().find(|e| e.name == ".secret").unwrap();
        assert!(secret.hidden);
    }

    #[test]
    fn 主页返回主目录列表() {
        let tmp = TempDir::new("home");
        fs::write(tmp.0.join("a.txt"), b"1").unwrap();
        let resp = handle_request_with_home(&DirRequest::new(2, DirOp::Home, ""), &tmp.0);
        assert!(resp.ok);
        assert_eq!(resp.path, tmp.0.to_string_lossy());
        assert_eq!(resp.entries.len(), 1);
    }

    #[test]
    fn 新建目录_校验非法名与重复() {
        let tmp = TempDir::new("mkdir");
        let target = tmp.0.join("新建文件夹");
        let req = DirRequest::new(3, DirOp::CreateDir, target.to_string_lossy());
        let resp = handle_request_with_home(&req, &tmp.0);
        assert!(resp.ok, "{:?}", resp.error);
        assert!(target.is_dir());
        assert!(!handle_request_with_home(&req, &tmp.0).ok);
        for bad in ["a<b", "a|b", "a?b", "", "trail."] {
            let bad_target = tmp.0.join(bad);
            let r = handle_request_with_home(
                &DirRequest::new(4, DirOp::CreateDir, bad_target.to_string_lossy()),
                &tmp.0,
            );
            assert!(!r.ok, "应拒绝非法目录名 {bad:?}");
        }
        let missing_parent = handle_request_with_home(
            &DirRequest::new(
                5,
                DirOp::CreateDir,
                tmp.0.join("no").join("x").to_string_lossy(),
            ),
            &tmp.0,
        );
        assert!(!missing_parent.ok);
    }

    #[test]
    fn 删除文件与目录() {
        let tmp = TempDir::new("del");
        let file = tmp.0.join("a.txt");
        fs::write(&file, b"x").unwrap();
        let dir = tmp.0.join("sub");
        fs::create_dir_all(dir.join("deep")).unwrap();
        fs::write(dir.join("deep").join("b.txt"), b"y").unwrap();
        let r = handle_request_with_home(
            &DirRequest::new(6, DirOp::Delete, file.to_string_lossy()),
            &tmp.0,
        );
        assert!(r.ok, "{:?}", r.error);
        assert!(!file.exists());
        let r = handle_request_with_home(
            &DirRequest::new(7, DirOp::Delete, dir.to_string_lossy()),
            &tmp.0,
        );
        assert!(r.ok, "{:?}", r.error);
        assert!(!dir.exists());
        let missing = handle_request_with_home(
            &DirRequest::new(8, DirOp::Delete, tmp.0.join("missing").to_string_lossy()),
            &tmp.0,
        );
        assert!(!missing.ok);
    }

    #[test]
    fn 拒绝相对路径与根目录删除() {
        let tmp = TempDir::new("guard");
        let r = handle_request_with_home(&DirRequest::new(9, DirOp::List, "relative/path"), &tmp.0);
        assert!(!r.ok);
        let root = tmp.0.ancestors().last().unwrap();
        let r = handle_request_with_home(
            &DirRequest::new(10, DirOp::Delete, root.to_string_lossy()),
            &tmp.0,
        );
        assert!(!r.ok);
        assert!(r.error.unwrap().contains("根目录"));
        let r = handle_request_with_home(&DirRequest::new(11, DirOp::CreateDir, ""), &tmp.0);
        assert!(!r.ok);
        let r = handle_request_with_home(
            &DirRequest::new(12, DirOp::List, tmp.0.join("a.txt").to_string_lossy()),
            &tmp.0,
        );
        assert!(!r.ok);
        let denied = denied_response(13);
        assert!(!denied.ok);
        assert!(denied.error.unwrap().contains("权限"));
    }
}
