//! 被控端文件接收状态机：接收主控端发来的文件/目录（先写 `.part` 临时文件，校验大小后改名）。
//!
//! 支持相对路径建目录、按文件指纹断点续传（`.part` 与 `.meta` 记录）以及取消清理。
//! 与网络无关的纯文件逻辑，便于单元测试；会话层只负责把帧转成对本模块的调用。

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub use restdesk_protocol::filename::{
    MAX_NAME_CHARS, sanitize_file_name, sanitize_relative_path, unique_path,
};

/// 续传元数据后缀（记录文件指纹，与 `.part` 同目录）。
const META_SUFFIX: &str = ".meta";

/// 正在接收中的文件或目录条目。
struct Incoming {
    id: u32,
    size: u64,
    received: u64,
    /// 目录条目没有打开的文件句柄
    file: Option<File>,
    part_path: Option<PathBuf>,
    meta_path: Option<PathBuf>,
    final_path: PathBuf,
    to_clipboard: bool,
    is_dir: bool,
}

/// 被控端文件接收器（同一时刻只处理一个文件/目录条目）。
pub struct FileReceiver {
    dir: PathBuf,
    incoming: Option<Incoming>,
    /// 已接收完成且要求放入剪贴板的文件（等待 `ClipboardFiles` 帧触发写入）
    clipboard_pending: Vec<PathBuf>,
    /// 最近一次接收完成的路径
    last_finished: Option<PathBuf>,
}

