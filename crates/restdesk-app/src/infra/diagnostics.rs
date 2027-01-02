//! 脱敏诊断包：把配置摘要与脱敏后的桌面端/后台服务日志打包为 ZIP。
//!
//! 诊断包只用于离线排查问题，绝不包含密码、加密密钥、设备码、主机名、IP 地址、
//! 收藏/最近连接设备与 IP 黑白名单等敏感信息。ZIP 使用 STORE（不压缩）格式写入，
//! 不引入额外压缩依赖。

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Value, json};

use crate::config::{self, AppConfig};

/// 诊断包格式版本。
pub const DIAGNOSTICS_FORMAT_VERSION: u32 = 1;

/// 每个日志目录最多收集的文件数（当前日志 + 两份轮转备份）。
const MAX_LOG_FILES_PER_DIR: usize = 3;

/// 导出结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsExport {
    /// 生成的文件路径。
    pub path: PathBuf,
    /// ZIP 内文件总数。
    pub file_count: usize,
    /// 已收集的日志文件数。
    pub log_count: usize,
    /// ZIP 文件字节数。
    pub bytes: u64,
}

/// 导出脱敏诊断包到 `out_path`（通常为 `.zip` 文件）。
pub fn export_diagnostics_zip(
    out_path: &Path,
    cfg: &AppConfig,
    config_path: &Path,
) -> Result<DiagnosticsExport, String> {
    let hostname = restdesk_platform::system::hostname();
    export_diagnostics_zip_with(
        out_path,
        cfg,
        config_path,
        &config::log_dir(),
        &config::service_log_dir(),
        &hostname,
    )
}

/// 可注入日志目录与主机名的导出实现，便于单元测试，不读取真实用户日志。
fn export_diagnostics_zip_with(
    out_path: &Path,
    cfg: &AppConfig,
    config_path: &Path,
    desktop_log_dir: &Path,
    service_log_dir: &Path,
    hostname: &str,
) -> Result<DiagnosticsExport, String> {
    if out_path.as_os_str().is_empty() {
        return Err("诊断包输出路径为空".to_string());
    }
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("创建诊断包输出目录失败：{e}"))?;
    }

    let logs = collect_log_entries(
        &[("desktop", desktop_log_dir), ("service", service_log_dir)],
        &cfg.device_id,
        hostname,
    );
    let log_names: Vec<String> = logs.iter().map(|(name, _)| name.clone()).collect();

    let config_source = if config_path == config::service_config_path() {
        "service"
    } else {
        "user"
    };
    let summary = json!({
        "format": DIAGNOSTICS_FORMAT_VERSION,
        "app": "RustDeskLocal",
        "version": env!("CARGO_PKG_VERSION"),
        "exported_at_utc": crate::infra::logger::format_timestamp(SystemTime::now()),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "hostname": "[已脱敏]",
        "device_id": "[已脱敏]",
        "config_source": config_source,
        "log_files": log_names,
        "notes": [
            "配置摘要仅包含功能开关与非敏感计数，不包含密码、密钥、设备码、IP 地址或路径。",
            "日志中的 IPv4/IPv6 地址、设备码、主机名与用户目录已替换为占位符。"
        ]
    });
    let config_summary = redacted_config_json(cfg);

    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    entries.push((
        "summary.json".to_string(),
        serde_json::to_vec_pretty(&summary).map_err(|e| format!("序列化诊断摘要失败：{e}"))?,
    ));
    entries.push((
        "config.redacted.json".to_string(),
        serde_json::to_vec_pretty(&config_summary)
            .map_err(|e| format!("序列化脱敏配置失败：{e}"))?,
    ));
    entries.extend(logs);
    let files: Vec<String> = entries.iter().map(|(name, _)| name.clone()).collect();
    let manifest = json!({
        "format": DIAGNOSTICS_FORMAT_VERSION,
        "files": files,
    });
    entries.push((
        "manifest.json".to_string(),
        serde_json::to_vec_pretty(&manifest).map_err(|e| format!("序列化诊断清单失败：{e}"))?,
    ));

    let log_count = entries
        .iter()
        .filter(|(name, _)| name.starts_with("logs/"))
        .count();
    let file_count = entries.len();

    let mut file = File::create(out_path).map_err(|e| format!("创建诊断包失败：{e}"))?;
    write_zip_store(&mut file, &entries).map_err(|e| format!("写入诊断包失败：{e}"))?;
    file.flush().map_err(|e| format!("刷新诊断包失败：{e}"))?;
    drop(file);
    let bytes = fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);

    Ok(DiagnosticsExport {
        path: out_path.to_path_buf(),
        file_count,
        log_count,
        bytes,
    })
}

