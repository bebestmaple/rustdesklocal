//! 应用配置：设备码、端口、自动发现开关、密码模式、默认帧率与画质、加密模式与系统集成选项。
//!
//! 配置文件以 JSON 保存在 `%APPDATA%\restdesk-local\config.json`，
//! 首次启动时自动生成设备码并落盘。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use restdesk_protocol::{DEFAULT_CONTROL_PORT, DEFAULT_DISCOVERY_PORT, EncryptionMode, device};
use serde::{Deserialize, Serialize};

/// 最近连接记录（最多保留 [`MAX_RECENT`] 条）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentEntry {
    /// 连接地址（`IP:端口`）
    pub addr: String,
    /// 设备名称（局域网发现的主机名或手动输入的地址）
    pub hostname: String,
    /// 最近连接时间（Unix 毫秒时间戳，仅用于展示与排序）
    #[serde(default)]
    pub last_time_ms: u64,
}

/// 最近连接与收藏的最大条数。
pub const MAX_RECENT: usize = 12;

/// 运行时配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// 本机设备码（9 位数字）
    pub device_id: String,
    /// 控制端口（TCP）
    pub control_port: u16,
    /// 发现端口（UDP）
    pub discovery_port: u16,
    /// 是否启用局域网自动发现（UDP 广播/查询）；关闭后仍可通过输入 IP 直接连接
    pub discovery_enabled: bool,
    /// 固定访问密码；为空表示每次启动生成随机 6 位密码
    pub fixed_password: String,
    /// 默认推流帧率上限（1..=60）
    pub fps: u8,
    /// 默认 JPEG 质量（10..=95）
    pub quality: u8,
    /// 被控端传输加密设置（关闭 / 优先 / 强制，默认优先）
    pub encryption_mode: EncryptionMode,
    /// 远程会话开启隐私屏时默认同时锁定被控端本机键鼠
    pub privacy_lock_input: bool,
    /// 远程会话默认开启 Unicode/输入法文本直传
    pub text_input_mode: bool,
    /// 关闭主窗口时最小化到系统托盘（后台继续提供被控服务）
    pub minimize_to_tray: bool,
    /// 启动后直接隐藏到系统托盘
    pub start_minimized: bool,
    /// 收藏的设备地址列表（`IP:端口`）
    pub favorites: Vec<String>,
    /// 最近连接记录（最近在前）
    pub recent: Vec<RecentEntry>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_id: String::new(),
            control_port: DEFAULT_CONTROL_PORT,
            discovery_port: DEFAULT_DISCOVERY_PORT,
            discovery_enabled: true,
            fixed_password: String::new(),
            fps: 15,
            quality: 70,
            encryption_mode: EncryptionMode::Preferred,
            privacy_lock_input: false,
            text_input_mode: true,
            minimize_to_tray: true,
            start_minimized: false,
            favorites: Vec::new(),
            recent: Vec::new(),
        }
    }
}

impl AppConfig {
    /// 记录一次成功连接：写入最近连接（按地址去重、最近在前、超过上限截断）。
    pub fn record_recent(&mut self, addr: &str, hostname: &str, now_ms: u64) {
        let addr = addr.trim();
        if addr.is_empty() {
            return;
        }
        self.recent.retain(|r| r.addr != addr);
        self.recent.insert(
            0,
            RecentEntry {
                addr: addr.to_string(),
                hostname: hostname.to_string(),
                last_time_ms: now_ms,
            },
        );
        self.recent.truncate(MAX_RECENT);
    }

    /// 切换某个地址的收藏状态，返回切换后是否已收藏。
    pub fn toggle_favorite(&mut self, addr: &str) -> bool {
        let addr = addr.trim();
        if addr.is_empty() {
            return false;
        }
        if let Some(pos) = self.favorites.iter().position(|a| a == addr) {
            self.favorites.remove(pos);
            false
        } else {
            self.favorites.push(addr.to_string());
            true
        }
    }

    /// 是否已收藏某个地址。
    pub fn is_favorite(&self, addr: &str) -> bool {
        self.favorites.iter().any(|a| a == addr)
    }
}