impl FileReceiver {
    /// 创建接收器，文件保存到 `dir`（目录不存在时在首次接收文件时创建）。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            incoming: None,
            clipboard_pending: Vec::new(),
            last_finished: None,
        }
    }

    /// 接收目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 当前是否有文件正在接收。
    pub fn is_receiving(&self) -> bool {
        self.incoming.is_some()
    }

    /// 最近一次成功接收完成的路径。
    pub fn last_finished(&self) -> Option<&Path> {
        self.last_finished.as_deref()
    }

    /// 计算相对路径对应的目标路径（拒绝非法相对路径）。
    fn target_for(&self, base: &Path, name: &str, relative_path: &str) -> Result<PathBuf, String> {
        let rel = if relative_path.trim().is_empty() {
            let clean = sanitize_file_name(name).ok_or_else(|| "文件名无效".to_string())?;
            PathBuf::from(clean)
        } else {
            sanitize_relative_path(relative_path).ok_or_else(|| "文件名无效".to_string())?
        };
        Ok(base.join(rel))
    }

    /// 处理旧的 `FileOffer`（不支持相对路径/目录/续传）：成功返回 `Ok(())`。
    pub fn offer(
        &mut self,
        id: u32,
        name: &str,
        size: u64,
        to_clipboard: bool,
    ) -> Result<(), String> {
        self.offer_resumable(id, name, size, to_clipboard, "", false, None, 0)
            .map(|_| ())
    }

    /// 处理扩展文件/目录条目，返回实际续传偏移（0 表示从头开始）。
    ///
    /// - `relative_path` 非空时按其建子目录，否则使用清洗后的 `name`；
    /// - `is_dir` 为真时创建目录条目（不接收数据块，`finish` 直接成功）；
    /// - `fingerprint` 与已有 `.part.meta` 一致且 `.part` 存在时按已有长度续传（不超过 `offset` 与 `size`）。
    #[allow(clippy::too_many_arguments)]
    pub fn offer_resumable(
        &mut self,
        id: u32,
        name: &str,
        size: u64,
        to_clipboard: bool,
        relative_path: &str,
        is_dir: bool,
        fingerprint: Option<&str>,
        offset: u64,
    ) -> Result<u64, String> {
        self.offer_resumable_in(
            None,
            id,
            name,
            size,
            to_clipboard,
            relative_path,
            is_dir,
            fingerprint,
            offset,
        )
    }

    /// 与 [`Self::offer_resumable`] 相同，但允许指定目标根目录（文件管理器上传到当前远端目录）。
    ///
    /// `base_dir` 为 `None` 或空串时使用默认接收目录；指定时必须为已存在的绝对目录。
    #[allow(clippy::too_many_arguments)]
    pub fn offer_resumable_in(
        &mut self,
        base_dir: Option<&str>,
        id: u32,
        name: &str,
        size: u64,
        to_clipboard: bool,
        relative_path: &str,
        is_dir: bool,
        fingerprint: Option<&str>,
        offset: u64,
    ) -> Result<u64, String> {
        if self.incoming.is_some() {
            return Err("已有文件正在传输，请稍后再试".into());
        }
        let base = match base_dir.map(str::trim).filter(|s| !s.is_empty()) {
            Some(dir) => {
                let path = PathBuf::from(dir);
                if !path.is_absolute() {
                    return Err("目标目录必须为绝对路径".into());
                }
                if !path.is_dir() {
                    return Err("目标目录不存在".into());
                }
                path
            }
            None => self.dir.clone(),
        };
        let target = self.target_for(&base, name, relative_path)?;
        if is_dir {
            if target.exists() && !target.is_dir() {
                return Err("目标路径已存在同名文件".into());
            }
            fs::create_dir_all(&target).map_err(|e| format!("创建目录失败: {e}"))?;
            self.incoming = Some(Incoming {
                id,
                size: 0,
                received: 0,
                file: None,
                part_path: None,
                meta_path: None,
                final_path: target,
                to_clipboard,
                is_dir: true,
            });
            return Ok(0);
        }

        let parent = target
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| "文件名无效".to_string())?;
        let file_name = target
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(sanitize_file_name)
            .ok_or_else(|| "文件名无效".to_string())?;
        fs::create_dir_all(&parent).map_err(|e| format!("创建接收目录失败: {e}"))?;
        let final_path = unique_path(&parent, &file_name);
        let mut part_os = final_path.as_os_str().to_os_string();
        part_os.push(".part");
        let part_path = PathBuf::from(part_os);
        let mut meta_os = part_path.as_os_str().to_os_string();
        meta_os.push(META_SUFFIX);
        let meta_path = PathBuf::from(meta_os);

        // 尝试断点续传：必须提供非空指纹且元数据一致、临时文件存在且大小合法
        let mut resume_from = 0u64;
        if let Some(fp) = fingerprint.filter(|f| !f.is_empty()) {
            let meta_ok = fs::read_to_string(&meta_path)
                .map(|s| s.trim() == fp)
                .unwrap_or(false);
            if meta_ok {
                if let Ok(md) = fs::metadata(&part_path) {
                    if md.is_file() {
                        let len = md.len();
                        if len <= size && len <= offset {
                            resume_from = len;
                        }
                    }
                }
            }
            if resume_from == 0 {
                // 指纹不匹配或临时文件不可用：清理旧残留后从头开始
                let _ = fs::remove_file(&part_path);
                let _ = fs::remove_file(&meta_path);
            }
        } else {
            let _ = fs::remove_file(&meta_path);
        }

        let mut file = if resume_from > 0 {
            let mut f = OpenOptions::new()
                .write(true)
                .open(&part_path)
                .map_err(|e| format!("打开续传文件失败: {e}"))?;
            f.seek(SeekFrom::Start(resume_from))
                .map_err(|e| format!("定位续传偏移失败: {e}"))?;
            f
        } else {
            File::create(&part_path).map_err(|e| format!("创建文件失败: {e}"))?
        };
        if let Some(fp) = fingerprint.filter(|f| !f.is_empty()) {
            if fs::write(&meta_path, fp).is_err() {
                let _ = file.flush();
                drop(file);
                let _ = fs::remove_file(&part_path);
                let _ = fs::remove_file(&meta_path);
                return Err("写入续传元数据失败".into());
            }
        }
        self.incoming = Some(Incoming {
            id,
            size,
            received: resume_from,
            file: Some(file),
            part_path: Some(part_path),
            meta_path: Some(meta_path),
            final_path,
            to_clipboard,
            is_dir: false,
        });
        Ok(resume_from)
    }

    /// 写入一个数据块。编号不匹配时返回错误但不中止当前传输；大小超出或写入失败时中止并清理。
    pub fn write_chunk(&mut self, id: u32, data: &[u8]) -> Result<(), String> {
        let fail_reason = {
            let Some(inc) = self.incoming.as_mut() else {
                return Err("没有正在接收的文件".into());
            };
            if inc.id != id {
                return Err("文件编号不匹配".into());
            }
            if inc.is_dir {
                return Err("目录条目不能写入数据块".into());
            }
            if inc.received.saturating_add(data.len() as u64) > inc.size {
                Some("文件大小超出声明".to_string())
            } else if let Some(file) = inc.file.as_mut() {
                match file.write_all(data) {
                    Ok(()) => {
                        inc.received += data.len() as u64;
                        None
                    }
                    Err(e) => Some(format!("写入文件失败: {e}")),
                }
            } else {
                Some("接收句柄无效".to_string())
            }
        };
        if let Some(reason) = fail_reason {
            self.abort();
            return Err(reason);
        }
        Ok(())
    }

    /// 完成接收：校验字节数并把 `.part` 改名为最终文件（目录条目仅确认目录存在）。
    pub fn finish(&mut self, id: u32) -> Result<PathBuf, String> {
        match self.incoming.as_ref() {
            None => return Err("没有正在接收的文件".into()),
            Some(inc) if inc.id != id => return Err("文件编号不匹配".into()),
            Some(_) => {}
        }
        let inc = self.incoming.take().expect("上面已确认存在正在接收的文件");
        let Incoming {
            mut file,
            received,
            size,
            part_path,
            meta_path,
            mut final_path,
            to_clipboard,
            is_dir,
            ..
        } = inc;
        if is_dir {
            if !final_path.is_dir() {
                return Err("目录不存在".into());
            }
            if to_clipboard {
                self.clipboard_pending.push(final_path.clone());
            }
            self.last_finished = Some(final_path.clone());
            return Ok(final_path);
        }
        if let Some(f) = file.as_mut() {
            let _ = f.flush();
        }
        drop(file);
        let part_path = part_path.expect("文件条目必然有 .part 路径");
        if received != size {
            let _ = fs::remove_file(&part_path);
            if let Some(m) = meta_path {
                let _ = fs::remove_file(m);
            }
            return Err(format!(
                "文件大小不匹配（收到 {received} 字节，声明 {size} 字节）"
            ));
        }
        // 传输期间目标路径可能被同名文件占用，重新选一个不冲突的名字
        if final_path.exists() {
            if let (Some(parent), Some(name)) = (
                final_path.parent(),
                final_path.file_name().and_then(|s| s.to_str()),
            ) {
                final_path = unique_path(parent, name);
            }
        }
        if let Err(e) = fs::rename(&part_path, &final_path) {
            let _ = fs::remove_file(&part_path);
            if let Some(m) = meta_path {
                let _ = fs::remove_file(m);
            }
            return Err(format!("保存文件失败: {e}"));
        }
        if let Some(m) = meta_path {
            let _ = fs::remove_file(m);
        }
        if to_clipboard {
            self.clipboard_pending.push(final_path.clone());
        }
        self.last_finished = Some(final_path.clone());
        Ok(final_path)
    }

    /// 取出（并清空）已接收完成、等待写入剪贴板的路径列表。
    pub fn take_clipboard_files(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.clipboard_pending)
    }

    /// 中止当前接收并删除 `.part` 临时文件与续传元数据（没有正在接收的文件时无操作）。
    pub fn abort(&mut self) {
        if let Some(inc) = self.incoming.take() {
            drop(inc.file);
            if let Some(p) = inc.part_path {
                let _ = fs::remove_file(p);
            }
            if let Some(m) = inc.meta_path {
                let _ = fs::remove_file(m);
            }
        }
    }

    /// 取消当前传输并清理临时文件（供 `FileCancel` 帧调用）。
    pub fn cancel(&mut self, id: u32) -> bool {
        match self.incoming.as_ref() {
            Some(inc) if inc.id == id => {
                self.abort();
                true
            }
            _ => false,
        }
    }

    /// 会话断开时保留已接收的 `.part` 与 `.meta`，供下次同指纹续传。
    pub fn preserve_partial(&mut self) {
        if let Some(mut inc) = self.incoming.take() {
            if let Some(f) = inc.file.as_mut() {
                let _ = f.flush();
            }
            drop(inc.file);
        }
    }
}

