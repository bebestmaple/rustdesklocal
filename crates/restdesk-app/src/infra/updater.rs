//! 自动更新：通过 GitHub Releases 检查并下载新版本 Windows 可执行文件。
//!
//! 参照 RustDesk 的自动更新机制：启动时或手动检查最新版本，下载后校验 SHA256，
//! 替换当前程序并重新启动。仅 Windows 提供网络下载与自替换，其它平台为安全降级。

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// 最新版本发布信息（解析 GitHub Releases API 得到）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    /// 去掉前缀 `v` 的版本号，例如 `0.2.0`
    pub version: String,
    /// 原始标签名，例如 `v0.2.0`
    pub tag: String,
    /// 新版可执行文件下载地址
    pub exe_url: String,
    /// 对应的 SHA256 校验文件下载地址（可选）
    pub sha256_url: Option<String>,
    /// 版本说明
    pub notes: String,
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// 解析版本号（支持 `v1.2.3`、`1.2.3-beta.1`），返回 `(主, 次, 修订)`。
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let s = text.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next().unwrap_or(s);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// 判断 `latest` 是否比 `current` 新。
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// 解析 GitHub `releases/latest` 响应；没有新版本返回 `Ok(None)`。
pub fn parse_latest_release(
    json: &str,
    current_version: &str,
) -> Result<Option<UpdateInfo>, String> {
    let release: Release =
        serde_json::from_str(json).map_err(|e| format!("解析版本信息失败：{e}"))?;
    let version = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    if parse_version(&version).is_none() {
        return Err(format!("无法识别的版本号：{}", release.tag_name));
    }
    if !is_newer(&version, current_version) {
        return Ok(None);
    }
    let exe_asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("RustDeskLocal.exe"))
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"))
        })
        .ok_or_else(|| "最新版本未提供 Windows 可执行文件".to_string())?;
    let sha_name = format!("{}.sha256", exe_asset.name);
    let sha256_url = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&sha_name))
        .map(|a| a.browser_download_url.clone());
    Ok(Some(UpdateInfo {
        version,
        tag: release.tag_name,
        exe_url: exe_asset.browser_download_url.clone(),
        sha256_url,
        notes: release.body,
    }))
}

/// 计算数据的 SHA256 十六进制小写字符串。
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// 从 `sha256sum` 风格文本（`<hex>  <文件名>`）中提取摘要。
pub fn parse_sha256_text(text: &str) -> Option<String> {
    let token = text.split_whitespace().next()?;
    if token.len() == 64 && token.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

/// 检查最新版本；有更新返回 `Ok(Some(info))`，已是最新返回 `Ok(None)`。
pub fn check_for_update(current_version: &str) -> Result<Option<UpdateInfo>, String> {
    let body = http::get(RELEASE_API_URL, 512 * 1024)?;
    let text = String::from_utf8(body).map_err(|_| "版本信息不是有效的 UTF-8".to_string())?;
    parse_latest_release(&text, current_version)
}

/// 下载新版可执行文件、校验 SHA256 并保存到临时目录。
pub fn download_update(info: &UpdateInfo, current_version: &str) -> Result<PathBuf, String> {
    let data = http::get(&info.exe_url, 200 * 1024 * 1024)?;
    if let Some(sha_url) = &info.sha256_url {
        let sha_text = http::get(sha_url, 4096)?;
        let expected = String::from_utf8_lossy(&sha_text);
        let expected =
            parse_sha256_text(&expected).ok_or_else(|| "更新包的校验文件格式无效".to_string())?;
        let actual = sha256_hex(&data);
        if actual != expected {
            return Err(format!(
                "更新包校验失败（期望 {expected}，实际 {actual}），已丢弃下载内容"
            ));
        }
    } else {
        log::warn!("最新版本未提供 SHA256 校验文件，跳过校验");
    }
    let dir = std::env::temp_dir().join("RustDeskLocal-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建更新临时目录失败：{e}"))?;
    let path = dir.join(format!("RustDeskLocal-{}.exe", info.version));
    std::fs::write(&path, &data).map_err(|e| format!("写入更新文件失败：{e}"))?;
    log::info!(
        "已下载新版本 {}（{} 字节，当前 {}）",
        info.version,
        data.len(),
        current_version
    );
    Ok(path)
}

