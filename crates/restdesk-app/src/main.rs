//! RustDeskLocal 入口：默认启动桌面图形界面；支持 `--selftest` 程序自检、`--export-diagnostics` 导出脱敏诊断包、`--version`、`--help`。
//!
//! 关于控制台窗口：
//! - 调试版（`cargo build` / `cargo run`）保留控制台子系统，方便直接看到日志与 `--selftest` 输出；
//! - 发布版（`cargo build --release`）使用 Windows GUI 子系统，启动时不再弹出黑色控制台窗口；
//!   从命令行运行时通过 [`attach_parent_console`] 附加到父进程控制台，`--version`/`--help`/`--selftest`
//!   的输出仍然可见，同时自检还会把报告写入输出目录下的 `selftest-report.txt`。

// 发布版使用 GUI 子系统：不创建控制台窗口（调试版保留控制台便于诊断）
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// 脱敏诊断配置摘要的 `json!` 字段较多，放宽宏递归上限
#![recursion_limit = "256"]

mod app;
mod config;
mod hard_config;
mod infra;
mod selftest;
mod session;
mod shortcuts;
mod ui;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// 命令行解析结果。
#[derive(Debug, PartialEq, Eq)]
pub enum Cli {
    /// 启动图形界面（默认）
    Gui,
    /// 以 Windows 服务（LocalSystem）身份运行被控端服务分发器
    Service,
    /// 在活动控制台会话内运行服务 worker
    ServiceWorker { token: String },
    /// 安装并启动后台服务（需管理员权限，可选从指定配置复制）
    InstallService { from_config: Option<PathBuf> },
    /// 停止并卸载后台服务（需管理员权限）
    UninstallService,
    /// 查询后台服务安装与运行状态
    ServiceStatus,
    /// 运行程序自检，并把证据帧保存到指定目录
    SelfTest { out_dir: PathBuf },
    /// 导出脱敏诊断包（配置摘要与脱敏日志）到指定 ZIP 文件
    ExportDiagnostics { out: PathBuf },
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
    let mut service_worker = false;
    let mut token: Option<String> = None;
    let mut install_service = false;
    let mut from_config: Option<PathBuf> = None;
    let mut diagnostics_out: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => return Cli::Help,
            "-V" | "--version" => return Cli::Version,
            "--selftest" => selftest = true,
            "--export-diagnostics" => {
                i += 1;
                match args.get(i) {
                    Some(v) if !v.is_empty() => diagnostics_out = Some(PathBuf::from(v)),
                    _ => {
                        return Cli::Error(
                            "--export-diagnostics 需要指定一个输出 ZIP 文件".to_string(),
                        );
                    }
                }
            }
            other if other.starts_with("--export-diagnostics=") => {
                let value = &other["--export-diagnostics=".len()..];
                if value.is_empty() {
                    return Cli::Error(
                        "--export-diagnostics 需要指定一个输出 ZIP 文件".to_string(),
                    );
                }
                diagnostics_out = Some(PathBuf::from(value));
            }
            "--service" => return Cli::Service,
            "--service-worker" => service_worker = true,
            "--install-service" => install_service = true,
            "--uninstall-service" => return Cli::UninstallService,
            "--service-status" => return Cli::ServiceStatus,
            "--token" => {
                i += 1;
                match args.get(i) {
                    Some(v) if !v.is_empty() => token = Some(v.clone()),
                    _ => return Cli::Error("--token 需要指定 worker 令牌".to_string()),
                }
            }
            "--from-config" => {
                i += 1;
                match args.get(i) {
                    Some(v) if !v.is_empty() => from_config = Some(PathBuf::from(v)),
                    _ => return Cli::Error("--from-config 需要指定配置文件路径".to_string()),
                }
            }
            other if other.starts_with("--from-config=") => {
                let value = &other["--from-config=".len()..];
                if value.is_empty() {
                    return Cli::Error("--from-config 需要指定配置文件路径".to_string());
                }
                from_config = Some(PathBuf::from(value));
            }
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
    if service_worker {
        return match token {
            Some(token) => Cli::ServiceWorker { token },
            None => Cli::Error("--service-worker 需要配合 --token 使用".to_string()),
        };
    }
    if install_service {
        return Cli::InstallService { from_config };
    }
    if let Some(out) = diagnostics_out {
        return Cli::ExportDiagnostics { out };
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
         \x20 RustDeskLocal --export-diagnostics <输出.zip>   导出脱敏诊断包（配置摘要与脱敏日志）\n\
         \x20 RustDeskLocal --service-status          查看后台服务安装/运行状态\n\
         \x20 RustDeskLocal --install-service [--from-config <配置>]   安装并启动后台服务（需管理员权限）\n\
         \x20 RustDeskLocal --uninstall-service       停止并卸载后台服务（需管理员权限）\n\
         \x20 RustDeskLocal --version         打印版本号\n\
         \x20 RustDeskLocal --help            打印本帮助\n\
         \n\
         后台服务模式（由 Windows 服务控制管理器调用）:\n\
         \x20 --service                     服务主进程（LocalSystem）\n\
         \x20 --service-worker --token <令牌> 活动会话内的被控端 worker\n\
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
    // 远程终端 helper 入口：由后台服务 worker 以登录用户令牌拉起，不启动 GUI
    #[cfg(windows)]
    if args.first().map(String::as_str) == Some("--terminal-helper") {
        // helper 独立进程拥有自己的日志文件，写入后台服务日志目录便于与服务日志一起排查；
        // 初始化失败不影响终端功能
        let _ = infra::logger::FileLogger::init(
            config::service_log_dir().join("terminal-helper.log"),
            log::LevelFilter::Info,
        );
        return match restdesk_platform::terminal_helper::run_terminal_helper(&args[1..]) {
            Ok(()) => {
                log::info!("远程终端 helper 正常退出");
                ExitCode::SUCCESS
            }
            Err(e) => {
                log::error!("远程终端 helper 失败: {e}");
                eprintln!("远程终端 helper 失败: {e}");
                ExitCode::FAILURE
            }
        };
    }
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
        Cli::ExportDiagnostics { out } => run_diagnostics_cli(&out),
        Cli::Service => {
            if hard_config::connection_mode().is_outgoing_only() {
                log::info!("仅主控模式：后台服务不拉起被控端 worker，保持空转等待停止");
            }
            ExitCode::from(infra::service::daemon::run_service_dispatcher() as u8)
        }
        Cli::ServiceWorker { token } => {
            if hard_config::connection_mode().is_outgoing_only() {
                // 仅主控模式不接受其他设备连接：即使被旧版服务拉起 worker 也直接退出
                log::info!("仅主控模式：忽略后台服务 worker 启动请求");
                return ExitCode::SUCCESS;
            }
            ExitCode::from(infra::service::worker::run_worker(token) as u8)
        }
        Cli::InstallService { from_config } => run_install_service_cli(from_config.as_deref()),
        Cli::UninstallService => run_uninstall_service_cli(),
        Cli::ServiceStatus => {
            let state = infra::service::query_state();
            println!("后台服务状态：{}", state.label());
            ExitCode::SUCCESS
        }
        Cli::Gui => run_gui(),
    }
}