impl Drop for FileReceiver {
    fn drop(&mut self) {
        // 未显式调用 preserve_partial 时，析构兜底清理临时文件
        self.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    /// 每个测试使用独立的临时目录，测试结束删除。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "restdesk-file-rx-{}-{}-{}",
                std::process::id(),
                tag,
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn 文件名清洗规则() {
        assert_eq!(
            sanitize_file_name("报告.docx").as_deref(),
            Some("报告.docx")
        );
        // 去掉路径部分
        assert_eq!(
            sanitize_file_name(r"C:\Users\me\a.txt").as_deref(),
            Some("a.txt")
        );
        assert_eq!(
            sanitize_file_name("../../etc/passwd").as_deref(),
            Some("passwd")
        );
        assert_eq!(
            sanitize_file_name("dir/sub/b.bin").as_deref(),
            Some("b.bin")
        );
        // 非法字符替换为下划线
        assert_eq!(
            sanitize_file_name("a<b>c:d\"e|f?g*h.txt").as_deref(),
            Some("a_b_c_d_e_f_g_h.txt")
        );
        assert_eq!(
            sanitize_file_name("tab\there.txt").as_deref(),
            Some("tab_here.txt")
        );
        // 末尾的点与空格去掉
        assert_eq!(sanitize_file_name("name. . .").as_deref(), Some("name"));
        assert_eq!(
            sanitize_file_name("  name.txt   ").as_deref(),
            Some("name.txt")
        );
        // 保留设备名加下划线
        assert_eq!(sanitize_file_name("CON").as_deref(), Some("_CON"));
        assert_eq!(sanitize_file_name("nul.txt").as_deref(), Some("_nul.txt"));
        assert_eq!(sanitize_file_name("COM1.log").as_deref(), Some("_COM1.log"));
        assert_eq!(sanitize_file_name("LPT9").as_deref(), Some("_LPT9"));
        assert_eq!(
            sanitize_file_name("COM10.txt").as_deref(),
            Some("COM10.txt")
        );
        // 非法文件名
        assert_eq!(sanitize_file_name(""), None);
        assert_eq!(sanitize_file_name("   "), None);
        assert_eq!(sanitize_file_name("."), None);
        assert_eq!(sanitize_file_name(".."), None);
        assert_eq!(sanitize_file_name(r"dir\"), None);
        assert_eq!(sanitize_file_name("..."), None);
        assert_eq!(sanitize_file_name(r#""quoted""#).as_deref(), Some("quoted"));
        // 超长截断到 120 个字符
        let long = format!("{}.txt", "长".repeat(200));
        let cleaned = sanitize_file_name(&long).unwrap();
        assert_eq!(cleaned.chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn 唯一文件名避让已有文件() {
        let tmp = TempDir::new("unique");
        let dir = tmp.path();
        assert_eq!(unique_path(dir, "a.txt"), dir.join("a.txt"));
        fs::write(dir.join("a.txt"), "x").unwrap();
        assert_eq!(unique_path(dir, "a.txt"), dir.join("a (1).txt"));
        fs::write(dir.join("a (1).txt"), "x").unwrap();
        assert_eq!(unique_path(dir, "a.txt"), dir.join("a (2).txt"));
        // 无扩展名
        fs::write(dir.join("README"), "x").unwrap();
        assert_eq!(unique_path(dir, "README"), dir.join("README (1)"));
        // 多个点
        fs::write(dir.join("archive.tar.gz"), "x").unwrap();
        assert_eq!(
            unique_path(dir, "archive.tar.gz"),
            dir.join("archive.tar (1).gz")
        );
        // 以点开头且无其它点：视为无扩展名
        assert_eq!(unique_path(dir, ".gitignore"), dir.join(".gitignore"));
    }

    #[test]
    fn 正常接收文件并写入剪贴板待办() {
        let tmp = TempDir::new("ok");
        let recv_dir = tmp.path().join("recv");
        let mut rx = FileReceiver::new(&recv_dir);
        assert!(!rx.is_receiving());
        assert_eq!(rx.dir(), recv_dir.as_path());
        assert!(rx.last_finished().is_none());

        rx.offer(7, "报告.txt", 11, true).unwrap();
        assert!(rx.is_receiving());
        rx.write_chunk(7, b"hello ").unwrap();
        rx.write_chunk(7, b"world").unwrap();
        let path = rx.finish(7).unwrap();
        assert!(!rx.is_receiving());
        assert_eq!(path, recv_dir.join("报告.txt"));
        assert_eq!(fs::read(&path).unwrap(), b"hello world");
        assert!(!recv_dir.join("报告.txt.part").exists(), "临时文件应已改名");
        assert_eq!(rx.last_finished(), Some(path.as_path()));
        assert_eq!(rx.take_clipboard_files(), vec![path.clone()]);
        assert!(rx.take_clipboard_files().is_empty(), "取出后应清空");

        // 同名文件再次接收：自动避让为 "报告 (1).txt"，且 to_clipboard=false 不进剪贴板
        rx.offer(8, "报告.txt", 3, false).unwrap();
        rx.write_chunk(8, b"abc").unwrap();
        let path2 = rx.finish(8).unwrap();
        assert_eq!(path2, recv_dir.join("报告 (1).txt"));
        assert_eq!(fs::read(&path2).unwrap(), b"abc");
        assert!(rx.take_clipboard_files().is_empty());
    }

    #[test]
    fn 空文件也能正常接收() {
        let tmp = TempDir::new("empty");
        let mut rx = FileReceiver::new(tmp.path());
        rx.offer(1, "empty.bin", 0, false).unwrap();
        let path = rx.finish(1).unwrap();
        assert_eq!(fs::read(&path).unwrap().len(), 0);
    }

    #[test]
    fn 非法文件名与忙时拒绝() {
        let tmp = TempDir::new("reject");
        let mut rx = FileReceiver::new(tmp.path());
        assert_eq!(rx.offer(1, "..", 1, false), Err("文件名无效".to_string()));
        assert_eq!(rx.offer(1, "", 1, false), Err("文件名无效".to_string()));
        assert!(!rx.is_receiving());

        rx.offer(2, "a.txt", 5, false).unwrap();
        // 已有文件在接收
        assert!(
            rx.offer(3, "b.txt", 5, false)
                .unwrap_err()
                .contains("已有文件")
        );
        rx.abort();
        assert!(!rx.is_receiving());
    }

    #[test]
    fn 编号不匹配与没有接收任务时的错误() {
        let tmp = TempDir::new("mismatch");
        let mut rx = FileReceiver::new(tmp.path());
        assert!(
            rx.write_chunk(1, b"x")
                .unwrap_err()
                .contains("没有正在接收")
        );
        assert!(rx.finish(1).unwrap_err().contains("没有正在接收"));

        rx.offer(5, "a.txt", 4, false).unwrap();
        // 写入编号不匹配：报错但不中止当前传输
        assert!(rx.write_chunk(6, b"zz").unwrap_err().contains("编号不匹配"));
        assert!(rx.is_receiving());
        // 完成编号不匹配：报错但不中止当前传输
        assert!(rx.finish(6).unwrap_err().contains("编号不匹配"));
        assert!(rx.is_receiving());
        rx.write_chunk(5, b"abcd").unwrap();
        assert_eq!(rx.finish(5).unwrap(), tmp.path().join("a.txt"));
    }

    #[test]
    fn 超出声明大小立即中止并清理临时文件() {
        let tmp = TempDir::new("overflow");
        let mut rx = FileReceiver::new(tmp.path());
        rx.offer(1, "big.bin", 4, false).unwrap();
        rx.write_chunk(1, b"abcd").unwrap();
        let err = rx.write_chunk(1, b"e").unwrap_err();
        assert!(err.contains("超出声明"), "err={err}");
        assert!(!rx.is_receiving());
        assert!(
            !tmp.path().join("big.bin.part").exists(),
            "失败的临时文件应被删除"
        );
        assert!(!tmp.path().join("big.bin").exists());
        // 计数器饱和场景：磁盘上文件被外部改大也不至于 panic
        rx.offer(2, "sat.bin", u64::MAX, false).unwrap();
        rx.write_chunk(2, b"x").unwrap();
        rx.abort();
    }

    #[test]
    fn 大小不匹配时拒绝保存并删除临时文件() {
        let tmp = TempDir::new("short");
        let mut rx = FileReceiver::new(tmp.path());
        rx.offer(1, "short.bin", 10, false).unwrap();
        rx.write_chunk(1, b"abc").unwrap();
        let err = rx.finish(1).unwrap_err();
        assert!(err.contains("大小不匹配"), "err={err}");
        assert!(!rx.is_receiving());
        assert!(!tmp.path().join("short.bin.part").exists());
        assert!(!tmp.path().join("short.bin").exists());
        assert!(rx.last_finished().is_none());
    }

    #[test]
    fn 接收目录不可创建时拒绝并_析构清理半成品() {
        let tmp = TempDir::new("ioerr");
        // 用一个普通文件占住目录位置，使 create_dir_all 失败
        let blocker = tmp.path().join("blocker");
        fs::write(&blocker, "x").unwrap();
        let mut rx = FileReceiver::new(blocker.join("sub"));
        let err = rx.offer(1, "a.txt", 1, false).unwrap_err();
        assert!(err.contains("创建接收目录失败"), "err={err}");
        assert!(!rx.is_receiving());

        // 接收一半时 drop：临时文件应被清理
        let recv_dir = tmp.path().join("recv2");
        {
            let mut rx = FileReceiver::new(&recv_dir);
            rx.offer(1, "half.bin", 10, false).unwrap();
            rx.write_chunk(1, b"12345").unwrap();
            assert!(recv_dir.join("half.bin.part").exists());
        }
        assert!(
            !recv_dir.join("half.bin.part").exists(),
            "Drop 应清理未完成的临时文件"
        );
        assert!(!recv_dir.join("half.bin").exists());
    }

    #[test]
    fn 相对路径建子目录并保留目录结构() {
        let tmp = TempDir::new("rel");
        let recv_dir = tmp.path().join("recv");
        let mut rx = FileReceiver::new(&recv_dir);
        let off = rx
            .offer_resumable(1, "a.txt", 5, false, "docs/sub/a.txt", false, None, 0)
            .unwrap();
        assert_eq!(off, 0);
        rx.write_chunk(1, b"hello").unwrap();
        let path = rx.finish(1).unwrap();
        assert_eq!(path, recv_dir.join("docs").join("sub").join("a.txt"));
        assert_eq!(fs::read(&path).unwrap(), b"hello");

        // 非法相对路径被拒绝
        assert!(
            rx.offer_resumable(2, "x", 1, false, "../evil.txt", false, None, 0)
                .is_err()
        );
        assert!(
            rx.offer_resumable(2, "x", 1, false, "C:/Windows/evil.txt", false, None, 0)
                .is_err()
        );

        // 目录条目：创建目录、finish 成功、不接受数据块
        let off = rx
            .offer_resumable(3, "emptydir", 0, true, "docs/emptydir", true, None, 0)
            .unwrap();
        assert_eq!(off, 0);
        assert!(recv_dir.join("docs").join("emptydir").is_dir());
        assert!(rx.write_chunk(3, b"x").is_err());
        assert!(rx.is_receiving(), "目录条目不因写块错误而中止");
        let dir_path = rx.finish(3).unwrap();
        assert_eq!(dir_path, recv_dir.join("docs").join("emptydir"));
        assert_eq!(rx.take_clipboard_files(), vec![dir_path]);
    }

    #[test]
    fn 指纹匹配时断点续传且不匹配时从头开始() {
        let tmp = TempDir::new("resume");
        let recv_dir = tmp.path().join("recv");
        {
            let mut rx = FileReceiver::new(&recv_dir);
            let off = rx
                .offer_resumable(1, "big.bin", 10, false, "big.bin", false, Some("fp-1"), 0)
                .unwrap();
            assert_eq!(off, 0);
            rx.write_chunk(1, b"12345").unwrap();
            // 模拟会话断开：保留 .part 与 .meta
            rx.preserve_partial();
            assert!(!rx.is_receiving());
            assert!(recv_dir.join("big.bin.part").exists());
            assert!(recv_dir.join("big.bin.part.meta").exists());
        }
        // 重新打开（会话重建），同指纹续传并返回已有偏移
        let mut rx = FileReceiver::new(&recv_dir);
        let off = rx
            .offer_resumable(2, "big.bin", 10, false, "big.bin", false, Some("fp-1"), 5)
            .unwrap();
        assert_eq!(off, 5);
        rx.write_chunk(2, b"67890").unwrap();
        let path = rx.finish(2).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"1234567890");
        assert!(!recv_dir.join("big.bin.part.meta").exists());

        // 指纹不同：清理旧残留并从 0 开始
        {
            let mut rx = FileReceiver::new(&recv_dir);
            rx.offer_resumable(
                3,
                "other.bin",
                10,
                false,
                "other.bin",
                false,
                Some("fp-A"),
                0,
            )
            .unwrap();
            rx.write_chunk(3, b"abc").unwrap();
            rx.preserve_partial();
        }
        let mut rx = FileReceiver::new(&recv_dir);
        let off = rx
            .offer_resumable(
                4,
                "other.bin",
                10,
                false,
                "other.bin",
                false,
                Some("fp-B"),
                3,
            )
            .unwrap();
        assert_eq!(off, 0, "指纹不匹配不应续传");
        rx.write_chunk(4, b"def").unwrap();
        rx.abort();
        assert!(!recv_dir.join("other.bin.part").exists());
    }

    #[test]
    fn 取消指定传输会删除临时文件() {
        let tmp = TempDir::new("cancel");
        let mut rx = FileReceiver::new(tmp.path());
        rx.offer_resumable(9, "c.bin", 10, false, "c.bin", false, Some("fp"), 0)
            .unwrap();
        rx.write_chunk(9, b"12").unwrap();
        assert!(!rx.cancel(8), "编号不匹配不应取消");
        assert!(rx.is_receiving());
        assert!(rx.cancel(9));
        assert!(!rx.is_receiving());
        assert!(!tmp.path().join("c.bin.part").exists());
        assert!(!tmp.path().join("c.bin.part.meta").exists());
    }
}
