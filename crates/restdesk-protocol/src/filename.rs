//! 文件名与相对路径清洗的公共实现（被控端接收文件与主控端保存下载共用）。

use std::path::{Path, PathBuf};

/// 文件名最大字符数（超出截断）。
pub const MAX_NAME_CHARS: usize = 120;
/// 相对路径最大层级，避免恶意深层路径。
pub const MAX_RELATIVE_DEPTH: usize = 32;

/// 判断 Windows 保留设备名（`CON`、`PRN`、`AUX`、`NUL`、`COM1`..`COM9`、`LPT1`..`LPT9`，带扩展名也算）。
fn is_reserved_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim()
        .to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        s if s.len() == 4 && (s.starts_with("COM") || s.starts_with("LPT")) => {
            matches!(s.as_bytes()[3], b'1'..=b'9')
        }
        _ => false,
    }
}

/// 清洗单个文件名：
/// - 去掉路径部分（同时兼容 `/` 与 `\`）；
/// - 替换 Windows 非法字符与控制字符为 `_`；
/// - 去掉末尾的点和空格；
/// - 保留设备名前加 `_`；
/// - 超长截断到 120 个字符。
///
/// 清洗后为空（或只是 `.` / `..`）时返回 `None`，表示拒绝该文件名。
pub fn sanitize_file_name(raw: &str) -> Option<String> {
    let last = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('"');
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

/// 在目录 `dir` 下为文件名 `name` 选择一个不冲突的路径：`a.txt` 已存在时依次尝试 `a (1).txt`、`a (2).txt`……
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
    // 极端情况下回退到进程号命名（几乎不会走到）
    let fallback = format!("{stem}-{}.{}", std::process::id(), ext.unwrap_or("dat"));
    dir.join(fallback)
}

/// 清洗并校验跨端传输的相对路径。
///
/// 规则：按 `/` 或 `\` 拆分；拒绝空路径、`.`、`..`、绝对路径（以分隔符开头）与盘符路径；
/// 每一段都经 [`sanitize_file_name`] 清洗；最多 [`MAX_RELATIVE_DEPTH`] 层。
pub fn sanitize_relative_path(raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return None;
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return None;
    }
    let mut out = PathBuf::new();
    let mut count = 0usize;
    for seg in raw.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return None;
        }
        let clean = sanitize_file_name(seg)?;
        out.push(clean);
        count += 1;
        if count > MAX_RELATIVE_DEPTH {
            return None;
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 文件名清洗规则() {
        assert_eq!(
            sanitize_file_name("报告.docx").as_deref(),
            Some("报告.docx")
        );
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
        assert_eq!(
            sanitize_file_name("a<b>c:d\"e|f?g*h.txt").as_deref(),
            Some("a_b_c_d_e_f_g_h.txt")
        );
        assert_eq!(sanitize_file_name("name. . .").as_deref(), Some("name"));
        assert_eq!(sanitize_file_name("CON").as_deref(), Some("_CON"));
        assert_eq!(sanitize_file_name("nul.txt").as_deref(), Some("_nul.txt"));
        assert_eq!(sanitize_file_name("COM1.log").as_deref(), Some("_COM1.log"));
        assert_eq!(sanitize_file_name("LPT9").as_deref(), Some("_LPT9"));
        assert_eq!(
            sanitize_file_name("COM10.txt").as_deref(),
            Some("COM10.txt")
        );
        assert_eq!(sanitize_file_name(""), None);
        assert_eq!(sanitize_file_name("   "), None);
        assert_eq!(sanitize_file_name("."), None);
        assert_eq!(sanitize_file_name(".."), None);
        assert_eq!(sanitize_file_name(r"dir\"), None);
        assert_eq!(sanitize_file_name("..."), None);
        assert_eq!(sanitize_file_name(r#""quoted""#).as_deref(), Some("quoted"));
        let long = format!("{}.txt", "长".repeat(200));
        let cleaned = sanitize_file_name(&long).unwrap();
        assert_eq!(cleaned.chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn 唯一路径规避冲突() {
        let dir = std::env::temp_dir().join(format!("restdesk-fn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p0 = unique_path(&dir, "a.txt");
        assert_eq!(p0, dir.join("a.txt"));
        std::fs::write(&p0, b"1").unwrap();
        let p1 = unique_path(&dir, "a.txt");
        assert_eq!(p1, dir.join("a (1).txt"));
        assert_eq!(
            unique_path(&dir, "archive.tar.gz"),
            dir.join("archive.tar.gz")
        );
        std::fs::write(dir.join("archive.tar.gz"), b"x").unwrap();
        assert_eq!(
            unique_path(&dir, "archive.tar.gz"),
            dir.join("archive.tar (1).gz")
        );
        assert_eq!(unique_path(&dir, ".gitignore"), dir.join(".gitignore"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 相对路径清洗与拒绝非法路径() {
        assert_eq!(
            sanitize_relative_path("docs/sub/a.txt"),
            Some(PathBuf::from("docs").join("sub").join("a.txt"))
        );
        assert_eq!(
            sanitize_relative_path(r"docs\a?.txt"),
            Some(PathBuf::from("docs").join("a_.txt"))
        );
        assert_eq!(sanitize_relative_path("../a.txt"), None);
        assert_eq!(sanitize_relative_path("a/../../b"), None);
        assert_eq!(sanitize_relative_path("C:/Windows/a.txt"), None);
        assert_eq!(sanitize_relative_path("/etc/passwd"), None);
        assert_eq!(sanitize_relative_path("\\\\server\\share"), None);
        assert_eq!(sanitize_relative_path(""), None);
        assert_eq!(sanitize_relative_path("./"), None);
        let deep = vec!["d"; MAX_RELATIVE_DEPTH + 1].join("/");
        assert_eq!(sanitize_relative_path(&deep), None);
        let max = vec!["d"; MAX_RELATIVE_DEPTH].join("/");
        assert!(sanitize_relative_path(&max).is_some());
    }
}