/// 命令行导出脱敏诊断包。
fn run_diagnostics_cli(out: &Path) -> ExitCode {
    let installed = infra::service::is_installed();
    let (cfg_path, scope) = config::resolve_config_target(installed);
    let cfg = config::AppConfig::load_scoped(&cfg_path, scope);
    match infra::diagnostics::export_diagnostics_zip(out, &cfg, &cfg_path) {
        Ok(report) => {
            println!(
                "已导出脱敏诊断包：{}（{} 个文件，其中日志 {} 个，{} 字节）",
                report.path.display(),
                report.file_count,
                report.log_count,
                report.bytes
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("导出诊断包失败: {e}");
            ExitCode::FAILURE
        }
    }
}

/// 命令行安装/更新后台服务（由桌面端通过 UAC 提权调用）。
fn run_install_service_cli(from_config: Option<&Path>) -> ExitCode {
    if hard_config::connection_mode().is_outgoing_only() {
        eprintln!("仅主控模式不接受远程连接，不能安装后台服务");
        return ExitCode::FAILURE;
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("无法确定当前程序路径: {e}");
            return ExitCode::FAILURE;
        }
    };
    match infra::service::win::install_service(&exe, from_config) {
        Ok(()) => {
            println!("后台服务已安装并启动");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("安装后台服务失败: {e}");
            ExitCode::FAILURE
        }
    }
}

