//! 定制版本硬限制配置（参照 RustDesk `hard_config` / `conn-type`）。
//!
//! 与普通用户设置不同，硬配置不通过界面修改，也不随用户配置文件保存；程序启动时从
//! 可执行文件同目录的 `hard_config.toml`（或环境变量 `RESTDESKLOCAL_HARD_CONFIG` 指定的路径）
//! 读取。当前支持 `conn-type = "incoming" | "outgoing"`：
//! - `incoming`：仅被控模式，本机只接受其他设备连接，禁止主动发起传出连接；
//! - `outgoing`：仅主控模式，本机只用于连接其他设备，不启动被控端/后台服务 worker，
//!   局域网发现只被动接收、不公告自身。

use std::path::PathBuf;

/// 定制版本的连接方向限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionMode {
    /// 默认：同时可作为主控端与被控端。
    #[default]
    Normal,
    /// 仅被控模式（RustDesk `conn-type = "incoming"`）。
    IncomingOnly,
    /// 仅主控模式（RustDesk `conn-type = "outgoing"`）。
    OutgoingOnly,
}

impl ConnectionMode {
    /// 是否仅被控模式。
    pub fn is_incoming_only(self) -> bool {
        self == Self::IncomingOnly
    }

    /// 是否仅主控模式。
    pub fn is_outgoing_only(self) -> bool {
        self == Self::OutgoingOnly
    }
}

/// 硬配置文件名（放在可执行文件同目录）。
pub const HARD_CONFIG_FILE_NAME: &str = "hard_config.toml";

/// 解析硬配置文本中的 `conn-type` 字段。
///
/// 兼容 TOML 形式的 `conn-type = "incoming"` / 单引号 / 无引号写法，忽略空行与 `#` 注释；
/// 未知取值或未配置时回退为 [`ConnectionMode::Normal`]。
pub fn parse_connection_mode(content: &str) -> ConnectionMode {
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key != "conn-type" && key != "conn_type" {
            continue;
        }
        let value = value
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_ascii_lowercase();
        return match value.as_str() {
            "incoming" => ConnectionMode::IncomingOnly,
            "outgoing" => ConnectionMode::OutgoingOnly,
            _ => ConnectionMode::Normal,
        };
    }
    ConnectionMode::Normal
}

/// 返回硬配置文件路径：优先环境变量 `RESTDESKLOCAL_HARD_CONFIG`，否则为可执行文件同目录。
pub fn hard_config_path() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("RESTDESKLOCAL_HARD_CONFIG") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(HARD_CONFIG_FILE_NAME)))
}

/// 读取本机硬配置的连接方向限制；文件不存在或读取失败时按默认模式处理。
pub fn connection_mode() -> ConnectionMode {
    let Some(path) = hard_config_path() else {
        return ConnectionMode::Normal;
    };
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            let mode = parse_connection_mode(&content);
            if mode != ConnectionMode::Normal {
                log::info!("已加载硬配置 {}：conn-type={:?}", path.display(), mode);
            }
            mode
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => ConnectionMode::Normal,
        Err(e) => {
            log::warn!("读取硬配置 {} 失败，按默认模式运行: {e}", path.display());
            ConnectionMode::Normal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 解析硬配置连接方向() {
        assert_eq!(
            parse_connection_mode("conn-type = \"incoming\"\n"),
            ConnectionMode::IncomingOnly
        );
        assert_eq!(
            parse_connection_mode("# 注释\nconn-type = 'outgoing' # 行尾注释\n"),
            ConnectionMode::OutgoingOnly
        );
        assert_eq!(
            parse_connection_mode("conn-type = incoming"),
            ConnectionMode::IncomingOnly
        );
        assert_eq!(
            parse_connection_mode("conn-type = \"normal\""),
            ConnectionMode::Normal
        );
        assert_eq!(parse_connection_mode(""), ConnectionMode::Normal);
        assert_eq!(
            parse_connection_mode("other = 1\nconn_type=OUTGOING\n"),
            ConnectionMode::OutgoingOnly
        );
        assert_eq!(
            parse_connection_mode("conn-type = \"unknown\""),
            ConnectionMode::Normal
        );
    }

    #[test]
    fn 仅被控与仅主控模式判断() {
        assert!(ConnectionMode::IncomingOnly.is_incoming_only());
        assert!(!ConnectionMode::IncomingOnly.is_outgoing_only());
        assert!(ConnectionMode::OutgoingOnly.is_outgoing_only());
        assert!(!ConnectionMode::OutgoingOnly.is_incoming_only());
        assert!(!ConnectionMode::Normal.is_incoming_only());
        assert!(!ConnectionMode::Normal.is_outgoing_only());
    }
}
