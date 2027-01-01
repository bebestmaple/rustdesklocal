//! Windows 后台服务底层封装：SCM 安装/卸载/状态、活动会话 worker 拉起、命名管道与 SendSAS。
//!
//! 设计参照 RustDesk 的 `src/service.rs` / `platform/windows.rs`：
//! - 服务以 LocalSystem 运行在会话 0，负责全局特权动作与 worker 生命周期；
//! - 服务把 worker 以 SYSTEM 令牌放进当前活动控制台会话，worker 才能采集锁屏/登录界面并注入输入；
//! - `Ctrl+Alt+Del` 由会话 0 的服务调用 `SendSAS` 完成。

use std::ffi::c_void;
use std::fs::File;
use std::mem::{size_of, zeroed};
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, FreeLibrary, GENERIC_READ, GENERIC_WRITE,
    HANDLE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, SECURITY_ATTRIBUTES, SecurityImpersonation, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTSEnumerateSessionsW, WTSFreeMemory,
    WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW, WTSUserName, WTSWinStationName,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, CreateServiceW, DeleteService, OpenSCManagerW,
    OpenServiceW, QueryServiceStatusEx, SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_STATUS_PROCESS_INFO,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
    SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_ERROR_NORMAL, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_PROCESS,
    SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
    SetServiceStatus, StartServiceW,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentProcessId,
    GetExitCodeProcess, OpenProcess, OpenProcessToken, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, STARTUPINFOW, TerminateProcess,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use super::{SERVICE_DISPLAY_NAME, SERVICE_NAME};
use crate::config::{self, AppConfig};
use crate::infra::secret::SecretScope;

/// 命名管道安全属性（管道创建完成后立即释放安全描述符内存）。
struct PipeSecurity {
    sd: *mut c_void,
    sa: SECURITY_ATTRIBUTES,
}

impl PipeSecurity {
    fn new(sddl: &str) -> Result<Self, String> {
        let mut sd: *mut c_void = ptr::null_mut();
        let wide = to_wide(sddl);
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return Err(format!(
                "生成管道安全描述符失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        Ok(Self { sd, sa })
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            unsafe {
                LocalFree(self.sd);
            }
        }
    }
}

/// 转为以 0 结尾的 UTF-16 字符串。
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 服务控制管理器中的服务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    StartPending,
    StopPending,
    Running,
    Other(u32),
}

impl ServiceState {
    /// 状态的中文标签（界面展示）。
    pub fn label(self) -> &'static str {
        match self {
            Self::NotInstalled => "未安装",
            Self::Stopped => "已停止",
            Self::StartPending => "正在启动",
            Self::StopPending => "正在停止",
            Self::Running => "运行中",
            Self::Other(_) => "未知状态",
        }
    }
}

unsafe fn scm_open(access: u32) -> Result<SC_HANDLE, String> {
    let handle = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) };
    if handle.is_null() {
        return Err(format!(
            "打开服务管理器失败（需要管理员权限）: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(handle)
}

/// 查询服务当前状态。
pub fn query_state() -> ServiceState {
    unsafe {
        let Ok(scm) = scm_open(0x0001) else {
            return ServiceState::NotInstalled;
        };
        let name = to_wide(SERVICE_NAME);
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        if svc.is_null() {
            CloseServiceHandle(scm);
            return ServiceState::NotInstalled;
        }
        let mut status: SERVICE_STATUS_PROCESS = zeroed();
        let mut needed = 0u32;
        let ok = QueryServiceStatusEx(
            svc,
            SC_STATUS_PROCESS_INFO,
            &mut status as *mut _ as *mut u8,
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed,
        );
        CloseServiceHandle(svc);
        CloseServiceHandle(scm);
        if ok == 0 {
            return ServiceState::NotInstalled;
        }
        match status.dwCurrentState {
            SERVICE_STOPPED => ServiceState::Stopped,
            SERVICE_START_PENDING => ServiceState::StartPending,
            SERVICE_STOP_PENDING => ServiceState::StopPending,
            SERVICE_RUNNING => ServiceState::Running,
            other => ServiceState::Other(other),
        }
    }
}

/// 服务是否已安装。
pub fn is_installed() -> bool {
    query_state() != ServiceState::NotInstalled
}

fn open_existing_service(access: u32) -> Option<(SC_HANDLE, SC_HANDLE)> {
    let scm = unsafe { scm_open(0x0001) }.ok()?;
    let name = to_wide(SERVICE_NAME);
    let svc = unsafe { OpenServiceW(scm, name.as_ptr(), access) };
    if svc.is_null() {
        unsafe { CloseServiceHandle(scm) };
        None
    } else {
        Some((scm, svc))
    }
}

/// 等待服务达到目标状态（轮询，最多等待 `timeout`）。
pub fn wait_for_state(target: ServiceState, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if query_state() == target {
            return true;
        }
        thread::sleep(Duration::from_millis(120));
    }
    query_state() == target
}

/// 停止正在运行的服务并等待停止完成（未安装视为成功）。
pub fn stop_service() -> Result<(), String> {
    let state = query_state();
    if state == ServiceState::NotInstalled || state == ServiceState::Stopped {
        return Ok(());
    }
    unsafe {
        let Some((scm, svc)) =
            open_existing_service(SERVICE_STOP | SERVICE_QUERY_STATUS | SERVICE_START)
        else {
            return Ok(());
        };
        let mut status: SERVICE_STATUS = zeroed();
        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
        CloseServiceHandle(svc);
        CloseServiceHandle(scm);
    }
    if wait_for_state(ServiceState::Stopped, Duration::from_secs(8)) {
        Ok(())
    } else {
        Err("等待后台服务停止超时".to_string())
    }
}

/// 查询当前用户 SID 字符串（授予安装用户对共享配置文件的修改权限）。
fn current_user_sid() -> Option<String> {
    let out = std::process::Command::new("whoami")
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let sid = text.trim().rsplit(',').next()?.trim().trim_matches('"');
    if sid.starts_with("S-1-") {
        Some(sid.to_string())
    } else {
        None
    }
}

fn whoami_name() -> String {
    std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string())
}

