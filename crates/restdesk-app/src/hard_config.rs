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

/// 工具栏定制隐藏项（参照 RustDesk 报读的 `hide-toolbar-*` 内置选项）。
///
/// RustDesk 通过签名 `custom.txt` 注入这些内置选项；本项目由同一份 `hard_config.toml`
/// 承载，键名与 RustDesk 保持一致，取值 `Y/true/1/on` 表示隐藏，其余或缺失表示不隐藏。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HideToolbarOptions {
    /// `hide-toolbar-os-password`
    pub os_password: bool,
    /// `hide-toolbar-send-clipboard-keystrokes`
    pub send_clipboard_keystrokes: bool,
    /// `hide-toolbar-view-camera`
    pub view_camera: bool,
    /// `hide-toolbar-terminal`
    pub terminal: bool,
    /// `hide-toolbar-tcp-tunneling`
    pub tcp_tunneling: bool,
    /// `hide-toolbar-switch-sides`
    pub switch_sides: bool,
    /// `hide-toolbar-screenshot`
    pub screenshot: bool,
    /// `hide-toolbar-voice-call`
    pub voice_call: bool,
    /// `hide-toolbar-display-settings`
    pub display_settings: bool,
    /// `hide-toolbar-keyboard-settings`
    pub keyboard_settings: bool,
}

impl HideToolbarOptions {
    /// 是否至少隐藏了一项工具栏功能。
    pub fn any_hidden(self) -> bool {
        self.os_password
            || self.send_clipboard_keystrokes
            || self.view_camera
            || self.terminal
            || self.tcp_tunneling
            || self.switch_sides
            || self.screenshot
            || self.voice_call
            || self.display_settings
            || self.keyboard_settings
    }
}

/// 完整硬配置（连接方向限制 + 工具栏隐藏项）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HardConfig {
    pub conn_mode: ConnectionMode,
    pub hide_toolbar: HideToolbarOptions,
}

fn parse_bool_option(value: &str) -> Option<bool> {
    match value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "y" | "yes" | "true" | "1" | "on" => Some(true),
        "n" | "no" | "false" | "0" | "off" => Some(false),
        _ => None,
    }
}

/// 解析硬配置文本：`conn-type` 与全部 `hide-toolbar-*` 开关。
pub fn parse_hard_config(content: &str) -> HardConfig {
    let mut cfg = HardConfig::default();
    for raw_line in content.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        match key {
            "conn-type" | "conn_type" => {
                let value = value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim()
                    .to_ascii_lowercase();
                cfg.conn_mode = match value.as_str() {
                    "incoming" => ConnectionMode::IncomingOnly,
                    "outgoing" => ConnectionMode::OutgoingOnly,
                    _ => ConnectionMode::Normal,
                };
            }
            "hide-toolbar-os-password" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.os_password = v;
                }
            }
            "hide-toolbar-send-clipboard-keystrokes" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.send_clipboard_keystrokes = v;
                }
            }
            "hide-toolbar-view-camera" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.view_camera = v;
                }
            }
            "hide-toolbar-terminal" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.terminal = v;
                }
            }
            "hide-toolbar-tcp-tunneling" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.tcp_tunneling = v;
                }
            }
            "hide-toolbar-switch-sides" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.switch_sides = v;
                }
            }
            "hide-toolbar-screenshot" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.screenshot = v;
                }
            }
            "hide-toolbar-voice-call" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.voice_call = v;
                }
            }
            "hide-toolbar-display-settings" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.display_settings = v;
                }
            }
            "hide-toolbar-keyboard-settings" => {
                if let Some(v) = parse_bool_option(value) {
                    cfg.hide_toolbar.keyboard_settings = v;
                }
            }
            _ => {}
        }
    }
    cfg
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