/// 用已下载的新版可执行文件替换当前程序并启动新进程。
///
/// 调用成功后当前进程应尽快退出；Windows 下先把正在运行的程序重命名为 `.old`
/// 再写入新文件，失败时尝试恢复备份。
pub fn install_and_restart(downloaded: &Path) -> Result<(), String> {
    let current = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败：{e}"))?;
    let backup = current.with_extension("exe.old");
    let _ = std::fs::remove_file(&backup);
    if current.exists() {
        std::fs::rename(&current, &backup)
            .map_err(|e| format!("替换程序失败（可能没有写入权限，请以管理员身份运行）：{e}"))?;
    }
    if let Err(e) = std::fs::copy(downloaded, &current) {
        let _ = std::fs::rename(&backup, &current);
        return Err(format!("写入新版本失败：{e}"));
    }
    match std::process::Command::new(&current).spawn() {
        Ok(_) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&current);
            let _ = std::fs::rename(&backup, &current);
            Err(format!("启动新版本失败：{e}"))
        }
    }
}

/// 清理上次更新留下的 `.old` 备份（退出后旧程序不再被占用）。
pub fn cleanup_old_exe() {
    if let Ok(current) = std::env::current_exe() {
        let backup = current.with_extension("exe.old");
        if backup.exists() {
            let _ = std::fs::remove_file(backup);
        }
    }
}

/// GitHub 最新 Release API 地址。
pub const RELEASE_API_URL: &str =
    "https://api.github.com/repos/bebestmaple/rustdesklocal/releases/latest";

#[cfg(windows)]
mod http {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use windows_sys::Win32::Networking::WinHttp::{
        INTERNET_DEFAULT_HTTPS_PORT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE, WinHttpCloseHandle, WinHttpConnect,
        WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable, WinHttpQueryHeaders,
        WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
    };

    struct Handle(*mut c_void);

    impl Drop for Handle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 句柄由 WinHTTP API 返回，且仅在此处关闭一次。
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 发起 HTTPS GET 请求（限制最大响应体大小），返回响应体。
    pub fn get(url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        if !url.starts_with("https://") {
            return Err("自动更新仅允许 HTTPS 地址".to_string());
        }
        // 解析主机与请求路径
        let (host, path) = parse_https_url(url)?;
        let agent = wide("RustDeskLocal-Updater");
        let host_w = wide(host);
        let path_w = wide(path);
        let version = wide("HTTP/1.1");
        let get_method = wide("GET");
        let headers = wide("Accept: application/vnd.github+json\r\nUser-Agent: RustDeskLocal\r\n");
        // SAFETY: WinHTTP 调用参数均为有效指针或空指针，响应缓冲区大小受控。
        unsafe {
            let session = Handle(WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                null_mut(),
                null_mut(),
                0,
            ));
            if session.0.is_null() {
                return Err("初始化 WinHTTP 失败".to_string());
            }
            WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
            let connect = Handle(WinHttpConnect(
                session.0,
                host_w.as_ptr(),
                INTERNET_DEFAULT_HTTPS_PORT,
                0,
            ));
            if connect.0.is_null() {
                return Err(format!("连接更新服务器失败：{host}"));
            }
            let request = Handle(WinHttpOpenRequest(
                connect.0,
                get_method.as_ptr(),
                path_w.as_ptr(),
                version.as_ptr(),
                null_mut(),
                null_mut(),
                WINHTTP_FLAG_SECURE,
            ));
            if request.0.is_null() {
                return Err("创建更新请求失败".to_string());
            }
            let header_len = (headers.len() - 1) * 2;
            if WinHttpSendRequest(
                request.0,
                headers.as_ptr(),
                header_len as u32,
                null_mut(),
                0,
                0,
                0,
            ) == 0
            {
                return Err(format!("发送更新请求失败：{}", last_error()));
            }
            if WinHttpReceiveResponse(request.0, null_mut()) == 0 {
                return Err(format!("接收更新响应失败：{}", last_error()));
            }
            let mut status: u32 = 0;
            let mut status_len = std::mem::size_of::<u32>() as u32;
            if WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null_mut(),
                &mut status as *mut u32 as *mut c_void,
                &mut status_len,
                null_mut(),
            ) == 0
            {
                return Err(format!("读取更新响应状态失败：{}", last_error()));
            }
            if status != 200 {
                return Err(format!("更新服务器返回 HTTP {status}"));
            }
            let mut out: Vec<u8> = Vec::new();
            loop {
                let mut available: u32 = 0;
                if WinHttpQueryDataAvailable(request.0, &mut available) == 0 {
                    return Err(format!("读取更新数据失败：{}", last_error()));
                }
                if available == 0 {
                    break;
                }
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining == 0 {
                    return Err(format!("更新数据超过大小上限（{max_bytes} 字节）"));
                }
                let to_read = (available as usize).min(remaining).min(64 * 1024);
                let mut buf = vec![0u8; to_read];
                let mut read: u32 = 0;
                if WinHttpReadData(
                    request.0,
                    buf.as_mut_ptr() as *mut c_void,
                    to_read as u32,
                    &mut read,
                ) == 0
                {
                    return Err(format!("下载更新数据失败：{}", last_error()));
                }
                if read == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..read as usize]);
            }
            Ok(out)
        }
    }

    fn last_error() -> String {
        format!(
            "错误码 {}",
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
        )
    }

    /// 拆分 `https://host[:port]/path`，返回 `(host[:port], /path)`。
    fn parse_https_url(url: &str) -> Result<(&str, &str), String> {
        let rest = url
            .strip_prefix("https://")
            .ok_or_else(|| "自动更新地址必须为 HTTPS".to_string())?;
        let (host, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if host.is_empty() {
            return Err("更新地址缺少主机名".to_string());
        }
        // 只允许标准 GitHub 域名，避免任意地址下载可执行文件
        let host_no_port = host.split(':').next().unwrap_or(host);
        if !host_no_port.eq_ignore_ascii_case("api.github.com")
            && !host_no_port.eq_ignore_ascii_case("github.com")
            && !host_no_port.eq_ignore_ascii_case("objects.githubusercontent.com")
        {
            return Err(format!("不允许从该地址下载更新：{host_no_port}"));
        }
        Ok((host, path))
    }
}

