//! 轻量文件日志：写入 `<数据目录>/logs/restdesk.log`，单文件超过 2 MiB 轮转，最多保留 3 份。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};

/// 单个日志文件的轮转阈值（2 MiB）。
const MAX_LOG_SIZE: u64 = 2 * 1024 * 1024;
/// 最多保留的历史日志份数（不含当前文件）。
const MAX_BACKUPS: usize = 2;

/// 简单的文件日志器（同时回显到标准错误，便于命令行自检时观察）。
pub struct FileLogger {
    path: PathBuf,
    file: Mutex<Option<File>>,
}

impl FileLogger {
    /// 初始化全局日志器；重复调用时后一次无效（返回 false）。
    pub fn init(path: PathBuf, level: LevelFilter) -> bool {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let logger = FileLogger {
            file: Mutex::new(open_log_file(&path)),
            path,
        };
        if log::set_boxed_logger(Box::new(logger)).is_ok() {
            log::set_max_level(level);
            true
        } else {
            false
        }
    }

    /// 把一行已格式化的日志写入文件（超过阈值先轮转）并回显到标准错误。
    fn write_line(&self, line: &str) {
        let mut guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let need_rotate = fs::metadata(&self.path)
            .map(|m| m.len() > MAX_LOG_SIZE)
            .unwrap_or(false);
        if need_rotate {
            *guard = None;
            rotate(&self.path);
            *guard = open_log_file(&self.path);
        }
        if let Some(file) = guard.as_mut() {
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
        drop(guard);
        // 控制台回显（GUI 无控制台时无副作用）
        eprint!("{line}");
    }
}

/// 把一条日志记录格式化为 `[时间] [级别] 目标 - 内容\n`。
pub fn format_record(record: &Record<'_>) -> String {
    format!(
        "[{}] [{}] {} - {}\n",
        format_timestamp(SystemTime::now()),
        record.level(),
        record.target(),
        record.args()
    )
}

fn open_log_file(path: &Path) -> Option<File> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

/// 日志轮转：`restdesk.log -> restdesk.log.1 -> restdesk.log.2`，超出的最旧文件被删除。
pub fn rotate(path: &Path) {
    let oldest = backup_path(path, MAX_BACKUPS);
    let _ = fs::remove_file(oldest);
    for i in (1..MAX_BACKUPS).rev() {
        let from = backup_path(path, i);
        let to = backup_path(path, i + 1);
        if from.exists() {
            let _ = fs::rename(&from, &to);
        }
    }
    if path.exists() {
        let _ = fs::rename(path, backup_path(path, 1));
    }
}

/// 第 `n` 份备份的文件名（`restdesk.log.1`、`restdesk.log.2` ...）。
pub fn backup_path(path: &Path, n: usize) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format_record(record);
        self.write_line(&line);
    }

    fn flush(&self) {
        if let Some(file) = self.file.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = file.flush();
        }
    }
}

