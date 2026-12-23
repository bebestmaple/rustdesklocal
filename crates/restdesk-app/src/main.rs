//! RestDesk 入口：默认启动桌面图形界面；支持 `--selftest` 程序自检、`--version`、`--help`。

mod app;
mod config;
mod keymap_egui;
mod logger;
mod selftest;
mod session_mgr;
mod ui;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// 命令行解析结果。
#[derive(Debug, PartialEq, Eq)]
pub enum Cli {
    /// 启动图形界面（默认）
    Gui,
    /// 运行程序自检，并把证据帧保存到指定目录
    SelfTest { out_dir: PathBuf },
    /// 打印版本号
    Version,
    /// 打印帮助
    Help,
    /// 参数错误（附带中文说明）
    Error(String),
}

/// 解析命令行参数（纯函数，便于单元测试）。
pub fn parse_args(args: &[String]) -> Cli {
    let mut selftest = false;
    let mut out_dir: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Cli::Help,
            "-V" | "--version" => return Cli::Version,
            "--selftest" => selftest = true,
            "--out" => {
                i += 1;
                match args.get(i) {
                    Some(v) if !v.is_empty() => out_dir = Some(PathBuf::from(v)),
                    _ => return Cli::Error("--out 需要指定一个输出目录".to_string()),
                }
            }
            other if other.starts_with("--out=") => {
                let value = &other["--out=".len()..];
                if value.is_empty() {
                    return Cli::Error("--out 需要指定一个输出目录".to_string());
                }
                out_dir = Some(PathBuf::from(value));
            }
            other => return Cli::Error(format!("未知参数: {other}")),
        }
        i += 1;
    }
    if selftest {
        Cli::SelfTest {
            out_dir: out_dir.unwrap_or_else(|| PathBuf::from("selftest-output")),
        }
    } else {
        Cli::Gui
    }
}

fn print_help() {
    println!(
        "RestDesk {} · 仅供局域网使用的远程桌面\n\
         \n\
         用法:\n\
         \x20 restdesk                 启动图形界面（默认）\n\
         \x20 restdesk --selftest      运行程序自检：真实截屏 + 本机回环连接，保存证据帧\n\
         \x20 restdesk --selftest --out <目录>   指定自检证据帧输出目录（默认 selftest-output）\n\
         \x20 restdesk --version         打印版本号\n\
         \x20 restdesk --help            打印本帮助\n\
         \n\
         网络端口:\n\
         \x20 UDP 21117  局域网设备发现（广播/查询）\n\
         \x20 TCP 21118  远程控制会话（仅接受私有网段地址连接）",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    // 进程启动即开启 DPI 感知，保证截屏像素与鼠标坐标一致
    restdesk_platform::system::enable_dpi_awareness();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Cli::Help => {
            print_help();
            ExitCode::SUCCESS
        }
        Cli::Version => {
            println!("restdesk {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Cli::Error(msg) => {
            eprintln!("参数错误: {msg}\n");
            print_help();
            ExitCode::from(2)
        }
        Cli::SelfTest { out_dir } => run_selftest_cli(&out_dir),
        Cli::Gui => run_gui(),
    }
}

/// 命令行自检：结果打印到标准输出。
fn run_selftest_cli(out_dir: &Path) -> ExitCode {
    println!("RestDesk 自检开始（真实屏幕采集 + 本机回环连接；不注入键鼠、不发送剪贴板）");
    match selftest::run_selftest(out_dir) {
        Ok(report) => {
            println!("  被控端主屏尺寸: {}x{}", report.screen_width, report.screen_height);
            println!(
                "  收到画面帧: {} 帧，共 {} 字节（{:.1} KiB）",
                report.frames_received,
                report.total_bytes,
                report.total_bytes as f64 / 1024.0
            );
            println!(
                "  JPEG 解码校验: 成功 {} 帧，失败 {} 帧",
                report.decoded_ok, report.decode_failed
            );
            println!(
                "  证据帧已保存: {} 张，目录: {}",
                report.frames_saved,
                report.out_dir.display()
            );
            println!("  耗时: {:.2} 秒", report.elapsed.as_secs_f32());
            if report.decoded_ok > 0 && report.decode_failed == 0 {
                println!("自检通过");
                ExitCode::SUCCESS
            } else {
                println!("自检失败：存在无法解码的画面帧");
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("自检失败: {e}");
            ExitCode::FAILURE
        }
    }
}

/// 启动图形界面。
fn run_gui() -> ExitCode {
    let cfg_path = config::config_path();
    let hostname = restdesk_platform::system::hostname();
    let username = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_default();
    // 设备码种子：主机名 + 用户名，保证同一台机器重装后仍能得到相同设备码
    let seed = format!("{hostname}|{username}|restdesk-local");

    let _ = logger::FileLogger::init(
        config::log_dir().join("restdesk.log"),
        log::LevelFilter::Info,
    );
    let cfg = config::AppConfig::load_or_init(&cfg_path, &seed);
    log::info!(
        "RestDesk {} 启动：设备码 {}，配置 {}",
        env!("CARGO_PKG_VERSION"),
        cfg.device_id,
        cfg_path.display()
    );

    let viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([1120.0, 760.0])
        .with_min_inner_size([960.0, 640.0])
        .with_title("RestDesk · 局域网远程桌面");
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let result = eframe::run_native(
        "RestDesk",
        options,
        Box::new(move |cc| Ok(Box::new(app::RestDeskApp::new(cc, cfg, cfg_path)))),
    );
    match result {
        Ok(()) => {
            log::info!("RestDesk 正常退出");
            ExitCode::SUCCESS
        }
        Err(e) => {
            log::error!("图形界面启动失败: {e}");
            eprintln!("RestDesk 图形界面启动失败: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 默认启动图形界面() {
        assert_eq!(parse_args(&[]), Cli::Gui);
    }

    #[test]
    fn 帮助与版本参数() {
        assert_eq!(parse_args(&args(&["--help"])), Cli::Help);
        assert_eq!(parse_args(&args(&["-h"])), Cli::Help);
        assert_eq!(parse_args(&args(&["--version"])), Cli::Version);
        assert_eq!(parse_args(&args(&["-V"])), Cli::Version);
        // 帮助优先于其它参数
        assert_eq!(parse_args(&args(&["--selftest", "--help"])), Cli::Help);
    }

    #[test]
    fn 自检参数与输出目录() {
        assert_eq!(
            parse_args(&args(&["--selftest"])),
            Cli::SelfTest {
                out_dir: PathBuf::from("selftest-output")
            }
        );
        assert_eq!(
            parse_args(&args(&["--selftest", "--out", "d:/evidence"])),
            Cli::SelfTest {
                out_dir: PathBuf::from("d:/evidence")
            }
        );
        assert_eq!(
            parse_args(&args(&["--out=d:/evidence", "--selftest"])),
            Cli::SelfTest {
                out_dir: PathBuf::from("d:/evidence")
            }
        );
    }

    #[test]
    fn 非法参数返回错误说明() {
        assert_eq!(
            parse_args(&args(&["--bogus"])),
            Cli::Error("未知参数: --bogus".to_string())
        );
        assert!(matches!(parse_args(&args(&["--selftest", "--out"])), Cli::Error(_)));
        assert!(matches!(parse_args(&args(&["--selftest", "--out="])), Cli::Error(_)));
    }
}