/// 读取本机完整硬配置；文件不存在或读取失败时按默认配置处理。
pub fn hard_config() -> HardConfig {
    let Some(path) = hard_config_path() else {
        return HardConfig::default();
    };
    match std::fs::read_to_string(&path) {
        Ok(content) => {
            let cfg = parse_hard_config(&content);
            if cfg.conn_mode != ConnectionMode::Normal {
                log::info!(
                    "已加载硬配置 {}：conn-type={:?}",
                    path.display(),
                    cfg.conn_mode
                );
            }
            if cfg.hide_toolbar.any_hidden() {
                log::info!(
                    "已加载硬配置 {}：工具栏隐藏项 {:?}",
                    path.display(),
                    cfg.hide_toolbar
                );
            }
            cfg
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => HardConfig::default(),
        Err(e) => {
            log::warn!("读取硬配置 {} 失败，按默认配置运行: {e}", path.display());
            HardConfig::default()
        }
    }
}

/// 读取本机硬配置的连接方向限制；文件不存在或读取失败时按默认模式处理。
pub fn connection_mode() -> ConnectionMode {
    hard_config().conn_mode
}

/// 读取工具栏定制隐藏项；文件不存在或读取失败时全部不隐藏。
pub fn hide_toolbar_options() -> HideToolbarOptions {
    hard_config().hide_toolbar
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 解析硬配置连接方向() {
        let mode = |source: &str| parse_hard_config(source).conn_mode;
        assert_eq!(
            mode("conn-type = \"incoming\"\n"),
            ConnectionMode::IncomingOnly
        );
        assert_eq!(
            mode("# 注释\nconn-type = 'outgoing' # 行尾注释\n"),
            ConnectionMode::OutgoingOnly
        );
        assert_eq!(mode("conn-type = incoming"), ConnectionMode::IncomingOnly);
        assert_eq!(mode("conn-type = \"normal\""), ConnectionMode::Normal);
        assert_eq!(mode(""), ConnectionMode::Normal);
        assert_eq!(
            mode("other = 1\nconn_type=OUTGOING\n"),
            ConnectionMode::OutgoingOnly
        );
        assert_eq!(mode("conn-type = \"unknown\""), ConnectionMode::Normal);
    }

    #[test]
    fn 解析工具栏隐藏项() {
        let cfg = parse_hard_config(
            "hide-toolbar-screenshot = \"Y\"\nhide-toolbar-voice-call = true\nhide-toolbar-switch-sides = 1\nhide-toolbar-display-settings = 'Y'\nhide-toolbar-keyboard-settings = on\nhide-toolbar-terminal = off\nhide-toolbar-unknown = \"Y\"\n",
        );
        assert!(cfg.hide_toolbar.screenshot);
        assert!(cfg.hide_toolbar.voice_call);
        assert!(cfg.hide_toolbar.switch_sides);
        assert!(cfg.hide_toolbar.display_settings);
        assert!(cfg.hide_toolbar.keyboard_settings);
        assert!(!cfg.hide_toolbar.terminal);
        assert!(!cfg.hide_toolbar.os_password);
        assert!(cfg.hide_toolbar.any_hidden());
        let all = parse_hard_config(
            "hide-toolbar-os-password = Y\nhide-toolbar-send-clipboard-keystrokes = Y\nhide-toolbar-view-camera = Y\nhide-toolbar-terminal = Y\nhide-toolbar-tcp-tunneling = Y\nhide-toolbar-switch-sides = Y\nhide-toolbar-screenshot = Y\nhide-toolbar-voice-call = Y\nhide-toolbar-display-settings = Y\nhide-toolbar-keyboard-settings = Y\n",
        );
        assert!(all.hide_toolbar.os_password);
        assert!(all.hide_toolbar.send_clipboard_keystrokes);
        assert!(all.hide_toolbar.view_camera);
        assert!(all.hide_toolbar.terminal);
        assert!(all.hide_toolbar.tcp_tunneling);
        assert!(all.hide_toolbar.switch_sides);
        assert!(all.hide_toolbar.screenshot);
        assert!(all.hide_toolbar.voice_call);
        assert!(all.hide_toolbar.display_settings);
        assert!(all.hide_toolbar.keyboard_settings);
        assert_eq!(
            parse_hard_config("conn-type = incoming\nhide-toolbar-screenshot = Y\n").conn_mode,
            ConnectionMode::IncomingOnly
        );
        assert!(!HideToolbarOptions::default().any_hidden());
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
