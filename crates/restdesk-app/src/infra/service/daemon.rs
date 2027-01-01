//! Windows 服务主体：SCM 生命周期 + 活动控制台会话 worker 拉起与看护 + SendSAS 管道。
//!
//! 参照 RustDesk `src/service.rs`：服务本身不直接采集屏幕，而是把 worker 放进活动会话；
//! 会话切换、worker 异常退出或锁屏/登录/UAC 切换时会话保持同一个 worker，由 worker 自行切换桌面。

use std::fs;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::Value;
use windows_sys::Win32::Foundation::{HANDLE, NO_ERROR};
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SERVICE_TABLE_ENTRYW, StartServiceCtrlDispatcherW,
};

use super::ipc::{
    ServiceToWorker, ServiceWorkerReply, ServiceWorkerRequest, WorkerHello, read_json_msg,
    write_json_msg,
};
use super::win::{
    self, ACCEPTED_CONTROLS, CONTROL_SHUTDOWN, CONTROL_STOP, STATE_RUNNING, STATE_START_PENDING,
    STATE_STOP_PENDING, STATE_STOPPED, WorkerProcess,
};
use super::{SERVICE_NAME, SERVICE_WORKER_PIPE};
use crate::infra::logger::FileLogger;

/// SCM 控制回调写入的停止标志。
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// SCM 服务状态句柄。
static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);

/// 服务与 worker/SAS 连接共享状态。
#[derive(Default)]
struct SharedState {
    /// 当前 worker 的一次性令牌
    token: Option<String>,
    /// 当前活动会话 ID
    session_id: Option<u32>,
    /// 当前 worker PID（握手后回填）
    worker_pid: u32,
    /// 主控端显式选择的 Windows 登录会话（参照 RustDesk `stored_usid`；None 跟随活动控制台会话）
    requested_session: Option<u32>,
    /// 与 worker 的长连接（用于下发 Stop）
    control_conn: Option<std::fs::File>,
}

type Shared = Arc<Mutex<SharedState>>;

/// 服务控制分发器入口（`--service` 模式调用，需由 SCM 启动）。
pub fn run_service_dispatcher() -> i32 {
    let _ = FileLogger::init(
        crate::config::service_log_dir().join("service.log"),
        log::LevelFilter::Info,
    );
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    let name = win::to_wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_ptr() as *mut u16,
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        log::error!(
            "启动服务控制分发器失败: {}",
            std::io::Error::last_os_error()
        );
        return 1;
    }
    0
}

unsafe extern "system" fn service_ctrl_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut std::ffi::c_void,
    _context: *mut std::ffi::c_void,
) -> u32 {
    match control {
        CONTROL_STOP | CONTROL_SHUTDOWN => {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            let handle = STATUS_HANDLE.load(Ordering::SeqCst);
            if handle != 0 {
                win::report_service_status(handle as HANDLE, STATE_STOP_PENDING, 0, 0, 3000);
            }
        }
        // SERVICE_CONTROL_INTERROGATE：直接返回 NO_ERROR，SCM 会读取当前状态
        4 => {}
        _ => {}
    }
    NO_ERROR
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
    let name = win::to_wide(SERVICE_NAME);
    let handle = unsafe {
        RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(service_ctrl_handler), ptr::null())
    };
    if handle.is_null() {
        log::error!("注册服务控制处理器失败");
        return;
    }
    STATUS_HANDLE.store(handle as isize, Ordering::SeqCst);
    win::report_service_status(handle, STATE_START_PENDING, 0, 0, 3000);
    win::report_service_status(handle, STATE_RUNNING, ACCEPTED_CONTROLS, 0, 0);

    let stop = Arc::new(AtomicBool::new(false));
    let loop_stop = Arc::clone(&stop);
    let loop_handle = thread::spawn(move || {
        if let Err(e) = run_daemon_loop(loop_stop) {
            log::error!("后台服务主循环异常退出: {e}");
        }
    });

    // 等待控制回调请求停止，或主循环因异常提前退出
    while !STOP_REQUESTED.load(Ordering::SeqCst) && !loop_handle.is_finished() {
        thread::sleep(Duration::from_millis(100));
    }
    stop.store(true, Ordering::SeqCst);
    let _ = loop_handle.join();
    win::report_service_status(handle, STATE_STOPPED, 0, 0, 0);
    STATUS_HANDLE.store(0, Ordering::SeqCst);
}

