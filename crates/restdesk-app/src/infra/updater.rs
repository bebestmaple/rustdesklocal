//! 自动更新：通过 GitHub Releases 检查并下载新版本 Windows 可执行文件。
//!
//! 参照 RustDesk 的自动更新机制：Release 附带独立签名的更新元数据
//! （`rustdesklocal-update.json` 与 `.sig`），客户端先用内嵌 Ed25519 公钥验签，
//! 再依据元数据中的大小与 SHA256 校验下载内容，替换当前程序并重新启动。
//! 仅 Windows 提供网络下载与自替换，其它平台为安全降级。

use restdesk_update::{
    RELEASE_BASE_URL, TRUSTED_UPDATE_PUBLIC_KEY, UPDATE_METADATA_FILE, UPDATE_SIGNATURE_FILE,
    VerificationRequirements, WINDOWS_X64_EXE, validate_release_id,
    verify_update_metadata_with_key,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// 已验证的新版本发布信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    /// 去掉前缀 `v` 的版本号，例如 `0.2.0`
    pub version: String,
    /// 原始标签名，例如 `v0.2.0`
    pub tag: String,
    /// 新版可执行文件下载地址（来自已验签的更新元数据）
    pub artifact_url: String,
    /// 新版可执行文件字节数
    pub artifact_size: u64,
    /// 新版可执行文件 SHA256（小写十六进制）
    pub artifact_sha256: String,
    /// 版本说明
    pub notes: String,
}

/// 通过 GitHub Releases API 发现的候选版本（尚未获取签名元数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReleaseCandidate {
    version: String,
    tag: String,
    notes: String,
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

/// 解析 GitHub `releases/latest` 响应并检查是否存在带签名元数据的新版本。
fn parse_release_candidate(
    json: &str,
    current_version: &str,
) -> Result<Option<ReleaseCandidate>, String> {
    let release: Release =
        serde_json::from_str(json).map_err(|e| format!("解析版本信息失败：{e}"))?;
    let tag = release.tag_name.trim().to_string();
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    if parse_version(&version).is_none() {
        return Err(format!("无法识别的版本号：{}", release.tag_name));
    }
    if !is_newer(&version, current_version) {
        return Ok(None);
    }
    validate_release_id(&tag, &version).map_err(|e| format!("发布标签无效：{e}"))?;
    let has_metadata = release
        .assets
        .iter()
        .any(|a| a.name == UPDATE_METADATA_FILE);
    let has_signature = release
        .assets
        .iter()
        .any(|a| a.name == UPDATE_SIGNATURE_FILE);
    if !has_metadata || !has_signature {
        return Err("最新版本未提供签名更新元数据".to_string());
    }
    Ok(Some(ReleaseCandidate {
        version,
        tag,
        notes: release.body,
    }))
}

/// 拼出某次 Release 的签名更新元数据与签名文件地址。
fn metadata_sidecar_urls(tag: &str) -> (String, String) {
    let prefix = format!("{RELEASE_BASE_URL}/{tag}/");
    (
        format!("{prefix}{UPDATE_METADATA_FILE}"),
        format!("{prefix}{UPDATE_SIGNATURE_FILE}"),
    )
}

/// 使用指定公钥验证更新元数据并生成界面使用的更新信息。
fn resolve_update_with_key(
    candidate: &ReleaseCandidate,
    metadata_bytes: &[u8],
    signature_bytes: &[u8],
    trusted_public_key: &[u8; 32],
) -> Result<UpdateInfo, String> {
    let prefix = format!("{RELEASE_BASE_URL}/{}/", candidate.tag);
    let requirements = VerificationRequirements {
        expected_version: &candidate.version,
        expected_release_id: &candidate.tag,
        expected_artifact_url_prefix: &prefix,
        artifact: WINDOWS_X64_EXE,
    };
    let verified = verify_update_metadata_with_key(
        metadata_bytes,
        signature_bytes,
        &requirements,
        trusted_public_key,
    )
    .map_err(|e| format!("更新包验签失败：{e}"))?;
    Ok(UpdateInfo {
        version: verified.artifact.version,
        tag: candidate.tag.clone(),
        artifact_url: verified.artifact.url,
        artifact_size: verified.artifact.size,
        artifact_sha256: verified.artifact.sha256,
        notes: candidate.notes.clone(),
    })
}

/// 使用内嵌公钥验证更新元数据并生成更新信息。
fn resolve_update(
    candidate: &ReleaseCandidate,
    metadata_bytes: &[u8],
    signature_bytes: &[u8],
) -> Result<UpdateInfo, String> {
    resolve_update_with_key(
        candidate,
        metadata_bytes,
        signature_bytes,
        &TRUSTED_UPDATE_PUBLIC_KEY,
    )
}

