//! 被控端文件接收状态机：接收主控端发来的单个文件（先写 `.part` 临时文件，校验大小后改名）。
//!
//! 与网络无关的纯文件逻辑，便于单元测试；会话层只负责把 `FileOffer` / `FileChunk` / `FileDone`
//! 帧转成对本模块的调用。

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

/// 文件名最大字符数（超出截断）。
const MAX_NAME_CHARS: usize = 120;

/// 判断 Windows 保留设备名（`CON`、`PRN`、`AUX`、`NUL`、`COM1`..`COM9`、`LPT1`..`LPT9`，带扩展名也算）。
fn is_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim().to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        s if s.len() == 4 && (s.starts_with("COM") || s.starts_with("LPT")) => {
            matches!(s.as_bytes()[3], b'1'..=b'9')
        }
        _ => false,
    }
}

/// 清洗主控端发来的文件名：
/// - 去掉路径部分（同时兼容 `/` 与 `\`）；
/// - 替换 Windows 非法字符与控制字符为 `_`；
/// - 去掉末尾的点和空格；
/// - 保留设备名前加 `_`；
/// - 超长截断到 120 个字符。
///
/// 清洗后为空（或只是 `.` / `..`）时返回 `None`，表示拒绝该文件名。
pub fn sanitize_file_name(raw: &str) -> Option<String> {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or("").trim().trim_matches('"');
    if last.is_empty() || last == "." || last == ".." {
        return None;
    }
    let mut out = String::with_capacity(last.len());
    for ch in last.chars() {
        let invalid = ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*');
        out.push(if invalid { '_' } else { ch });
    }
    // 末尾的点与空格在 Windows 上会被系统截掉，统一去掉
    while out.ends_with('.') || out.ends_with(' ') {
        out.pop();
    }
    if out.is_empty() || out == "." || out == ".." {
        return None;
    }
    if is_reserved_name(&out) {
        out.insert(0, '_');
    }
    if out.chars().count() > MAX_NAME_CHARS {
        let truncated: String = out.chars().take(MAX_NAME_CHARS).collect();
        out = truncated.trim_end_matches(['.', ' ']).to_string();
        if out.is_empty() {
            return None;
        }
    }
    Some(out)
}

/// 在目录 `dir` 下为文件名 `name` 选择一个不冲突的路径：`a.txt` 已存在时依次尝试 `a (1).txt`、`a (2).txt`…
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    // 拆分主名与扩展名（"archive.tar.gz" 视为主名 "archive.tar" + 扩展名 "gz"）
    let (stem, ext) = match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => (&name[..idx], Some(&name[idx + 1..])),
        _ => (name, None),
    };
    for n in 1..=9999u32 {
        let candidate_name = match ext {
            Some(ext) => format!("{stem} ({n}).{ext}"),
            None => format!("{stem} ({n})"),
        };
        let path = dir.join(candidate_name);
        if !path.exists() {
            return path;
        }
    }
    // 极端情况下回退到时间戳命名（几乎不会走到）
    let fallback = format!("{stem}-{}.{}", std::process::id(), ext.unwrap_or("dat"));
    dir.join(fallback)
}

/// 正在接收中的文件。
struct Incoming {
    id: u32,
    size: u64,
    received: u64,
    file: File,
    part_path: PathBuf,
    final_path: PathBuf,
    to_clipboard: bool,
}

/// 被控端文件接收器（同一时刻只处理一个文件）。
pub struct FileReceiver {
    dir: PathBuf,
    incoming: Option<Incoming>,
    /// 已接收完成且要求放入剪贴板的文件（等待 `ClipboardFiles` 帧触发写入）
    clipboard_pending: Vec<PathBuf>,
    /// 最近一次接收完成的文件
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

    /// 最近一次成功接收完成的文件路径。
    pub fn last_finished(&self) -> Option<&Path> {
        self.last_finished.as_deref()
    }