/// 后台服务主循环：看护活动会话 worker，并处理 SAS 管道请求。
fn run_daemon_loop(stop: Arc<AtomicBool>) -> Result<(), String> {
    // 仅主控模式（hard_config.toml conn-type=outgoing）：服务不拉起任何 worker，
    // 避免历史已安装的后台服务继续在锁屏/登录界面接受远程连接。
    if crate::hard_config::connection_mode().is_outgoing_only() {
        log::info!("仅主控模式：后台服务不启动被控端 worker");
        while !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(500));
        }
        log::info!("后台服务已停止");
        return Ok(());
    }
    let exe = fs::canonicalize(std::env::current_exe().map_err(|e| e.to_string())?)
        .map_err(|e| format!("解析服务程序路径失败: {e}"))?;
    let shared: Shared = Arc::new(Mutex::new(SharedState::default()));
    spawn_sas_server(Arc::clone(&shared), Arc::clone(&stop));

    let mut worker: Option<WorkerProcess> = None;
    log::info!("后台服务已启动，程序路径: {}", exe.display());

    while !stop.load(Ordering::SeqCst) {
        let active_session = {
            let state = shared.lock().unwrap_or_else(|e| e.into_inner());
            state
                .requested_session
                .or_else(win::active_console_session_id)
        };

        // 1. 检查现有 worker 是否仍适配当前会话
        if let Some(current) = worker.as_ref() {
            let session_changed = active_session != Some(current.session_id);
            if current.is_exited() || session_changed {
                if current.is_exited() {
                    log::warn!("会话 worker（PID {}）已退出", current.pid);
                } else {
                    log::info!(
                        "活动会话由 {} 切换为 {:?}，重建会话 worker",
                        current.session_id,
                        active_session
                    );
                }
                clear_worker_state(&shared);
                worker = None;
            }
        }

        // 2. 没有 worker 且存在活动会话时拉起
        if worker.is_none()
            && let Some(session_id) = active_session
        {
            let token = restdesk_protocol::auth::random_hex(16);
            {
                let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
                state.token = Some(token.clone());
                state.session_id = Some(session_id);
                state.worker_pid = 0;
                state.control_conn = None;
            }
            match win::launch_worker_in_session(&exe, session_id, &token) {
                Ok(proc) => {
                    log::info!("已在会话 {} 拉起 worker（PID {}）", session_id, proc.pid);
                    worker = Some(proc);
                }
                Err(e) => {
                    log::warn!("拉起会话 worker 失败: {e}");
                    // 显式选择的会话不可用时回退跟随活动控制台会话
                    {
                        let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
                        state.requested_session = None;
                    }
                    clear_worker_state(&shared);
                }
            }
        }

        // 无活动会话（例如无人登录）时等待，避免忙轮询
        thread::sleep(if worker.is_some() {
            Duration::from_millis(150)
        } else {
            Duration::from_millis(500)
        });
    }

    // 3. 停止 worker：先通过长连接发送 Stop，超时强制结束
    if let Some(current) = worker.take() {
        if !current.is_exited() {
            let conn = {
                let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
                state.control_conn.take()
            };
            if let Some(mut file) = conn {
                let _ = write_json_msg(&mut file, &ServiceToWorker::Stop);
            }
            if !current.wait_timeout(Duration::from_secs(3)) {
                log::warn!("worker 未在超时内退出，强制结束（PID {}）", current.pid);
                current.terminate();
            }
        }
        clear_worker_state(&shared);
    }
    log::info!("后台服务已停止");
    Ok(())
}

fn clear_worker_state(shared: &Shared) {
    let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
    state.token = None;
    state.session_id = None;
    state.worker_pid = 0;
    state.control_conn = None;
}

/// 启动 worker/SAS 共用管道接收线程：只允许 SYSTEM 与 Administrators 访问。
fn spawn_sas_server(shared: Shared, stop: Arc<AtomicBool>) {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("RustDeskLocal.exe"));
    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let server =
                match win::PipeServer::create(SERVICE_WORKER_PIPE, "D:(A;;GA;;;SY)(A;;GA;;;BA)") {
                    Ok(s) => s,
                    Err(e) => {
                        log::error!("创建服务 worker 管道失败: {e}");
                        thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                };
            let Ok(file) = server.accept() else {
                continue;
            };
            let shared = Arc::clone(&shared);
            let exe = exe.clone();
            thread::spawn(move || handle_worker_pipe(file, shared, exe));
        }
    });
}