/// 生成脱敏后的配置摘要（只保留开关、枚举与计数，不输出密钥/密码/地址/路径）。
fn redacted_config_json(cfg: &AppConfig) -> Value {
    json!({
        "control_port": cfg.control_port,
        "discovery_port": cfg.discovery_port,
        "discovery_enabled": cfg.discovery_enabled,
        "fps": cfg.fps,
        "quality": cfg.quality,
        "dxgi_capture": cfg.dxgi_capture,
        "adaptive_bitrate": cfg.adaptive_bitrate,
        "video_codec_preference": cfg.video_codec_preference,
        "hardware_codec": cfg.hardware_codec,
        "i444": cfg.i444,
        "one_time_password_len": cfg.one_time_password_len,
        "numeric_one_time_password": cfg.allow_numeric_one_time_password,
        "verification_method": cfg.verification_method,
        "approval_mode": cfg.approval_mode,
        "host_permissions": cfg.host_permissions,
        "encryption_mode": cfg.encryption_mode,
        "privacy_lock_input": cfg.privacy_lock_input,
        "displays_as_individual_windows": cfg.displays_as_individual_windows,
        "allow_monitor_switch_main_toolbar": cfg.allow_monitor_switch_main_toolbar,
        "allow_multi_edge_toolbar_dock": cfg.allow_multi_edge_toolbar_dock,
        "allow_monitor_switch_min_toolbar": cfg.allow_monitor_switch_min_toolbar,
        "collapse_toolbar": cfg.collapse_toolbar,
        "remote_menubar_pinned": cfg.remote_menubar_pinned,
        "peer_toolbar_state_count": cfg.peer_toolbar_states.len(),
        "peer_display_state_count": cfg.peer_display_states.len(),
        "view_style": cfg.view_style,
        "scroll_style": cfg.scroll_style,
        "edge_scroll_edge_thickness": cfg.edge_scroll_edge_thickness,
        "keyboard_mode": cfg.keyboard_mode,
        "keep_awake_outgoing": cfg.keep_awake_outgoing,
        "keep_awake_incoming": cfg.keep_awake_incoming,
        "auto_record_outgoing": cfg.auto_record_outgoing,
        "auto_record_incoming": cfg.auto_record_incoming,
        "remove_wallpaper_incoming": cfg.remove_wallpaper_incoming,
        "auto_disconnect": cfg.auto_disconnect,
        "auto_disconnect_timeout_minutes": cfg.auto_disconnect_timeout_minutes,
        "only_allow_conn_window_open": cfg.only_allow_conn_window_open,
        "confirm_closing_tabs": cfg.confirm_closing_tabs,
        "enable_open_new_connections_in_tabs": cfg.enable_open_new_connections_in_tabs,
        "sync_clipboard_between_sessions": cfg.sync_clipboard_between_sessions,
        "terminal_clipboard_write": cfg.terminal_clipboard_write.as_str(),
        "fixed_password_configured": !cfg.fixed_password.is_empty(),
        "two_factor_enabled": !cfg.totp_secret.is_empty(),
        "unlock_pin_configured": !cfg.unlock_pin.is_empty(),
        "audio_input_selected": !cfg.audio_input.trim().is_empty(),
        "recording_directory_configured": !cfg.recording_dir.trim().is_empty(),
        "service_recording_directory_configured": !cfg.service_recording_dir.trim().is_empty(),
        "trusted_client_count": cfg.trusted_clients.len(),
        "trusted_devices_enabled": cfg.enable_trusted_devices,
        "trust_token_count": cfg.trust_tokens.len(),
        "ip_whitelist_count": cfg.ip_whitelist.len(),
        "ip_blacklist_count": cfg.ip_blacklist.len(),
        "id_whitelist_count": cfg.id_whitelist.len(),
        "favorites_count": cfg.favorites.len(),
        "recent_count": cfg.recent.len(),
        "auto_update_check": cfg.auto_update_check,
        "minimize_to_tray": cfg.minimize_to_tray,
        "start_minimized": cfg.start_minimized,
        "keyboard_shortcuts_enabled": cfg.keyboard_shortcuts.enabled,
        "keyboard_shortcuts_pass_through": cfg.keyboard_shortcuts.pass_through,
        "keyboard_shortcut_binding_count": cfg
            .keyboard_shortcuts
            .bindings
            .as_ref()
            .map(|b| b.len())
            .unwrap_or(0),
    })
}