impl AppConfig {
    /// 从文件加载配置；文件不存在或内容损坏时返回默认配置。
    pub fn load(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<AppConfig>(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    log::warn!("配置文件 {} 解析失败（{e}），使用默认配置", path.display());
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    /// 保存配置（自动创建父目录）。
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        fs::write(path, text)
    }

    /// 修正不合法的字段：返回是否发生了修改。
    ///
    /// - 设备码为空或格式非法：由种子稳定派生（或随机）
    /// - 端口为 0：恢复默认端口
    /// - 帧率、质量越界：夹紧到合法范围
    /// - 固定密码长度不合法（非空但不在 4..=64）：清空（回退为随机密码）
    pub fn sanitize(&mut self, seed: &str) -> bool {
        let mut changed = false;
        if device::normalize_device_id(&self.device_id).is_err() {
            self.device_id = if seed.trim().is_empty() {
                device::random_device_id()
            } else {
                device::generate_device_id(seed)
            };
            changed = true;
        }
        if self.control_port == 0 {
            self.control_port = DEFAULT_CONTROL_PORT;
            changed = true;
        }
        if self.discovery_port == 0 {
            self.discovery_port = DEFAULT_DISCOVERY_PORT;
            changed = true;
        }
        let fps = self.fps.clamp(1, 60);
        if fps != self.fps {
            self.fps = fps;
            changed = true;
        }
        let quality = self.quality.clamp(10, 95);
        if quality != self.quality {
            self.quality = quality;
            changed = true;
        }
        if !self.fixed_password.is_empty() {
            let p = self.fixed_password.trim();
            if p.len() < 4 || p.len() > 64 {
                self.fixed_password.clear();
                changed = true;
            } else if p != self.fixed_password {
                self.fixed_password = p.to_string();
                changed = true;
            }
        }
        // 收藏与最近连接：去掉空白项并截断到上限，避免配置文件被异常数据撑大
        let before_fav = self.favorites.len();
        self.favorites.retain(|a| !a.trim().is_empty());
        self.favorites.dedup();
        if self.favorites.len() != before_fav {
            changed = true;
        }
        if self.recent.len() > MAX_RECENT {
            self.recent.truncate(MAX_RECENT);
            changed = true;
        }
        changed
    }

    /// 加载配置并修复不合法字段；文件不存在或发生修复时写回磁盘。
    pub fn load_or_init(path: &Path, seed: &str) -> Self {
        let existed = path.exists();
        let mut cfg = Self::load(path);
        let changed = cfg.sanitize(seed);
        if changed || !existed {
            if let Err(e) = cfg.save(path) {
                log::warn!("保存配置 {} 失败: {e}", path.display());
            }
        }
        cfg
    }
}

/// 应用数据目录：`%APPDATA%\restdesk-local`（非 Windows 回退到系统临时目录）。
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("restdesk-local")
}

/// 配置文件路径。
pub fn config_path() -> PathBuf {
    data_dir().join("config.json")
}

