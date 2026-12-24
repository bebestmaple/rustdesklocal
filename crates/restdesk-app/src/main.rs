//! RustDeskLocal 入口：默认启动桌面图形界面；支持 `--selftest` 程序自检、`--version`、`--help`。
//!
//! 关于控制台窗口：
//! - 调试版（`cargo build` / `cargo run`）保留控制台子系统，方便直接看到日志与 `--selftest` 输出；
//! - 发布版（`cargo build --release`）使用 Windows GUI 子系统，启动时不再弹出黑色控制台窗口；
//!   从命令行运行时通过 [`attach_parent_console`] 附加到父进程控制台，`--version`/`--help`/`--selftest`
//!   的输出仍然可见，同时自检还会把报告写入输出目录下的 `selftest-report.txt`。

// 发布版使用 GUI 子系统：不创建控制台窗口（调试版保留控制台便于诊断）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod config;
mod file_dialog;
mod keymap_egui;
mod logger;
mod port_forward;
mod secret;
mod selftest;
mod session_mgr;
mod system_integration;
mod ui;
mod updater;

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
        "RustDeskLocal {} · 仅供局域网使用的远程桌面\n\
         \n\
         用法:\n\
         \x20 RustDeskLocal                 启动图形界面（默认）\n\
         \x20 RustDeskLocal --selftest      运行程序自检：真实截屏 + 本机回环连接，保存证据帧\n\
         \x20 RustDeskLocal --selftest --out <目录>   指定自检证据帧输出目录（默认 selftest-output）\n\
         \x20 RustDeskLocal --version         打印版本号\n\
         \x20 RustDeskLocal --help            打印本帮助\n\
         \n\
         网络端口:\n\
         \x20 UDP 21117  局域网设备发现（广播/查询）\n\
         \x20 TCP 21118  远程控制会话（仅接受私有网段地址连接）",
        env!("CARGO_PKG_VERSION")
    );
}

/// 发布版为 GUI 子系统进程，从命令行（cmd / PowerShell）启动时标准句柄为空。
/// 这里附加到父进程控制台并把标准输入/输出/错误绑定到新的控制台，
/// 使 `--version`、`--help`、`--selftest` 的输出仍可显示；从资源管理器双击启动（没有父控制台）时静默跳过。
#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console() {
    use std::ptr;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetStdHandle,
    };
    unsafe {
        // 标准输出已有效（例如被重定向到文件/管道）时保持原样
        let existing = GetStdHandle(STD_OUTPUT_HANDLE);
        if !existing.is_null() && existing != INVALID_HANDLE_VALUE {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        // 附加成功后把标准句柄指向新的控制台
        let out_name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        let out = CreateFileW(
            out_name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        );
        if !out.is_null() && out != INVALID_HANDLE_VALUE {
            SetStdHandle(STD_OUTPUT_HANDLE, out);
            SetStdHandle(STD_ERROR_HANDLE, out);
        }
        let in_name: Vec<u16> = "CONIN$\0".encode_utf16().collect();
        let inp = CreateFileW(
            in_name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        );
        if !inp.is_null() && inp != INVALID_HANDLE_VALUE {
            SetStdHandle(STD_INPUT_HANDLE, inp);
        }
    }
}

/// 非 Windows 或调试版无需附加控制台。
#[cfg(not(all(windows, not(debug_assertions))))]
fn attach_parent_console() {}

fn main() -> ExitCode {
    // 发布版若从命令行启动，先附加到父进程控制台，保证后续 println!/eprintln! 可见
    attach_parent_console();
    // 进程启动即开启 DPI 感知，保证截屏像素与鼠标坐标一致
    restdesk_platform::system::enable_dpi_awareness();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Cli::Help => {
            print_help();
            ExitCode::SUCCESS
        }
        Cli::Version => {
            println!("RustDeskLocal {}", env!("CARGO_PKG_VERSION"));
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

/// 命令行自检：结果打印到标准输出，并同时写入 `<输出目录>/selftest-report.txt`（便于无控制台时查看）。
fn run_selftest_cli(out_dir: &Path) -> ExitCode {
    let mut lines: Vec<String> = vec![
        format!("RustDeskLocal {} 自检报告", env!("CARGO_PKG_VERSION")),
        "RustDeskLocal 自检开始（真实屏幕采集 + 本机回环连接；不注入键鼠、不发送剪贴板）"
            .to_string(),
    ];
    let code = match selftest::run_selftest(out_dir) {
        Ok(report) => {
            lines.push(format!(
                "  被控端主屏尺寸: {}x{}",
                report.screen_width, report.screen_height
            ));
            lines.push(format!(
                "  传输加密: {}（显示器数量 {}）",
                if report.encrypted {
                    "已开启（帧级 AEAD）"
                } else {
                    "已关闭（明文）"
                },
                report.display_count
            ));
            lines.push(format!(
                "  收到画面帧: {} 帧，共 {} 字节（{:.1} KiB）",
                report.frames_received,
                report.total_bytes,
                report.total_bytes as f64 / 1024.0
            ));
            lines.push(format!(
                "  JPEG 解码校验: 成功 {} 帧，失败 {} 帧",
                report.decoded_ok, report.decode_failed
            ));
            lines.push(format!(
                "  证据帧已保存: {} 张，目录: {}",
                report.frames_saved,
                report.out_dir.display()
            ));
            lines.push(format!("  耗时: {:.2} 秒", report.elapsed.as_secs_f32()));
            if report.decoded_ok > 0 && report.decode_failed == 0 {
                lines.push("自检通过".to_string());
                ExitCode::SUCCESS
            } else {
                lines.push("自检失败：存在无法解码的画面帧".to_string());
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            lines.push(format!("自检失败: {e}"));
            ExitCode::FAILURE
        }
    };

    for line in &lines {
        println!("{line}");
    }

    // 写入报告文件：发布版以 GUI 子系统运行且没有可附加的控制台时，仍可从文件查看结果
    if let Err(e) = std::fs::create_dir_all(out_dir) {
        eprintln!(
            "写入自检报告失败（无法创建目录 {}）: {e}",
            out_dir.display()
        );
    } else {
        let report_path = out_dir.join("selftest-report.txt");
        let mut text = lines.join("\r\n");
        text.push_str("\r\n");
        if let Err(e) = std::fs::write(&report_path, text) {
            eprintln!("写入自检报告 {} 失败: {e}", report_path.display());
        }
    }
    code
}

/// 启动图形界面。
fn run_gui() -> ExitCode {
    // 清理上次自动更新留下的旧程序备份
    updater::cleanup_old_exe();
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
        "RustDeskLocal {} 启动：设备码 {}，配置 {}",
        env!("CARGO_PKG_VERSION"),
        cfg.device_id,
        cfg_path.display()
    );

    let viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([1120.0, 760.0])
        .with_min_inner_size([960.0, 640.0])
        .with_title("RustDeskLocal · 局域网远程桌面");
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let result = eframe::run_native(
        "RustDeskLocal",
        options,
        Box::new(move |cc| Ok(Box::new(app::RustDeskLocalApp::new(cc, cfg, cfg_path)))),
    );
    match result {
        Ok(()) => {
            log::info!("RustDeskLocal 正常退出");
            ExitCode::SUCCESS
        }
        Err(e) => {
            log::error!("图形界面启动失败: {e}");
            eprintln!("RustDeskLocal 图形界面启动失败: {e}");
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
        assert!(matches!(
            parse_args(&args(&["--selftest", "--out"])),
            Cli::Error(_)
        ));
        assert!(matches!(
            parse_args(&args(&["--selftest", "--out="])),
            Cli::Error(_)
        ));
    }
}