/// 收集并脱敏日志文件：每个目录最多取 3 个 `.log` / `.log.N` 文件。
fn collect_log_entries(
    dirs: &[(&str, &Path)],
    device_id: &str,
    hostname: &str,
) -> Vec<(String, Vec<u8>)> {
    let mut entries = Vec::new();
    for (prefix, dir) in dirs {
        let Ok(read_dir) = fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<(String, PathBuf)> = read_dir
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let path = entry.path();
                if !path.is_file() {
                    return None;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                let is_log = name.ends_with(".log")
                    || name.rsplit_once(".log.").is_some_and(|(_, n)| {
                        !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
                    });
                if !is_log {
                    return None;
                }
                Some((name, path))
            })
            .collect();
        files.sort_by(|a, b| a.0.cmp(&b.0));
        files.truncate(MAX_LOG_FILES_PER_DIR);
        for (name, path) in files {
            let raw = match fs::read(&path) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(_) => continue,
            };
            let sanitized = sanitize_log_text(&raw, device_id, hostname);
            entries.push((format!("logs/{prefix}/{name}"), sanitized.into_bytes()));
        }
    }
    entries
}

/// 对日志文本脱敏：替换设备码、主机名、Windows 用户目录用户名与 IP 地址。
pub fn sanitize_log_text(text: &str, device_id: &str, hostname: &str) -> String {
    let mut out = text.to_string();
    let device_id = device_id.trim();
    if device_id.len() >= 6 {
        out = out.replace(device_id, "[设备码]");
    }
    let hostname = hostname.trim();
    if hostname.len() >= 4 {
        out = out.replace(hostname, "[主机名]");
        let lower = hostname.to_ascii_lowercase();
        if lower != hostname {
            out = out.replace(&lower, "[主机名]");
        }
        let upper = hostname.to_ascii_uppercase();
        if upper != hostname && upper != lower {
            out = out.replace(&upper, "[主机名]");
        }
    }
    let out = redact_user_paths(&out);
    let out = redact_bracketed_ipv6(&out);
    redact_ipv4(&out)
}

/// 把 `C:\Users\<用户名>` / `/Users/<用户名>` 中的用户名替换为 `[用户]`。
fn redact_user_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut copied = 0usize;
    while i + 7 <= bytes.len() {
        let is_user_path = (bytes[i] == b'\\'
            && starts_with_ignore_ascii_case(&bytes[i..], b"\\users\\"))
            || (bytes[i] == b'/' && starts_with_ignore_ascii_case(&bytes[i..], b"/users/"));
        if is_user_path {
            out.push_str(&input[copied..i]);
            out.push_str(&input[i..i + 7]);
            out.push_str("[用户]");
            let mut j = i + 7;
            while j < bytes.len()
                && !matches!(
                    bytes[j],
                    b'\\' | b'/' | b'"' | b'\'' | b']' | b')' | b',' | b';'
                )
                && !bytes[j].is_ascii_whitespace()
            {
                j += 1;
            }
            copied = j;
            i = j;
            continue;
        }
        i += 1;
    }
    out.push_str(&input[copied..]);
    out
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len()
        && haystack
            .iter()
            .zip(needle)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// 替换 `[fe80::1]` 这类带方括号的 IPv6 地址；不碰 `[INFO]` 等普通方括号文本。
fn redact_bracketed_ipv6(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut copied = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b']') {
                let end = i + 1 + rel_end;
                let inner = &bytes[i + 1..end];
                if inner.contains(&b':')
                    && inner.iter().all(|&b| {
                        b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'%' | b'-')
                    })
                {
                    out.push_str(&input[copied..i]);
                    out.push_str("[IP]");
                    copied = end + 1;
                    i = copied;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&input[copied..]);
    out
}

/// 替换文本中的合法 IPv4 地址（如 `192.168.1.23`、`127.0.0.1:21118` 中的地址部分）。
fn redact_ipv4(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut copied = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let prev_ok = i == 0
                || (!bytes[i - 1].is_ascii_alphanumeric()
                    && bytes[i - 1] != b'.'
                    && bytes[i - 1] != b'_');
            if prev_ok && let Some(end) = parse_ipv4_end(bytes, i) {
                out.push_str(&input[copied..i]);
                out.push_str("[IP]");
                copied = end;
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&input[copied..]);
    out
}