/// 检查最新版本；先读取 Release API，再下载并验证签名元数据。
/// 有更新返回 `Ok(Some(info))`，已是最新返回 `Ok(None)`。
pub fn check_for_update(current_version: &str) -> Result<Option<UpdateInfo>, String> {
    let body = http::get(RELEASE_API_URL, 512 * 1024)?;
    let text = String::from_utf8(body).map_err(|_| "版本信息不是有效的 UTF-8".to_string())?;
    let Some(candidate) = parse_release_candidate(&text, current_version)? else {
        return Ok(None);
    };
    let (metadata_url, signature_url) = metadata_sidecar_urls(&candidate.tag);
    let metadata_bytes = http::get(&metadata_url, 1024 * 1024)
        .map_err(|e| format!("下载签名更新元数据失败：{e}"))?;
    let signature_bytes =
        http::get(&signature_url, 64 * 1024).map_err(|e| format!("下载更新签名失败：{e}"))?;
    resolve_update(&candidate, &metadata_bytes, &signature_bytes).map(Some)
}

/// 校验下载内容的大小与 SHA256 是否与已验签元数据一致。
fn validate_downloaded_artifact(info: &UpdateInfo, data: &[u8]) -> Result<(), String> {
    if data.len() as u64 != info.artifact_size {
        return Err(format!(
            "更新包大小与签名元数据不一致（期望 {} 字节，实际 {} 字节），已丢弃下载内容",
            info.artifact_size,
            data.len()
        ));
    }
    let actual = restdesk_update::sha256_bytes(data);
    if actual != info.artifact_sha256 {
        return Err(format!(
            "更新包校验失败（期望 {}，实际 {actual}），已丢弃下载内容",
            info.artifact_sha256
        ));
    }
    Ok(())
}