/// 处理一条 worker/SAS 管道连接。
fn handle_worker_pipe(file: std::fs::File, shared: Shared, exe: PathBuf) {
    let identity = win::pipe_client_identity(file.as_raw_handle() as HANDLE);
    let mut file = file;
    let value: Value = match read_json_msg(&mut file) {
        Ok(v) => v,
        Err(_) => return,
    };
    // 区分握手消息与 SAS 请求：WorkerHello 无 `cmd` 字段
    if value.get("cmd").is_none() {
        let hello: WorkerHello = match serde_json::from_value(value) {
            Ok(h) => h,
            Err(_) => return,
        };
        let ok = validate_worker_hello(&shared, &hello, identity, &exe);
        if !ok {
            let _ = write_json_msg(
                &mut file,
                &ServiceToWorker::HelloAck {
                    ok: false,
                    error: Some("worker 握手校验失败".to_string()),
                },
            );
            return;
        }
        if write_json_msg(
            &mut file,
            &ServiceToWorker::HelloAck {
                ok: true,
                error: None,
            },
        )
        .is_err()
        {
            return;
        }
        // 长连接：保存 File 供停止服务时下发 Stop；worker 退出后由主循环清理
        {
            let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
            state.control_conn = Some(file);
        }
        return;
    }

    let Ok(request) = serde_json::from_value::<ServiceWorkerRequest>(value) else {
        let _ = write_json_msg(
            &mut file,
            &ServiceWorkerReply {
                ok: false,
                error: Some("未知的服务请求".to_string()),
            },
        );
        return;
    };
    let reply = match request {
        ServiceWorkerRequest::SendSas { token } => {
            let allowed = {
                let state = shared.lock().unwrap_or_else(|e| e.into_inner());
                state.token.as_deref() == Some(token.as_str())
                    && state.worker_pid != 0
                    && identity.is_some_and(|(pid, session)| {
                        pid == state.worker_pid && Some(session) == state.session_id
                    })
            };
            if !allowed {
                ServiceWorkerReply {
                    ok: false,
                    error: Some("worker 身份校验失败".to_string()),
                }
            } else {
                match win::send_sas() {
                    Ok(()) => ServiceWorkerReply {
                        ok: true,
                        error: None,
                    },
                    Err(e) => ServiceWorkerReply {
                        ok: false,
                        error: Some(e),
                    },
                }
            }
        }
        ServiceWorkerRequest::SwitchSession { token, sid } => {
            let allowed = {
                let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
                let valid = state.token.as_deref() == Some(token.as_str())
                    && state.worker_pid != 0
                    && identity.is_some_and(|(pid, session)| {
                        pid == state.worker_pid && Some(session) == state.session_id
                    });
                if valid {
                    state.requested_session = Some(sid);
                }
                valid
            };
            if !allowed {
                ServiceWorkerReply {
                    ok: false,
                    error: Some("worker 身份校验失败".to_string()),
                }
            } else {
                log::info!("收到主控端会话切换请求，worker 将切换到 Windows 会话 {sid}");
                ServiceWorkerReply {
                    ok: true,
                    error: None,
                }
            }
        }
    };
    let _ = write_json_msg(&mut file, &reply);
}

fn validate_worker_hello(
    shared: &Shared,
    hello: &WorkerHello,
    identity: Option<(u32, u32)>,
    exe: &PathBuf,
) -> bool {
    let Some((pid, session)) = identity else {
        return false;
    };
    // 校验镜像路径，避免同机其它进程伪造 worker 令牌
    let Some(image) = win::process_image_path(pid) else {
        return false;
    };
    if !win::same_executable(&image, exe) {
        return false;
    }
    let mut state = shared.lock().unwrap_or_else(|e| e.into_inner());
    if state.token.as_deref() != Some(hello.token.as_str()) {
        return false;
    }
    if state.session_id != Some(session) {
        return false;
    }
    if state.worker_pid != 0 && state.worker_pid != pid {
        return false;
    }
    state.worker_pid = pid;
    true
}