/// 从 `start` 开始尝试解析一个 IPv4 地址，成功返回结束位置（不含端口）。
fn parse_ipv4_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    for octet in 0..4 {
        let begin = pos;
        let mut value = 0u32;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() && pos - begin < 3 {
            value = value * 10 + u32::from(bytes[pos] - b'0');
            pos += 1;
        }
        if pos == begin || value > 255 {
            return None;
        }
        if octet < 3 {
            if pos >= bytes.len() || bytes[pos] != b'.' {
                return None;
            }
            pos += 1;
        }
    }
    if pos < bytes.len() && (bytes[pos].is_ascii_digit() || bytes[pos] == b'.') {
        return None;
    }
    Some(pos)
}

/// 以 STORE（不压缩）方式写 ZIP，文件名使用 UTF-8 标记。
fn write_zip_store(file: &mut File, entries: &[(String, Vec<u8>)]) -> io::Result<()> {
    if entries.len() > u16::MAX as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "诊断包文件数量过多",
        ));
    }
    let mut central = Vec::new();
    let mut offset: u32 = 0;
    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        if name_bytes.len() > u16::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "诊断包内文件名过长",
            ));
        }
        let size = u32::try_from(data.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "诊断包单个文件过大"))?;
        let crc = crc32(data);
        let flags: u16 = 0x0800; // UTF-8 文件名
        let method: u16 = 0; // STORE
        let time: u16 = 0;
        let date: u16 = 0x0021; // 1980-01-01，避免依赖本地时区

        let mut local = Vec::with_capacity(30 + name_bytes.len());
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        local.extend_from_slice(&20u16.to_le_bytes());
        local.extend_from_slice(&flags.to_le_bytes());
        local.extend_from_slice(&method.to_le_bytes());
        local.extend_from_slice(&time.to_le_bytes());
        local.extend_from_slice(&date.to_le_bytes());
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(name_bytes);
        file.write_all(&local)?;
        file.write_all(data)?;

        let mut header = Vec::with_capacity(46 + name_bytes.len());
        header.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        header.extend_from_slice(&20u16.to_le_bytes()); // 创建版本
        header.extend_from_slice(&20u16.to_le_bytes()); // 解压所需版本
        header.extend_from_slice(&flags.to_le_bytes());
        header.extend_from_slice(&method.to_le_bytes());
        header.extend_from_slice(&time.to_le_bytes());
        header.extend_from_slice(&date.to_le_bytes());
        header.extend_from_slice(&crc.to_le_bytes());
        header.extend_from_slice(&size.to_le_bytes());
        header.extend_from_slice(&size.to_le_bytes());
        header.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes()); // extra
        header.extend_from_slice(&0u16.to_le_bytes()); // comment
        header.extend_from_slice(&0u16.to_le_bytes()); // disk
        header.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        header.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        header.extend_from_slice(&offset.to_le_bytes());
        header.extend_from_slice(name_bytes);
        central.extend_from_slice(&header);

        let local_len = u32::try_from(local.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "诊断包头过大"))?;
        offset = offset
            .checked_add(local_len)
            .and_then(|v| v.checked_add(size))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "诊断包过大"))?;
    }
    let central_offset = offset;
    let central_size = u32::try_from(central.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "诊断包目录过大"))?;
    file.write_all(&central)?;

    let mut eocd = Vec::with_capacity(22);
    eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    eocd.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    eocd.extend_from_slice(&central_size.to_le_bytes());
    eocd.extend_from_slice(&central_offset.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    file.write_all(&eocd)
}