/// 日志目录。
pub fn log_dir() -> PathBuf {
    data_dir().join("logs")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "restdesk-config-{tag}-{}-{nanos}.json",
            std::process::id()
        ))
    }

    #[test]
    fn 默认配置合法() {
        let c = AppConfig::default();
        assert_eq!(c.control_port, DEFAULT_CONTROL_PORT);
        assert_eq!(c.discovery_port, DEFAULT_DISCOVERY_PORT);
        assert!(c.discovery_enabled, "默认应开启局域网自动发现");
        assert_eq!(c.fps, 15);
        assert_eq!(c.quality, 70);
        assert!(c.fixed_password.is_empty());
    }

    #[test]
    fn 旧版配置缺少自动发现开关时默认开启且关闭状态可持久化() {
        // 模拟旧版 config.json（没有 discovery_enabled 字段）
        let legacy = r#"{"device_id":"123456789","control_port":21118,"discovery_port":21117,"fixed_password":"","fps":15,"quality":70}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert!(cfg.discovery_enabled);

        let path = temp_path("discovery-toggle");
        let mut off = cfg.clone();
        off.discovery_enabled = false;
        off.save(&path).unwrap();
        let loaded = AppConfig::load(&path);
        assert!(!loaded.discovery_enabled);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn 保存与加载往返() {
        let path = temp_path("roundtrip");
        let mut cfg = AppConfig::default();
        cfg.device_id = "123456789".into();
        cfg.control_port = 21119;
        cfg.discovery_port = 21120;
        cfg.fixed_password = "abcd1234".into();
        cfg.fps = 24;
        cfg.quality = 85;
        cfg.save(&path).unwrap();
        let loaded = AppConfig::load(&path);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn 文件不存在或损坏时回退默认值() {
        let missing = temp_path("missing");
        assert_eq!(AppConfig::load(&missing), AppConfig::default());

        let broken = temp_path("broken");
        fs::write(&broken, "{ this is not json").unwrap();
        assert_eq!(AppConfig::load(&broken), AppConfig::default());
        let _ = fs::remove_file(&broken);
    }

    #[test]
    fn 修正非法字段并派生设备码() {
        let mut cfg = AppConfig {
            device_id: "bad".into(),
            control_port: 0,
            discovery_port: 0,
            fixed_password: "ab".into(),
            fps: 0,
            quality: 255,
            ..Default::default()
        };
        let changed = cfg.sanitize("HOST|seed");
        assert!(changed);
        assert_eq!(cfg.device_id, device::generate_device_id("HOST|seed"));
        assert!(device::normalize_device_id(&cfg.device_id).is_ok());
        assert_eq!(cfg.control_port, DEFAULT_CONTROL_PORT);
        assert_eq!(cfg.discovery_port, DEFAULT_DISCOVERY_PORT);
        assert_eq!(cfg.fps, 1);
        assert_eq!(cfg.quality, 95);
        assert!(cfg.fixed_password.is_empty());

        // 已合法的配置不需要修改
        let mut ok = AppConfig::default();
        ok.device_id = "123456789".into();
        assert!(!ok.sanitize("seed"));
    }

    #[test]
    fn 固定密码去除首尾空白并校验长度() {
        let mut cfg = AppConfig {
            fixed_password: "  secret123  ".into(),
            ..Default::default()
        };
        assert!(cfg.sanitize("seed"));
        assert_eq!(cfg.fixed_password, "secret123");

        let mut cfg = AppConfig {
            fixed_password: "x".repeat(65),
            ..Default::default()
        };
        assert!(cfg.sanitize("seed"));
        assert!(cfg.fixed_password.is_empty());
    }

    #[test]
    fn 首次加载自动创建设备码并落盘() {
        let path = temp_path("init");
        let cfg = AppConfig::load_or_init(&path, "MY-PC|abc");
        assert_eq!(cfg.device_id, device::generate_device_id("MY-PC|abc"));
        assert!(path.exists());
        // 再次加载得到相同的设备码
        let again = AppConfig::load_or_init(&path, "OTHER-SEED");
        assert_eq!(again.device_id, cfg.device_id);
        // 空种子时仍能生成合法设备码
        let path2 = temp_path("init-empty");
        let c2 = AppConfig::load_or_init(&path2, "");
        assert!(device::normalize_device_id(&c2.device_id).is_ok());
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&path2);
    }

    #[test]
    fn 旧配置缺少新增字段时使用安全默认值() {
        let legacy = r#"{"device_id":"123456789","control_port":21118,"discovery_port":21117,"fixed_password":"","fps":15,"quality":70}"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.encryption_mode, EncryptionMode::Preferred);
        assert!(!cfg.privacy_lock_input);
        assert!(cfg.text_input_mode);
        assert!(cfg.minimize_to_tray);
        assert!(!cfg.start_minimized);
        assert!(cfg.favorites.is_empty());
        assert!(cfg.recent.is_empty());
    }

    #[test]
    fn 最近连接去重且最近在前并限制条数() {
        let mut cfg = AppConfig::default();
        for i in 0..(MAX_RECENT + 3) {
            cfg.record_recent(&format!("192.168.1.{}:21118", i + 1), "PC", i as u64);
        }
        assert_eq!(cfg.recent.len(), MAX_RECENT);
        assert_eq!(
            cfg.recent[0].addr,
            format!("192.168.1.{}:21118", MAX_RECENT + 3)
        );
        // 重复地址去重并移到最前
        cfg.record_recent("192.168.1.5:21118", "NEW", 999);
        assert_eq!(cfg.recent[0].hostname, "NEW");
        assert_eq!(
            cfg.recent
                .iter()
                .filter(|r| r.addr == "192.168.1.5:21118")
                .count(),
            1
        );
        // 空地址忽略
        let n = cfg.recent.len();
        cfg.record_recent("  ", "x", 1);
        assert_eq!(cfg.recent.len(), n);
    }

    #[test]
    fn 收藏地址可切换与查询() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.is_favorite("192.168.1.20:21118"));
        assert!(cfg.toggle_favorite("192.168.1.20:21118"));
        assert!(cfg.is_favorite("192.168.1.20:21118"));
        assert!(!cfg.toggle_favorite("192.168.1.20:21118"));
        assert!(!cfg.is_favorite("192.168.1.20:21118"));
        assert!(!cfg.toggle_favorite(""));
    }

    #[test]
    fn 数据目录位于_restdesk_local_下() {
        let p = config_path();
        assert!(
            p.ends_with("restdesk-local/config.json") || p.ends_with("restdesk-local\\config.json")
        );
        assert!(log_dir().ends_with("logs"));
    }
}