/// 把时间格式化为 `YYYY-MM-DD HH:MM:SS.mmm UTC`（不引入时区依赖，日志时间统一按 UTC 记录）。
pub fn format_timestamp(t: SystemTime) -> String {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{millis:03} UTC",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// 把 Unix 毫秒时间格式化为 `YYYY-MM-DD HH:MM UTC`，供远程文件列表显示修改时间。
/// 时间缺失（0）时返回 `--`。
pub fn format_file_time_ms(ms: u64) -> String {
    if ms == 0 {
        return "--".to_string();
    }
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// 由自 1970-01-01 起的天数计算公历年月日（Howard Hinnant 的 civil_from_days 算法）。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn 时间戳格式化符合预期() {
        assert_eq!(format_timestamp(UNIX_EPOCH), "1970-01-01 00:00:00.000 UTC");
        // 2000-01-01 00:00:00 UTC
        let t = UNIX_EPOCH + Duration::from_secs(946_684_800);
        assert_eq!(format_timestamp(t), "2000-01-01 00:00:00.000 UTC");
        // 2024-02-29 12:34:56.789 UTC（闰日）
        let t = UNIX_EPOCH + Duration::from_secs(1_709_210_096) + Duration::from_millis(789);
        assert_eq!(format_timestamp(t), "2024-02-29 12:34:56.789 UTC");
        // 2026-12-23 00:00:00 UTC
        let t = UNIX_EPOCH + Duration::from_secs(1_797_984_000);
        assert_eq!(format_timestamp(t), "2026-12-23 00:00:00.000 UTC");
        assert_eq!(format_file_time_ms(0), "--");
        assert_eq!(
            format_file_time_ms(1_709_210_096_789),
            "2024-02-29 12:34 UTC"
        );
    }

    #[test]
    fn 备份文件名规则() {
        let p = Path::new("/tmp/logs/restdesk.log");
        assert_eq!(backup_path(p, 1), Path::new("/tmp/logs/restdesk.log.1"));
        assert_eq!(backup_path(p, 2), Path::new("/tmp/logs/restdesk.log.2"));
    }

    #[test]
    fn 日志轮转按序号滚动并删除最旧备份() {
        let dir = std::env::temp_dir().join(format!("restdesk-log-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("restdesk.log");
        fs::write(&path, "current").unwrap();
        fs::write(backup_path(&path, 1), "one").unwrap();
        fs::write(backup_path(&path, 2), "two").unwrap();

        rotate(&path);
        assert!(!path.exists(), "当前日志应被移走");
        assert_eq!(
            fs::read_to_string(backup_path(&path, 1)).unwrap(),
            "current"
        );
        assert_eq!(fs::read_to_string(backup_path(&path, 2)).unwrap(), "one");
        // 超过 MAX_BACKUPS 的最旧文件被删除
        assert!(!backup_path(&path, 3).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn 日志器写入文件并格式化内容() {
        let dir = std::env::temp_dir().join(format!("restdesk-logger-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("logs").join("restdesk.log");
        let logger = FileLogger {
            file: Mutex::new(open_log_file(&path)),
            path: path.clone(),
        };
        // 直接格式化并写入（不依赖全局日志级别，避免影响其它测试）
        let record = Record::builder()
            .args(format_args!("你好，日志 {}", 42))
            .level(log::Level::Info)
            .target("restdesk_test")
            .build();
        let line = format_record(&record);
        assert!(line.ends_with('\n'));
        logger.write_line(&line);
        logger.flush();
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("[INFO]"));
        assert!(content.contains("restdesk_test"));
        assert!(content.contains("你好，日志 42"));
        assert!(content.ends_with('\n'));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn 超过大小阈值的日志文件写入前会自动轮转() {
        let dir =
            std::env::temp_dir().join(format!("restdesk-logger-rotate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("restdesk.log");
        // 预置一个超过阈值的日志文件
        fs::write(&path, vec![b'x'; (MAX_LOG_SIZE + 1) as usize]).unwrap();
        let logger = FileLogger {
            file: Mutex::new(open_log_file(&path)),
            path: path.clone(),
        };
        logger.write_line("新日志\n");
        // 原文件被轮转为 .1，当前文件只包含新写入的内容
        assert!(backup_path(&path, 1).exists());
        assert_eq!(fs::read_to_string(&path).unwrap(), "新日志\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn 日志器跳过高于最大级别的记录() {
        let dir = std::env::temp_dir().join(format!("restdesk-logger-lvl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("restdesk.log");
        let logger = FileLogger {
            file: Mutex::new(open_log_file(&path)),
            path: path.clone(),
        };
        // 全局最大级别默认是 Off（未初始化）或其它测试设置的级别：
        // 直接验证 enabled() 与 max_level 一致即可
        let meta = log::Metadata::builder().level(log::Level::Error).build();
        assert_eq!(logger.enabled(&meta), log::Level::Error <= log::max_level());
        let _ = fs::remove_dir_all(&dir);
    }
}