    /// 处理 `FileOffer`：校验文件名与状态，创建 `.part` 临时文件。返回 `Err(原因)` 表示拒绝本次传输。
    pub fn offer(&mut self, id: u32, name: &str, size: u64, to_clipboard: bool) -> Result<(), String> {
        if self.incoming.is_some() {
            return Err("已有文件正在传输，请稍后再试".into());
        }
        let clean = sanitize_file_name(name).ok_or_else(|| "文件名无效".to_string())?;
        fs::create_dir_all(&self.dir).map_err(|e| format!("创建接收目录失败: {e}"))?;
        let final_path = unique_path(&self.dir, &clean);
        let mut part_os = final_path.as_os_str().to_os_string();
        part_os.push(".part");
        let part_path = PathBuf::from(part_os);
        let file = File::create(&part_path).map_err(|e| format!("创建文件失败: {e}"))?;
        self.incoming = Some(Incoming {
            id,
            size,
            received: 0,
            file,
            part_path,
            final_path,
            to_clipboard,
        });
        Ok(())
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
            if inc.received.saturating_add(data.len() as u64) > inc.size {
                Some("文件大小超出声明".to_string())
            } else if let Err(e) = inc.file.write_all(data) {
                Some(format!("写入文件失败: {e}"))
            } else {
                inc.received += data.len() as u64;
                None
            }
        };
        if let Some(reason) = fail_reason {
            self.abort();
            return Err(reason);
        }
        Ok(())
    }

    /// 完成接收：校验字节数并把 `.part` 改名为最终文件。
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
            mut final_path,
            to_clipboard,
            ..
        } = inc;
        let _ = file.flush();
        drop(file);
        if received != size {
            let _ = fs::remove_file(&part_path);
            return Err(format!("文件大小不匹配（收到 {received} 字节，声明 {size} 字节）"));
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
            return Err(format!("保存文件失败: {e}"));
        }
        if to_clipboard {
            self.clipboard_pending.push(final_path.clone());
        }
        self.last_finished = Some(final_path.clone());
        Ok(final_path)
    }

    /// 取出（并清空）已接收完成、等待写入剪贴板的文件列表。
    pub fn take_clipboard_files(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.clipboard_pending)
    }

    /// 中止当前接收并删除 `.part` 临时文件（没有正在接收的文件时无操作）。
    pub fn abort(&mut self) {
        if let Some(inc) = self.incoming.take() {
            drop(inc.file);
            let _ = fs::remove_file(&inc.part_path);
        }
    }
}

impl Drop for FileReceiver {
    fn drop(&mut self) {
        // 会话结束时未接收完的临时文件一并清理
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
        assert_eq!(sanitize_file_name("报告.docx").as_deref(), Some("报告.docx"));
        // 去掉路径部分
        assert_eq!(sanitize_file_name(r"C:\Users\me\a.txt").as_deref(), Some("a.txt"));
        assert_eq!(sanitize_file_name("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(sanitize_file_name("dir/sub/b.bin").as_deref(), Some("b.bin"));
        // 非法字符替换为下划线
        assert_eq!(
            sanitize_file_name("a<b>c:d\"e|f?g*h.txt").as_deref(),
            Some("a_b_c_d_e_f_g_h.txt")
        );
        assert_eq!(sanitize_file_name("tab\there.txt").as_deref(), Some("tab_here.txt"));
        // 末尾的点与空格去掉
        assert_eq!(sanitize_file_name("name. . .").as_deref(), Some("name"));
        assert_eq!(sanitize_file_name("  name.txt   ").as_deref(), Some("name.txt"));
        // 保留设备名加下划线
        assert_eq!(sanitize_file_name("CON").as_deref(), Some("_CON"));
        assert_eq!(sanitize_file_name("nul.txt").as_deref(), Some("_nul.txt"));
        assert_eq!(sanitize_file_name("COM1.log").as_deref(), Some("_COM1.log"));
        assert_eq!(sanitize_file_name("LPT9").as_deref(), Some("_LPT9"));
        assert_eq!(sanitize_file_name("COM10.txt").as_deref(), Some("COM10.txt"));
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
        assert_eq!(unique_path(dir, "archive.tar.gz"), dir.join("archive.tar (1).gz"));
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
        assert!(rx.offer(3, "b.txt", 5, false).unwrap_err().contains("已有文件"));
        rx.abort();
        assert!(!rx.is_receiving());
    }

    #[test]
    fn 编号不匹配与没有接收任务时的错误() {
        let tmp = TempDir::new("mismatch");
        let mut rx = FileReceiver::new(tmp.path());
        assert!(rx.write_chunk(1, b"x").unwrap_err().contains("没有正在接收"));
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
        assert!(!tmp.path().join("big.bin.part").exists(), "失败的临时文件应被删除");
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
        assert!(!recv_dir.join("half.bin.part").exists(), "Drop 应清理未完成的临时文件");
        assert!(!recv_dir.join("half.bin").exists());
    }
}