/// 下载新版可执行文件、按已验签元数据校验大小与 SHA256 并保存到临时目录。
pub fn download_update(info: &UpdateInfo, current_version: &str) -> Result<PathBuf, String> {
    let data = http::get(&info.artifact_url, 200 * 1024 * 1024)?;
    validate_downloaded_artifact(info, &data)?;
    let dir = std::env::temp_dir().join("RustDeskLocal-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建更新临时目录失败：{e}"))?;
    let path = dir.join(format!("RustDeskLocal-{}.exe", info.version));
    std::fs::write(&path, &data).map_err(|e| format!("写入更新文件失败：{e}"))?;
    log::info!(
        "已下载并验证新版本 {}（{} 字节，当前 {}）",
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
    use ed25519_dalek::SigningKey;
    use restdesk_update::{
        UpdateArtifact, artifact_from_path, build_metadata, encode_base64, release_artifact_url,
        sha256_bytes, sign_metadata_bytes, stable_json,
    };

    const TEST_SEED: [u8; 32] = [7u8; 32];

    fn test_key() -> (SigningKey, [u8; 32]) {
        let key = SigningKey::from_bytes(&TEST_SEED);
        let public = key.verifying_key().to_bytes();
        (key, public)
    }

    fn candidate() -> ReleaseCandidate {
        ReleaseCandidate {
            version: "0.2.0".to_string(),
            tag: "v0.2.0".to_string(),
            notes: "更新说明".to_string(),
        }
    }

    fn signed_update(artifact_bytes: &[u8]) -> (ReleaseCandidate, Vec<u8>, Vec<u8>, [u8; 32]) {
        let (key, public) = test_key();
        let file_name = "RustDeskLocal.exe";
        let artifact = UpdateArtifact {
            platform: "windows".to_string(),
            arch: "x86_64".to_string(),
            format: "exe".to_string(),
            url: release_artifact_url(RELEASE_BASE_URL, "v0.2.0", file_name),
            file_name: file_name.to_string(),
            size: artifact_bytes.len() as u64,
            sha256: sha256_bytes(artifact_bytes),
        };
        let metadata = build_metadata(
            RELEASE_BASE_URL,
            "v0.2.0",
            "0.2.0",
            "2026-12-27T10:00:00Z",
            vec![artifact],
        )
        .unwrap();
        let metadata_bytes = stable_json(&metadata).unwrap();
        let signature_bytes = stable_json(&sign_metadata_bytes(&metadata_bytes, &key)).unwrap();
        (candidate(), metadata_bytes, signature_bytes, public)
    }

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
    fn 解析最新发布并检查签名元数据资产() {
        let json = r#"{
            "tag_name": "v0.2.0",
            "body": "更新说明",
            "assets": [
                {"name": "RustDeskLocal.exe"},
                {"name": "rustdesklocal-update.json"},
                {"name": "rustdesklocal-update.json.sig"}
            ]
        }"#;
        let candidate = parse_release_candidate(json, "0.1.0").unwrap().unwrap();
        assert_eq!(candidate.version, "0.2.0");
        assert_eq!(candidate.tag, "v0.2.0");
        assert_eq!(candidate.notes, "更新说明");
        // 已是最新版本
        assert!(parse_release_candidate(json, "0.2.0").unwrap().is_none());
        // 缺少签名更新元数据
        let missing = r#"{"tag_name":"v0.3.0","assets":[{"name":"RustDeskLocal.exe"}]}"#;
        let err = parse_release_candidate(missing, "0.1.0").unwrap_err();
        assert!(err.contains("签名更新元数据"), "{err}");
        // 缺少签名文件
        let missing_sig =
            r#"{"tag_name":"v0.3.0","assets":[{"name":"rustdesklocal-update.json"}]}"#;
        let err = parse_release_candidate(missing_sig, "0.1.0").unwrap_err();
        assert!(err.contains("签名更新元数据"), "{err}");
        // 非法版本号
        assert!(parse_release_candidate(r#"{"tag_name":"nightly"}"#, "0.1.0").is_err());
        // 非法标签
        assert!(parse_release_candidate(r#"{"tag_name":"../v0.2.0"}"#, "0.1.0").is_err());
    }

    #[test]
    fn 验签元数据后生成更新信息() {
        let payload = b"new exe bytes";
        let (candidate, metadata_bytes, signature_bytes, public) = signed_update(payload);
        let info = resolve_update_with_key(&candidate, &metadata_bytes, &signature_bytes, &public)
            .unwrap();
        assert_eq!(info.version, "0.2.0");
        assert_eq!(info.tag, "v0.2.0");
        assert_eq!(
            info.artifact_url,
            format!("{RELEASE_BASE_URL}/v0.2.0/RustDeskLocal.exe")
        );
        assert_eq!(info.artifact_size, payload.len() as u64);
        assert_eq!(info.artifact_sha256, sha256_bytes(payload));
        assert_eq!(info.notes, "更新说明");

        // 篡改元数据后应拒绝
        let mut tampered = metadata_bytes.clone();
        let pos = tampered.iter().position(|b| *b == b'2').unwrap();
        tampered[pos] = b'3';
        let err =
            resolve_update_with_key(&candidate, &tampered, &signature_bytes, &public).unwrap_err();
        assert!(err.contains("验签失败"), "{err}");
        // 使用其它公钥应拒绝
        let other_public = SigningKey::from_bytes(&[9u8; 32])
            .verifying_key()
            .to_bytes();
        let err =
            resolve_update_with_key(&candidate, &metadata_bytes, &signature_bytes, &other_public)
                .unwrap_err();
        assert!(err.contains("验签失败"), "{err}");
    }

    #[test]
    fn 下载内容大小与摘要校验() {
        let payload = b"new exe bytes";
        let (candidate, metadata_bytes, signature_bytes, public) = signed_update(payload);
        let info = resolve_update_with_key(&candidate, &metadata_bytes, &signature_bytes, &public)
            .unwrap();
        assert!(validate_downloaded_artifact(&info, payload).is_ok());

        let err = validate_downloaded_artifact(&info, b"short").unwrap_err();
        assert!(err.contains("大小"), "{err}");
        let mut modified = payload.to_vec();
        modified[0] ^= 0xff;
        let err = validate_downloaded_artifact(&info, &modified).unwrap_err();
        assert!(err.contains("校验失败"), "{err}");
    }

    #[test]
    fn 从本地文件生成制品并校验签名工具流程() {
        let dir = std::env::temp_dir().join(format!(
            "restdesk-updater-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("RustDeskLocal.exe");
        std::fs::write(&exe, b"exe-payload").unwrap();
        let artifact =
            artifact_from_path("windows", "x86_64", "exe", &exe, RELEASE_BASE_URL, "v0.2.0")
                .unwrap();
        let metadata = build_metadata(
            RELEASE_BASE_URL,
            "v0.2.0",
            "0.2.0",
            "2026-12-27T10:00:00Z",
            vec![artifact],
        )
        .unwrap();
        let (key, public) = test_key();
        let metadata_bytes = stable_json(&metadata).unwrap();
        let signature_bytes = stable_json(&sign_metadata_bytes(&metadata_bytes, &key)).unwrap();
        let info =
            resolve_update_with_key(&candidate(), &metadata_bytes, &signature_bytes, &public)
                .unwrap();
        assert_eq!(info.artifact_size, b"exe-payload".len() as u64);
        // 签名种子规范 Base64 校验工具可正常编码公钥
        assert!(!encode_base64(&public).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