/// 标准 IEEE CRC32（ZIP 使用）。
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "restdesk-diag-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn crc32_标准校验值() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn 日志脱敏替换设备码主机名用户目录与地址() {
        let text = "[INFO] 设备 123456789 主机 DESKTOP-ABC 来自 192.168.1.23:54321 与 [fe80::1]:21118，路径 C:\\Users\\Alice\\AppData 和 /Users/bob/file";
        let got = sanitize_log_text(text, "123456789", "DESKTOP-ABC");
        assert!(got.contains("[设备码]"));
        assert!(got.contains("[主机名]"));
        assert!(got.contains("[IP]:54321"));
        assert!(got.contains("[IP]:21118"));
        assert!(got.contains("C:\\Users\\[用户]\\AppData"));
        assert!(got.contains("/Users/[用户]/file"));
        for secret in [
            "123456789",
            "DESKTOP-ABC",
            "192.168.1.23",
            "fe80::1",
            "Alice",
            "bob",
        ] {
            assert!(!got.contains(secret), "仍包含敏感信息 {secret}: {got}");
        }
        // 版本号、时间与普通方括号不应被误伤
        assert_eq!(
            sanitize_log_text("[INFO] v0.1.0 12:34:56", "123456789", "DESKTOP-ABC"),
            "[INFO] v0.1.0 12:34:56"
        );
    }

    #[test]
    fn 导出诊断包含摘要脱敏配置与日志且压缩包可结构校验() {
        let dir = temp_dir("export");
        let desktop_logs = dir.join("desktop-logs");
        let service_logs = dir.join("service-logs");
        fs::create_dir_all(&desktop_logs).unwrap();
        fs::create_dir_all(&service_logs).unwrap();
        fs::write(
            desktop_logs.join("restdesk.log"),
            "[INFO] 本机 987654321 来自 10.0.0.8，路径 C:\\Users\\tester\\x\n",
        )
        .unwrap();
        fs::write(
            service_logs.join("service.log"),
            "[WARN] 主机 TEST-HOST-999 连接 [fd00::2]:21118\n",
        )
        .unwrap();
        // 非日志文件不应被打进诊断包
        fs::write(service_logs.join("config.json"), "secret").unwrap();

        let mut cfg = AppConfig::default();
        cfg.device_id = "987654321".to_string();
        cfg.fixed_password = "p@ssw0rd".to_string();
        cfg.totp_secret = "SECRET".to_string();
        cfg.unlock_pin = "246810".to_string();
        cfg.ip_whitelist.push("192.168.1.0/24".to_string());
        cfg.id_whitelist.push("222333444".to_string());
        cfg.favorites.push("10.0.0.9:21118".to_string());
        cfg.audio_input = "麦克风阵列".to_string();
        cfg.recording_dir = r"C:\Users\tester\Videos".to_string();
        cfg.sync_clipboard_between_sessions = true;

        let out = dir.join("nested").join("diag.zip");
        let report = export_diagnostics_zip_with(
            &out,
            &cfg,
            &config::config_path(),
            &desktop_logs,
            &service_logs,
            "TEST-HOST-999",
        )
        .unwrap();
        assert_eq!(report.log_count, 2);
        assert_eq!(report.file_count, 5);
        assert!(report.bytes > 0);
        let raw = fs::read(&out).unwrap();
        assert_eq!(&raw[..4], b"PK\x03\x04");
        assert_eq!(&raw[raw.len() - 22..raw.len() - 18], b"PK\x05\x06");
        let text = String::from_utf8_lossy(&raw);
        for name in [
            "summary.json",
            "config.redacted.json",
            "manifest.json",
            "logs/desktop/restdesk.log",
            "logs/service/service.log",
        ] {
            assert!(text.contains(name), "诊断包缺少 {name}");
        }
        for secret in [
            "p@ssw0rd",
            "SECRET",
            "246810",
            "987654321",
            "TEST-HOST-999",
            "10.0.0.8",
            "192.168.1.0/24",
            "222333444",
            "10.0.0.9:21118",
            "麦克风阵列",
            r"C:\Users\tester\Videos",
            "C:\\Users\\tester\\x",
            "fd00::2",
            "secret",
        ] {
            assert!(!text.contains(secret), "诊断包泄露敏感内容：{secret}");
        }
        // 明确保留了可用信息
        assert!(text.contains("fixed_password_configured"));
        assert!(text.contains("\"fixed_password_configured\": true"));
        assert!(text.contains("\"ip_whitelist_count\": 1"));
        assert!(text.contains("\"id_whitelist_count\": 1"));
        assert!(text.contains("\"unlock_pin_configured\": true"));
        assert!(text.contains("\"sync_clipboard_between_sessions\": true"));
        assert!(text.contains("\"enable_open_new_connections_in_tabs\": true"));
        assert!(text.contains("C:\\Users\\[用户]\\x"));
        let _ = fs::remove_dir_all(&dir);
    }
}