#[cfg(not(windows))]
mod http {
    pub fn get(_url: &str, _max_bytes: usize) -> Result<Vec<u8>, String> {
        Err("自动更新仅支持 Windows".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 版本号解析与比较() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("0.1.0-beta.1"), Some((0, 1, 0)));
        assert_eq!(parse_version("1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("bad"), None);
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("0.0.9", "0.1.0"));
    }

    #[test]
    fn 解析最新发布并挑选可执行文件与校验文件() {
        let json = r#"{
            "tag_name": "v0.2.0",
            "body": "更新说明",
            "assets": [
                {"name": "RustDeskLocal-0.2.0-windows-x64.zip", "browser_download_url": "https://github.com/x/y/releases/download/v0.2.0/a.zip"},
                {"name": "RustDeskLocal.exe", "browser_download_url": "https://github.com/x/y/releases/download/v0.2.0/RustDeskLocal.exe"},
                {"name": "RustDeskLocal.exe.sha256", "browser_download_url": "https://github.com/x/y/releases/download/v0.2.0/RustDeskLocal.exe.sha256"}
            ]
        }"#;
        let info = parse_latest_release(json, "0.1.0").unwrap().unwrap();
        assert_eq!(info.version, "0.2.0");
        assert_eq!(info.tag, "v0.2.0");
        assert!(info.exe_url.ends_with("RustDeskLocal.exe"));
        assert!(info.sha256_url.as_deref().unwrap().ends_with(".sha256"));
        assert_eq!(info.notes, "更新说明");
        // 已是最新版本
        assert!(parse_latest_release(json, "0.2.0").unwrap().is_none());
        // 缺少可执行文件
        let bad = r#"{"tag_name":"v0.3.0","assets":[]}"#;
        assert!(parse_latest_release(bad, "0.1.0").is_err());
        // 非法版本号
        assert!(parse_latest_release(r#"{"tag_name":"nightly"}"#, "0.1.0").is_err());
    }

    #[test]
    fn 校验和解析与摘要计算() {
        let data = b"hello rustdesk local";
        let hex = sha256_hex(data);
        assert_eq!(hex.len(), 64);
        assert_eq!(
            parse_sha256_text(&format!("{hex}  RustDeskLocal.exe\n")),
            Some(hex)
        );
        assert!(parse_sha256_text("not-a-hash").is_none());
    }
}