/// 命令行卸载后台服务（由桌面端通过 UAC 提权调用）。
fn run_uninstall_service_cli() -> ExitCode {
    match infra::service::win::uninstall_service() {
        Ok(()) => {
            println!("后台服务已卸载");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("卸载后台服务失败: {e}");
            ExitCode::FAILURE
        }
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
                "  视频编码: 协商为 {}，其中非 JPEG 解码帧 {} 帧",
                report.negotiated_codec, report.hardware_frames
            ));
            lines.push(format!(
                "  帧解码校验: 成功 {} 帧，失败 {} 帧",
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
    infra::updater::cleanup_old_exe();
    let hostname = restdesk_platform::system::hostname();
    let username = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_default();
    // 设备码种子：主机名 + 用户名，保证同一台机器重装后仍能得到相同设备码
    let seed = format!("{hostname}|{username}|restdesk-local");

    let _ = infra::logger::FileLogger::init(
        config::log_dir().join("restdesk.log"),
        log::LevelFilter::Info,
    );
    // 已安装后台服务且共享配置存在时，桌面端与服务 worker 共用同一份配置；
    // 仅主控模式不使用后台服务（即使历史上安装过也按本地模式运行且不启动被控端）。
    let outgoing_only = hard_config::connection_mode().is_outgoing_only();
    if outgoing_only {
        log::warn!("仅主控模式（conn-type=outgoing）：本机不接受远程连接，不启动被控端");
    }
    let service_installed = infra::service::is_installed() && !outgoing_only;
    let (cfg_path, cfg_scope) = config::resolve_config_target(service_installed);
    let cfg = config::AppConfig::load_or_init_scoped(&cfg_path, &seed, cfg_scope);
    log::info!(
        "RustDeskLocal {} 启动：设备码 {}，配置 {}（{}）",
        env!("CARGO_PKG_VERSION"),
        cfg.device_id,
        cfg_path.display(),
        if cfg_scope == infra::secret::SecretScope::Machine {
            "后台服务模式"
        } else {
            "本地模式"
        }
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
        Box::new(move |cc| {
            Ok(Box::new(app::RustDeskLocalApp::new(
                cc,
                cfg,
                cfg_path,
                cfg_scope,
                service_installed,
            )))
        }),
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
    fn 后台服务相关参数() {
        assert_eq!(parse_args(&args(&["--service"])), Cli::Service);
        assert_eq!(
            parse_args(&args(&["--service-worker", "--token", "abcd"])),
            Cli::ServiceWorker {
                token: "abcd".to_string()
            }
        );
        assert!(matches!(
            parse_args(&args(&["--service-worker"])),
            Cli::Error(_)
        ));
        assert_eq!(
            parse_args(&args(&["--install-service"])),
            Cli::InstallService { from_config: None }
        );
        assert_eq!(
            parse_args(&args(&[
                "--install-service",
                "--from-config",
                "d:/cfg.json"
            ])),
            Cli::InstallService {
                from_config: Some(PathBuf::from("d:/cfg.json"))
            }
        );
        assert_eq!(
            parse_args(&args(&["--install-service", "--from-config=d:/cfg.json"])),
            Cli::InstallService {
                from_config: Some(PathBuf::from("d:/cfg.json"))
            }
        );
        assert_eq!(
            parse_args(&args(&["--uninstall-service"])),
            Cli::UninstallService
        );
        assert_eq!(parse_args(&args(&["--service-status"])), Cli::ServiceStatus);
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

    #[test]
    fn 诊断包导出参数() {
        assert_eq!(
            parse_args(&args(&["--export-diagnostics", "d:/diag.zip"])),
            Cli::ExportDiagnostics {
                out: PathBuf::from("d:/diag.zip")
            }
        );
        assert_eq!(
            parse_args(&args(&["--export-diagnostics=d:/diag.zip"])),
            Cli::ExportDiagnostics {
                out: PathBuf::from("d:/diag.zip")
            }
        );
        assert!(matches!(
            parse_args(&args(&["--export-diagnostics"])),
            Cli::Error(_)
        ));
        assert!(matches!(
            parse_args(&args(&["--export-diagnostics="])),
            Cli::Error(_)
        ));
    }
}