/// 安装并启动后台服务：把当前配置写入共享配置（敏感字段由同目录 `config.key` 跨平台加密），注册自动启动服务。
pub fn install_service(exe: &Path, source_config: Option<&Path>) -> Result<(), String> {
    let dir = config::service_data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建服务数据目录失败: {e}"))?;
    let mut cfg = match source_config {
        Some(path) if path.exists() => AppConfig::load_scoped(path, SecretScope::User),
        _ => AppConfig::default(),
    };
    let seed = format!(
        "{}|{}|restdesk-local",
        restdesk_platform::system::hostname(),
        whoami_name()
    );
    cfg.sanitize(&seed);
    let service_cfg = config::service_config_path();
    cfg.save_scoped(&service_cfg, SecretScope::Machine)
        .map_err(|e| format!("写入后台服务配置失败: {e}"))?;
    // 允许安装用户（普通权限进程）修改共享配置；其它普通用户保持只读
    if let Some(sid) = current_user_sid() {
        let _ = std::process::Command::new("icacls")
            .arg(&service_cfg)
            .args(["/grant", &format!("*{sid}:(M)")])
            .output();
        let _ = std::process::Command::new("icacls")
            .arg(&dir)
            .args(["/grant", &format!("*{sid}:(OI)(CI)M")])
            .output();
    }

    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let bin_path = format!("\"{}\" --service", exe.display());
    // 已存在旧服务：先停止并删除，确保服务指向当前可执行文件
    if open_existing_service(SERVICE_STOP | SERVICE_QUERY_STATUS | 0x00010000).is_some() {
        let _ = stop_service();
        unsafe {
            if let Some((scm, svc)) = open_existing_service(0x00010000 | SERVICE_QUERY_STATUS) {
                let _ = DeleteService(svc);
                CloseServiceHandle(svc);
                CloseServiceHandle(scm);
            }
        }
        // 等待服务删除完成（最多 3 秒），否则 CreateService 会返回标记删除错误
        for _ in 0..30 {
            if query_state() == ServiceState::NotInstalled {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    create_and_start_service(&bin_path)
}

fn create_and_start_service(bin_path: &str) -> Result<(), String> {
    unsafe {
        let scm = scm_open(SC_MANAGER_ALL_ACCESS)?;
        let name = to_wide(SERVICE_NAME);
        let display = to_wide(SERVICE_DISPLAY_NAME);
        let bin = to_wide(bin_path);
        let svc = CreateServiceW(
            scm,
            name.as_ptr(),
            display.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            bin.as_ptr(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
        );
        if svc.is_null() {
            let err = std::io::Error::last_os_error();
            CloseServiceHandle(scm);
            return Err(format!("创建后台服务失败: {err}"));
        }
        let started = StartServiceW(svc, 0, ptr::null());
        let start_err = std::io::Error::last_os_error();
        CloseServiceHandle(svc);
        CloseServiceHandle(scm);
        if started == 0 && start_err.raw_os_error() != Some(1056) {
            return Err(format!("启动后台服务失败: {start_err}"));
        }
    }
    if wait_for_state(ServiceState::Running, Duration::from_secs(8)) {
        Ok(())
    } else {
        Err("后台服务启动超时，请查看服务日志".to_string())
    }
}

/// 停止并卸载后台服务。
pub fn uninstall_service() -> Result<(), String> {
    let _ = stop_service();
    unsafe {
        let Some((scm, svc)) = open_existing_service(0x00010000 | SERVICE_QUERY_STATUS) else {
            return Ok(());
        };
        let deleted = DeleteService(svc);
        let err = std::io::Error::last_os_error();
        CloseServiceHandle(svc);
        CloseServiceHandle(scm);
        if deleted == 0 && err.raw_os_error() != Some(1060) {
            return Err(format!("删除后台服务失败: {err}"));
        }
    }
    for _ in 0..30 {
        if query_state() == ServiceState::NotInstalled {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err("等待后台服务删除超时".to_string())
}

/// 以管理员身份（UAC）运行本程序的管理命令，并在后台线程等待其结束。
pub fn run_elevated_async(args: &[String]) -> Receiver<Result<(), String>> {
    let (tx, rx) = mpsc::channel();
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("RustDeskLocal.exe"));
    let params = args
        .iter()
        .map(|a| quote_windows_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    thread::spawn(move || {
        let result = run_elevated_and_wait(&exe, &params);
        let _ = tx.send(result);
    });
    rx
}

fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    quote_raw_arg(arg)
}

/// Windows 命令行参数转义（供 worker 命令行等含空格路径使用）。
pub fn quote_raw_arg(arg: &str) -> String {
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
            out.push('"');
            backslashes = 0;
        } else {
            out.extend(std::iter::repeat_n('\\', backslashes));
            out.push(ch);
            backslashes = 0;
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

fn run_elevated_and_wait(exe: &Path, params: &str) -> Result<(), String> {
    let verb = to_wide("runas");
    let file = to_wide(&exe.to_string_lossy());
    let params_w = to_wide(params);
    let mut info: SHELLEXECUTEINFOW = unsafe { zeroed() };
    info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params_w.as_ptr();
    info.nShow = SW_HIDE;
    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 || info.hProcess.is_null() {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(1223) {
            return Err("已取消管理员授权".to_string());
        }
        return Err(format!("请求管理员权限失败: {err}"));
    }
    let wait = unsafe { WaitForSingleObject(info.hProcess, 60_000) };
    let mut code = 0u32;
    unsafe {
        if wait == WAIT_OBJECT_0 {
            GetExitCodeProcess(info.hProcess, &mut code);
        } else {
            TerminateProcess(info.hProcess, 1);
            code = 1;
        }
        CloseHandle(info.hProcess);
    }
    if code == 0 {
        Ok(())
    } else {
        Err(format!("管理员操作失败（退出码 {code}）"))
    }
}

/// 命名管道服务端实例。
pub struct PipeServer {
    handle: HANDLE,
}

impl PipeServer {
    /// 创建管道实例；`sddl` 为安全描述符定义（例如只允许 SYSTEM/Administrators）。
    pub fn create(name: &str, sddl: &str) -> Result<Self, String> {
        let security = PipeSecurity::new(sddl)?;
        let wide = to_wide(name);
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                &security.sa,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(format!(
                "创建命名管道 {name} 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self { handle })
    }

    /// 阻塞等待一个客户端连接；成功后返回可读写文件句柄。
    pub fn accept(mut self) -> Result<File, String> {
        let ok = unsafe { ConnectNamedPipe(self.handle, ptr::null_mut()) };
        let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        // ERROR_PIPE_CONNECTED=535：客户端在 ConnectNamedPipe 之前已连接
        if ok != 0 || err == 535 {
            let handle = self.handle;
            self.handle = ptr::null_mut();
            return Ok(unsafe { file_from_pipe(handle) });
        }
        Err(format!("等待命名管道客户端连接失败: error={err}"))
    }
}

impl Drop for PipeServer {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// 把命名管道句柄包装成 `File`（接管句柄所有权）。
///
/// # Safety
/// `handle` 必须是有效的管道句柄，调用后不得再手动关闭该句柄。
unsafe fn file_from_pipe(handle: HANDLE) -> File {
    unsafe { File::from_raw_handle(handle as std::os::windows::io::RawHandle) }
}

/// 以客户端身份连接本机命名管道（短暂重试管道忙碌/未就绪）。
pub fn connect_pipe(name: &str) -> Result<File, String> {
    let wide = to_wide(name);
    let mut last_err = String::new();
    for _ in 0..40 {
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
            return Ok(unsafe { file_from_pipe(handle) });
        }
        let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        if err == ERROR_PIPE_BUSY {
            unsafe {
                WaitNamedPipeW(wide.as_ptr(), 200);
            }
        } else if err == ERROR_FILE_NOT_FOUND {
            thread::sleep(Duration::from_millis(50));
        } else {
            last_err = format!("连接命名管道失败: error={err}");
            break;
        }
    }
    if last_err.is_empty() {
        last_err = "连接命名管道超时".to_string();
    }
    Err(last_err)
}

/// 查询管道客户端进程 PID 与所在会话 ID。
pub fn pipe_client_identity(handle: HANDLE) -> Option<(u32, u32)> {
    let mut pid = 0u32;
    let ok = unsafe { GetNamedPipeClientProcessId(handle, &mut pid) };
    if ok == 0 || pid == 0 {
        return None;
    }
    let mut session = 0u32;
    if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 {
        return None;
    }
    Some((pid, session))
}

/// 查询进程镜像路径（用于校验对端确实是 RustDeskLocal.exe）。
pub fn process_image_path(pid: u32) -> Option<PathBuf> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut size);
        CloseHandle(process);
        if ok == 0 {
            return None;
        }
        Some(PathBuf::from(String::from_utf16_lossy(
            &buf[..size as usize],
        )))
    }
}

/// 判断两个镜像路径是否指向同一程序（忽略大小写）。
pub fn same_executable(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        std::fs::canonicalize(p)
            .unwrap_or_else(|_| p.to_path_buf())
            .to_string_lossy()
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// 当前活动控制台会话 ID（无会话时返回 `None`）。
pub fn active_console_session_id() -> Option<u32> {
    let sid = unsafe { WTSGetActiveConsoleSessionId() };
    if sid == u32::MAX { None } else { Some(sid) }
}

/// 枚举指定会话内的进程 PID。
fn find_process_in_session(exe_name: &str, session_id: u32) -> Option<u32> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return None;
        }
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                let mut sid = 0u32;
                if name.eq_ignore_ascii_case(exe_name)
                    && ProcessIdToSessionId(entry.th32ProcessID, &mut sid) != 0
                    && sid == session_id
                {
                    found = Some(entry.th32ProcessID);
                    break;
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        found
    }
}

/// 被服务拉起的活动会话 worker 进程。
pub struct WorkerProcess {
    pub pid: u32,
    pub session_id: u32,
    handle: HANDLE,
}

impl WorkerProcess {
    /// 进程是否已经退出。
    pub fn is_exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_OBJECT_0 }
    }

    /// 等待进程退出（返回是否在超时前退出）。
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        unsafe { WaitForSingleObject(self.handle, timeout.as_millis() as u32) == WAIT_OBJECT_0 }
    }

    /// 强制结束进程。
    pub fn terminate(&self) {
        unsafe {
            TerminateProcess(self.handle, 1);
            WaitForSingleObject(self.handle, 2000);
        }
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// 在当前活动控制台会话中以 SYSTEM 令牌拉起服务 worker。
///
/// 参照 RustDesk `LaunchProcessWin`：取会话内 `winlogon.exe` 的令牌作为 primary token，
/// 从而既能访问普通用户桌面，也能在锁屏/登录/UAC 安全桌面间切换。
pub fn launch_worker_in_session(
    exe: &Path,
    session_id: u32,
    token: &str,
) -> Result<WorkerProcess, String> {
    let winlogon_pid = find_process_in_session("winlogon.exe", session_id)
        .ok_or_else(|| format!("活动会话 {session_id} 中未找到 winlogon.exe"))?;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, winlogon_pid);
        if process.is_null() {
            return Err(format!(
                "打开 winlogon.exe 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut source_token: HANDLE = ptr::null_mut();
        if OpenProcessToken(
            process,
            TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY,
            &mut source_token,
        ) == 0
        {
            let err = std::io::Error::last_os_error();
            CloseHandle(process);
            return Err(format!("打开 winlogon 令牌失败: {err}"));
        }
        let mut primary_token: HANDLE = ptr::null_mut();
        let ok = DuplicateTokenEx(
            source_token,
            0x02000000, // MAXIMUM_ALLOWED
            ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary_token,
        );
        let dup_err = std::io::Error::last_os_error();
        CloseHandle(source_token);
        CloseHandle(process);
        if ok == 0 || primary_token.is_null() {
            return Err(format!("复制 SYSTEM 令牌失败: {dup_err}"));
        }

        let mut env: *mut c_void = ptr::null_mut();
        let env_ok = CreateEnvironmentBlock(&mut env, primary_token, 0);
        let cmd = format!(
            "{} --service-worker --token {}",
            quote_raw_arg(&exe.to_string_lossy()),
            token
        );
        let mut cmdline = to_wide(&cmd);
        let desktop = to_wide("winsta0\\default");
        let workdir = exe
            .parent()
            .map(|p| to_wide(&p.to_string_lossy()))
            .unwrap_or_else(|| to_wide("C:\\"));
        let mut si: STARTUPINFOW = zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_ptr() as *mut u16;
        let mut pi: PROCESS_INFORMATION = zeroed();
        let flags = CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
        let created = CreateProcessAsUserW(
            primary_token,
            ptr::null(),
            cmdline.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            flags,
            if env_ok != 0 { env } else { ptr::null() },
            workdir.as_ptr(),
            &si,
            &mut pi,
        );
        let create_err = std::io::Error::last_os_error();
        if env_ok != 0 && !env.is_null() {
            DestroyEnvironmentBlock(env);
        }
        CloseHandle(primary_token);
        if created == 0 {
            return Err(format!("拉起会话 worker 失败: {create_err}"));
        }
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
        Ok(WorkerProcess {
            pid: pi.dwProcessId,
            session_id,
            handle: pi.hProcess,
        })
    }
}

/// 服务状态统一下发（供 SCM 回调与主循环使用）。
pub fn report_service_status(
    status_handle: HANDLE,
    current_state: u32,
    controls_accepted: u32,
    win32_exit_code: u32,
    wait_hint: u32,
) -> u32 {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: current_state,
        dwControlsAccepted: controls_accepted,
        dwWin32ExitCode: win32_exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint,
    };
    unsafe {
        SetServiceStatus(status_handle, &status);
    }
    status.dwCurrentState
}

/// 发送 Ctrl+Alt+Del（仅在 LocalSystem 服务进程内调用，按 RustDesk 做法临时开启策略后还原）。
pub fn send_sas() -> Result<(), String> {
    const POLICY_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Policies\\System";
    const VALUE_NAME: &str = "SoftwareSASGeneration";
    unsafe {
        let subkey = to_wide(POLICY_KEY);
        let value = to_wide(VALUE_NAME);
        let mut key: HKEY = ptr::null_mut();
        let mut original: Option<u32> = None;
        let opened = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_READ | KEY_WRITE,
            &mut key,
        );
        if opened != 0 {
            return Err(format!("打开系统策略注册表失败: error={opened}"));
        }
        let mut data = 0u32;
        let mut data_len = size_of::<u32>() as u32;
        let mut value_type = 0u32;
        let query = RegQueryValueExW(
            key,
            value.as_ptr(),
            ptr::null(),
            &mut value_type,
            &mut data as *mut u32 as *mut u8,
            &mut data_len,
        );
        let should_change = match query {
            0 => {
                if data != 1 && data != 3 {
                    original = Some(data);
                    true
                } else {
                    false
                }
            }
            // 值不存在（ERROR_FILE_NOT_FOUND=2）：记录为 0，调用结束后删除新增值
            2 => {
                original = Some(0);
                true
            }
            _ => {
                RegCloseKey(key);
                return Err(format!("读取 SoftwareSASGeneration 失败: error={query}"));
            }
        };
        if should_change {
            let one = 1u32;
            let set = RegSetValueExW(
                key,
                value.as_ptr(),
                0,
                REG_DWORD,
                &one as *const u32 as *const u8,
                size_of::<u32>() as u32,
            );
            if set != 0 {
                RegCloseKey(key);
                return Err(format!("设置 SoftwareSASGeneration 失败: error={set}"));
            }
        }
        RegCloseKey(key);

        let result = call_send_sas();

        // 无论调用结果如何，都还原原策略值
        if let Some(orig) = original {
            let mut key: HKEY = ptr::null_mut();
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_WRITE, &mut key) == 0 {
                if orig == 0 {
                    RegDeleteValueW(key, value.as_ptr());
                } else {
                    RegSetValueExW(
                        key,
                        value.as_ptr(),
                        0,
                        REG_DWORD,
                        &orig as *const u32 as *const u8,
                        size_of::<u32>() as u32,
                    );
                }
                RegCloseKey(key);
            }
        }
        result
    }
}

fn call_send_sas() -> Result<(), String> {
    type SendSasFn = unsafe extern "system" fn(i32);
    unsafe {
        let module = LoadLibraryW(to_wide("sas.dll").as_ptr());
        if module.is_null() {
            return Err(format!(
                "加载 sas.dll 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let proc = GetProcAddress(module, c"SendSAS".as_ptr() as *const u8);
        let Some(proc) = proc else {
            FreeLibrary(module);
            return Err("sas.dll 中未找到 SendSAS".to_string());
        };
        let func: SendSasFn = std::mem::transmute(proc);
        func(0); // AsUser = FALSE
        FreeLibrary(module);
        Ok(())
    }
}

/// 获取当前进程 ID。
pub fn current_pid() -> u32 {
    unsafe { GetCurrentProcessId() }
}

/// 获取当前进程所在会话 ID。
pub fn current_session_id() -> Option<u32> {
    let mut sid = 0u32;
    if unsafe { ProcessIdToSessionId(current_pid(), &mut sid) } != 0 {
        Some(sid)
    } else {
        None
    }
}

/// 会话用户名字符串查询（`WTSUserName`）。
fn query_wts_string(
    session_id: u32,
    class: windows_sys::Win32::System::RemoteDesktop::WTS_INFO_CLASS,
) -> String {
    unsafe {
        let mut buf: *mut u16 = ptr::null_mut();
        let mut bytes = 0u32;
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            session_id,
            class,
            &mut buf,
            &mut bytes,
        ) != 0
        {
            if !buf.is_null() {
                let mut len = (bytes as usize / 2).min(256) as usize;
                while len > 0 && *buf.add(len - 1) == 0 {
                    len -= 1;
                }
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(buf, len));
                WTSFreeMemory(buf as *mut c_void);
                return s;
            }
        }
        String::new()
    }
}

/// 枚举本机可共享的 Windows 登录会话（参照 RustDesk `get_available_sessions`）：
/// 名称格式为 `窗口站:用户名`（如 `Console:Administrator`、`RDP-Tcp:User`）。
pub fn list_logon_sessions() -> Vec<restdesk_protocol::WindowsSession> {
    let mut out = Vec::new();
    unsafe {
        let mut info: *mut windows_sys::Win32::System::RemoteDesktop::WTS_SESSION_INFOW =
            ptr::null_mut();
        let mut count = 0u32;
        if WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut info, &mut count) == 0 {
            return out;
        }
        for i in 0..count as usize {
            let session = &*info.add(i);
            let sid = session.SessionId;
            if sid == 0 {
                continue;
            }
            let user = query_wts_string(sid, WTSUserName);
            if user.is_empty() {
                continue;
            }
            let mut station = query_wts_string(sid, WTSWinStationName);
            if station.is_empty() {
                let raw = session.pWinStationName;
                if !raw.is_null() {
                    let mut len = 0usize;
                    while *raw.add(len) != 0 && len < 256 {
                        len += 1;
                    }
                    station = String::from_utf16_lossy(std::slice::from_raw_parts(raw, len));
                }
            }
            let name = format!("{station}:{user}");
            out.push(restdesk_protocol::WindowsSession { sid, name });
        }
        WTSFreeMemory(info as *mut c_void);
    }
    out.sort_by_key(|s| s.sid);
    out
}

/// 启动服务控制分发器的编译期常量（避免在模块外部重复写状态码）。
pub const ACCEPTED_CONTROLS: u32 = SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN;
/// 服务停止控制码。
pub const CONTROL_STOP: u32 = SERVICE_CONTROL_STOP;
/// 服务关机控制码。
pub const CONTROL_SHUTDOWN: u32 = SERVICE_CONTROL_SHUTDOWN;
/// 运行状态。
pub const STATE_RUNNING: u32 = SERVICE_RUNNING;
/// 启动中状态。
pub const STATE_START_PENDING: u32 = SERVICE_START_PENDING;
/// 停止中状态。
pub const STATE_STOPPED: u32 = SERVICE_STOPPED;
/// 停止中状态。
pub const STATE_STOP_PENDING: u32 = SERVICE_STOP_PENDING;
