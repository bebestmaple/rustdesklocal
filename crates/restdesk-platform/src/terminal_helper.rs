//! Windows 远程终端 Helper 进程（参照 RustDesk `src/server/terminal_helper.rs`）。
//!
//! 后台服务 worker 以 SYSTEM 运行在活动会话中，若直接在 SYSTEM 令牌下创建 ConPTY 再以
//! 登录用户令牌启动 TUI 程序，会出现 vim/Claude Code 等 TUI 卡死问题。RustDesk 的做法是：
//!
//! ```text
//! SYSTEM worker
//!     |
//!     +-- CreateProcessAsUserW --> 终端 helper（以登录用户令牌运行）
//!     |                                |
//!     |                                +-- ConPTY/管道 --> shell
//!     |
//!     +-- 命名管道（仅 SYSTEM 与登录用户可访问） <---+
//! ```
//!
//! 协议为 5 字节帧头（1 字节类型 + 4 字节小端长度）+ 负载：
//! `MSG_TYPE_DATA` 为终端输入，`MSG_TYPE_RESIZE` 为 4 字节 `rows(u16 LE) + cols(u16 LE)`；
//! helper -> worker 的输出直接写原始字节流（与 RustDesk 一致）。

use std::ffi::{OsString, c_void};
use std::fs::File;
use std::io::{Read, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::FromRawHandle;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, SECURITY_ATTRIBUTES, SecurityImpersonation, TOKEN_USER,
    TokenPrimary, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessAsUserW,
    GetCurrentProcessId, GetExitCodeProcess, INFINITE, PROCESS_INFORMATION, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};

use super::terminal::{configure_utf8_shell_command, get_default_shell, utf8_shell_args};

/// helper 管道消息：终端输入数据。
pub(crate) const MSG_TYPE_DATA: u8 = 0x01;
/// helper 管道消息：调整终端尺寸。
pub(crate) const MSG_TYPE_RESIZE: u8 = 0x02;
/// 帧头长度（1 字节类型 + 4 字节小端长度）。
pub(crate) const MSG_HEADER_SIZE: usize = 5;
const MAX_PAYLOAD_SIZE: usize = 16 * 1024 * 1024;
const PIPE_BUFFER_SIZE: u32 = 65536;
const PIPE_CONNECTION_TIMEOUT_MS: u32 = 10_000;

static NEXT_PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

/// 以登录用户主令牌运行的 helper 进程句柄（读取 EOF/退出状态并支持强制结束）。
pub(crate) struct HelperChild {
    handle: HANDLE,
    pub(crate) pid: u32,
}

// 安全说明：Windows 进程 HANDLE 可跨线程传递，实际访问由 TerminalSession 独占持有。
unsafe impl Send for HelperChild {}

impl HelperChild {
    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<i32>> {
        if unsafe { WaitForSingleObject(self.handle, 0) } == WAIT_OBJECT_0 {
            let mut code: u32 = 0;
            if unsafe { GetExitCodeProcess(self.handle, &mut code) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            return Ok(Some(code as i32));
        }
        Ok(None)
    }

    pub(crate) fn kill(&mut self) -> std::io::Result<()> {
        unsafe {
            if TerminateProcess(self.handle, 1) == 0 {
                let err = std::io::Error::last_os_error();
                // 进程已经退出时 TerminateProcess 会失败，这里按已结束处理
                if self.try_wait()?.is_none() {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn wait(&mut self) -> std::io::Result<()> {
        unsafe {
            WaitForSingleObject(self.handle, INFINITE);
        }
        Ok(())
    }
}

impl Drop for HelperChild {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// 已启动的 helper 会话：服务端管道与进程句柄。
pub(crate) struct LaunchedHelper {
    pub(crate) input_pipe: File,
    pub(crate) output_pipe: File,
    pub(crate) child: HelperChild,
    pub(crate) pid: u32,
}

/// 登录用户主令牌（用于创建受限 DACL 管道与 CreateProcessAsUserW）。
pub(crate) struct UserToken(HANDLE);

impl UserToken {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for UserToken {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// 获取当前会话登录用户的主令牌。
///
/// 仅当本进程持有 SYSTEM 令牌（后台服务 worker）时 `WTSQueryUserToken` 才会成功；
/// 普通用户桌面进程会因缺少 SeTcbPrivilege 失败并返回 None，此时调用方直接在当前
/// 进程创建本地 ConPTY（与 RustDesk `user_token.is_none()` 分支一致）。
pub(crate) fn current_logon_user_token() -> Option<UserToken> {
    unsafe {
        let mut session_id: u32 = 0;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) == 0 || session_id == 0 {
            return None;
        }
        let mut query_token: HANDLE = ptr::null_mut();
        if WTSQueryUserToken(session_id, &mut query_token) == 0 || query_token.is_null() {
            return None;
        }
        let mut primary: HANDLE = ptr::null_mut();
        // 0x02000000 = MAXIMUM_ALLOWED
        let ok = DuplicateTokenEx(
            query_token,
            0x0200_0000,
            ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        );
        CloseHandle(query_token);
        if ok == 0 || primary.is_null() {
            None
        } else {
            Some(UserToken(primary))
        }
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 把 token 对应用户的 SID 转为字符串（例如 `S-1-5-21-...`）。
fn user_sid_string(token: &UserToken) -> Result<String, String> {
    unsafe {
        let mut needed: u32 = 0;
        GetTokenInformation(token.raw(), TokenUser, ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            return Err(format!(
                "获取令牌用户信息长度失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut buffer = vec![0u8; needed as usize];
        if GetTokenInformation(
            token.raw(),
            TokenUser,
            buffer.as_mut_ptr() as *mut c_void,
            needed,
            &mut needed,
        ) == 0
        {
            return Err(format!(
                "获取令牌用户 SID 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let token_user = &*(buffer.as_ptr() as *const TOKEN_USER);
        let mut sid_str_ptr: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_str_ptr) == 0
            || sid_str_ptr.is_null()
        {
            return Err(format!(
                "转换用户 SID 字符串失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut len = 0usize;
        while *sid_str_ptr.add(len) != 0 {
            len += 1;
        }
        let sid_slice = std::slice::from_raw_parts(sid_str_ptr, len);
        let sid = OsString::from_wide(sid_slice)
            .to_string_lossy()
            .into_owned();
        LocalFree(sid_str_ptr as *mut c_void);
        Ok(sid)
    }
}

fn encode_helper_message(msg_type: u8, payload: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(MSG_HEADER_SIZE + payload.len());
    msg.push(msg_type);
    msg.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    msg.extend_from_slice(payload);
    msg
}

/// 编码 DATA 消息（terminal.rs 的 helper 写线程使用）。
pub(crate) fn encode_data_message(payload: &[u8]) -> Vec<u8> {
    encode_helper_message(MSG_TYPE_DATA, payload)
}

/// 编码 RESIZE 消息（terminal.rs 的 helper resize 使用）。
pub(crate) fn encode_resize_message(rows: u16, cols: u16) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4);
    payload.extend_from_slice(&rows.to_le_bytes());
    payload.extend_from_slice(&cols.to_le_bytes());
    encode_helper_message(MSG_TYPE_RESIZE, &payload)
}

/// 创建仅允许 SYSTEM 与指定登录用户访问的命名管道服务端。
fn create_restricted_pipe(
    pipe_name: &str,
    server_writes: bool,
    user_token: &UserToken,
) -> Result<HANDLE, String> {
    let sid = user_sid_string(user_token)?;
    let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})");
    let mut sd: *mut c_void = ptr::null_mut();
    let sddl_wide = to_wide(&sddl);
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        )
    } == 0
        || sd.is_null()
    {
        return Err(format!(
            "创建管道安全描述符失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd,
        bInheritHandle: 0,
    };
    let access = if server_writes {
        PIPE_ACCESS_OUTBOUND
    } else {
        PIPE_ACCESS_INBOUND
    } | FILE_FLAG_OVERLAPPED;
    let name_wide = to_wide(pipe_name);
    let handle = unsafe {
        CreateNamedPipeW(
            name_wide.as_ptr(),
            access,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            PIPE_BUFFER_SIZE,
            PIPE_BUFFER_SIZE,
            5000,
            &sa,
        )
    };
    unsafe {
        LocalFree(sd);
    }
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!(
            "创建命名管道 {pipe_name} 失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(handle)
}

/// 等待 helper 连接指定命名管道；超时或失败返回错误并关闭句柄。
fn wait_for_pipe_connection(
    handle: HANDLE,
    pipe_name: &str,
    timeout_ms: u32,
) -> Result<File, String> {
    let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
    if event.is_null() {
        unsafe {
            CloseHandle(handle);
        }
        return Err(format!(
            "创建管道等待事件失败: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut overlapped: OVERLAPPED = unsafe { zeroed() };
    overlapped.hEvent = event;
    let connected = unsafe { ConnectNamedPipe(handle, &mut overlapped) };
    let mut ok = connected != 0;
    if !ok {
        let err = std::io::Error::last_os_error();
        match err.raw_os_error().unwrap_or(0) as u32 {
            ERROR_PIPE_CONNECTED => ok = true,
            ERROR_IO_PENDING => {
                let waited = unsafe { WaitForSingleObject(event, timeout_ms) };
                if waited == WAIT_OBJECT_0 {
                    let mut bytes = 0u32;
                    ok = unsafe { GetOverlappedResult(handle, &overlapped, &mut bytes, 0) } != 0;
                    if !ok {
                        let err = std::io::Error::last_os_error();
                        unsafe {
                            CloseHandle(event);
                            CloseHandle(handle);
                        }
                        return Err(format!("完成管道连接失败 {pipe_name}: {err}"));
                    }
                } else {
                    unsafe {
                        CloseHandle(event);
                        CloseHandle(handle);
                    }
                    return Err(format!("等待终端 helper 连接超时: {pipe_name}"));
                }
            }
            _ => {
                unsafe {
                    CloseHandle(event);
                    CloseHandle(handle);
                }
                return Err(format!("连接命名管道 {pipe_name} 失败: {err}"));
            }
        }
    }
    unsafe {
        CloseHandle(event);
    }
    if !ok {
        unsafe {
            CloseHandle(handle);
        }
        return Err(format!("命名管道 {pipe_name} 连接失败"));
    }
    // SAFETY: handle 为本次 CreateNamedPipeW 创建的有效管道句柄，所有权转交 File。
    Ok(unsafe { File::from_raw_handle(handle as _) })
}

/// 启动以登录用户令牌运行的终端 helper 进程，并等待其连接输入/输出命名管道。
pub(crate) fn launch_helper(
    user_token: UserToken,
    terminal_id: i32,
    rows: u16,
    cols: u16,
) -> Result<LaunchedHelper, String> {
    let exe_path = std::env::current_exe().map_err(|e| format!("获取当前 exe 路径失败: {e}"))?;
    let seq = NEXT_PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = format!(
        "rustdesklocal_term_{}_{}_{}",
        std::process::id(),
        terminal_id,
        seq
    );
    let input_pipe_name = format!(r"\\.\pipe\{base}_in");
    let output_pipe_name = format!(r"\\.\pipe\{base}_out");

    // 输入管道：服务端写入 DATA/RESIZE，helper 读取；输出管道：服务端读取，helper 写入
    let input_handle = create_restricted_pipe(&input_pipe_name, true, &user_token)?;
    let output_handle = match create_restricted_pipe(&output_pipe_name, false, &user_token) {
        Ok(h) => h,
        Err(e) => {
            unsafe {
                CloseHandle(input_handle);
            }
            return Err(e);
        }
    };

    let cmd_line = format!(
        "\"{}\" --terminal-helper {} {} {} {} {}",
        exe_path.display(),
        input_pipe_name,
        output_pipe_name,
        rows,
        cols,
        terminal_id
    );
    let exe_wide = exe_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<u16>>();
    let mut cmd_wide = to_wide(&cmd_line);

    let mut env: *mut c_void = ptr::null_mut();
    let env_ok = unsafe { CreateEnvironmentBlock(&mut env, user_token.raw(), 1) } != 0;
    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };
    let flags = CREATE_NO_WINDOW
        | if env_ok {
            CREATE_UNICODE_ENVIRONMENT
        } else {
            0
        };
    let created = unsafe {
        CreateProcessAsUserW(
            user_token.raw(),
            exe_wide.as_ptr(),
            cmd_wide.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            flags,
            if env_ok { env } else { ptr::null() },
            ptr::null(),
            &si,
            &mut pi,
        )
    };
    let create_err = std::io::Error::last_os_error();
    if env_ok && !env.is_null() {
        unsafe {
            DestroyEnvironmentBlock(env);
        }
    }
    if created == 0 {
        unsafe {
            CloseHandle(input_handle);
            CloseHandle(output_handle);
        }
        return Err(format!("启动终端 helper 失败: {create_err}"));
    }
    if !pi.hThread.is_null() {
        unsafe {
            CloseHandle(pi.hThread);
        }
    }
    let mut child = HelperChild {
        handle: pi.hProcess,
        pid: pi.dwProcessId,
    };

    let input_pipe = match wait_for_pipe_connection(
        input_handle,
        &input_pipe_name,
        PIPE_CONNECTION_TIMEOUT_MS,
    ) {
        Ok(f) => f,
        Err(e) => {
            unsafe {
                CloseHandle(output_handle);
            }
            let _ = child.kill();
            return Err(e);
        }
    };
    let output_pipe = match wait_for_pipe_connection(
        output_handle,
        &output_pipe_name,
        PIPE_CONNECTION_TIMEOUT_MS,
    ) {
        Ok(f) => f,
        Err(e) => {
            drop(input_pipe);
            let _ = child.kill();
            return Err(e);
        }
    };

    let pid = child.pid;
    log::info!("终端 helper 已启动: terminal_id={terminal_id} pid={pid}");
    Ok(LaunchedHelper {
        input_pipe,
        output_pipe,
        child,
        pid,
    })
}

type HelperMaster = Arc<Mutex<Option<Box<dyn portable_pty::MasterPty + Send>>>>;

/// helper 进程入口：`--terminal-helper <输入管道> <输出管道> <rows> <cols> <terminal_id>`。
pub fn run_terminal_helper(args: &[String]) -> Result<(), String> {
    if args.len() < 5 {
        return Err(
            "用法: --terminal-helper <输入管道> <输出管道> <rows> <cols> <terminal_id>".to_string(),
        );
    }
    let input_pipe_name = &args[0];
    let output_pipe_name = &args[1];
    let rows: u16 = args[2]
        .parse()
        .map_err(|e| format!("解析 rows '{}' 失败: {e}", args[2]))?;
    let cols: u16 = args[3]
        .parse()
        .map_err(|e| format!("解析 cols '{}' 失败: {e}", args[3]))?;
    let terminal_id: i32 = args[4]
        .parse()
        .map_err(|e| format!("解析 terminal_id '{}' 失败: {e}", args[4]))?;
    log::info!(
        "终端 helper 启动: terminal_id={terminal_id}, size={}x{}",
        cols,
        rows
    );

    let input_pipe = open_pipe(input_pipe_name, true)?;
    let output_pipe = open_pipe(output_pipe_name, false)?;

    // 优先 ConPTY（与 RustDesk 一致）；当前系统 ConPTY 不可用时回退标准管道 shell
    match spawn_helper_pty(rows, cols) {
        Ok((master, mut child, reader, writer, pid)) => {
            log::info!("终端 helper 已创建 ConPTY shell，pid={pid}");
            let exiting = Arc::new(AtomicBool::new(false));
            let input_thread =
                spawn_helper_input_thread(input_pipe, Arc::clone(&exiting), master, Some(writer));
            let mut output_file = output_pipe;
            let (done_tx, done_rx) = mpsc::channel();
            let output_thread = thread::spawn(move || {
                let mut reader = reader;
                pump_output_to_pipe(&mut reader, &mut output_file);
                let _ = done_tx.send(());
            });
            let status = child.wait();
            log::info!("终端 helper shell 退出: {status:?}");
            exiting.store(true, Ordering::SeqCst);
            // 最多等待输出泵 300ms 排空尾部数据，超时直接退出 helper 进程，
            // 避免子进程派生句柄导致 join 永远阻塞（服务端关闭会话时也会强制结束 helper）
            let _ = done_rx.recv_timeout(Duration::from_millis(300));
            let _ = output_thread;
            // 输入线程阻塞在命名管道读取上，不等待其退出；helper 进程退出后由系统回收。
            drop(input_thread);
            Ok(())
        }
        Err(pty_err) => {
            log::warn!("终端 helper 打开伪终端失败，回退为管道终端: {pty_err}");
            let shell = get_default_shell();
            let mut command = std::process::Command::new(&shell);
            for arg in utf8_shell_args(&shell) {
                command.arg(arg);
            }
            command
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            // 注意：不要给子 shell 设置 CREATE_NO_WINDOW（会导致 PowerShell 重定向标准输入时无输出）；
            // helper 进程本身由 CreateProcessAsUserW 以 CREATE_NO_WINDOW 拉起，子 shell 继承其隐藏控制台。
            let mut child = command
                .spawn()
                .map_err(|e| format!("启动终端 shell 失败: {e}"))?;
            let pid = child.id();
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| "获取 shell 标准输入失败".to_string())?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "获取 shell 标准输出失败".to_string())?;
            let stderr = child.stderr.take();
            log::info!("终端 helper 已创建管道 shell，pid={pid}");

            let exiting = Arc::new(AtomicBool::new(false));
            let output_shared = Arc::new(Mutex::new(output_pipe));
            let stdin_writer: Box<dyn Write + Send> = Box::new(stdin);
            let input_thread = spawn_helper_input_thread(
                input_pipe,
                Arc::clone(&exiting),
                Arc::new(Mutex::new(None)),
                Some(stdin_writer),
            );
            let (done_tx, done_rx) = mpsc::channel();
            let out_thread = {
                let output_shared = Arc::clone(&output_shared);
                let done_tx = done_tx.clone();
                let mut reader = stdout;
                thread::spawn(move || {
                    let mut pump = PipeOutputShim::new(output_shared);
                    pump_output_to_writer(&mut reader, &mut pump);
                    let _ = done_tx.send(());
                })
            };
            let err_thread = stderr.map(|reader| {
                let output_shared = Arc::clone(&output_shared);
                let done_tx = done_tx.clone();
                let mut reader = reader;
                thread::spawn(move || {
                    let mut pump = PipeOutputShim::new(output_shared);
                    pump_output_to_writer(&mut reader, &mut pump);
                    let _ = done_tx.send(());
                })
            });
            let expected_done = if err_thread.is_some() { 2 } else { 1 };
            let status = child.wait();
            log::info!("终端 helper 管道 shell 退出: {status:?}");
            exiting.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_millis(300);
            let mut received = 0;
            while received < expected_done {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match done_rx.recv_timeout(remaining) {
                    Ok(()) => received += 1,
                    Err(_) => break,
                }
            }
            let _ = out_thread;
            if let Some(h) = err_thread {
                let _ = h;
            }
            drop(input_thread);
            Ok(())
        }
    }
}

type HelperStdin = Box<dyn Write + Send>;

/// 读取 helper 输入管道帧线程：DATA 写入 shell 标准输入，RESIZE 调整伪终端尺寸。
fn spawn_helper_input_thread(
    mut input_pipe: File,
    exiting: Arc<AtomicBool>,
    master: HelperMaster,
    mut pty_writer: Option<HelperStdin>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut header = [0u8; MSG_HEADER_SIZE];
        let mut payload = Vec::new();
        loop {
            if exiting.load(Ordering::SeqCst) {
                break;
            }
            match read_exact_or_eof(&mut input_pipe, &mut header) {
                Ok(false) => break,
                Ok(true) => {}
                Err(e) => {
                    log::debug!("终端 helper 输入管道读取失败: {e}");
                    break;
                }
            }
            let msg_type = header[0];
            let payload_len =
                u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
            if payload_len > MAX_PAYLOAD_SIZE {
                log::warn!("终端 helper 收到超大消息: {payload_len} 字节");
                break;
            }
            payload.resize(payload_len, 0);
            if payload_len > 0 {
                match read_exact_or_eof(&mut input_pipe, &mut payload[..payload_len]) {
                    Ok(false) => break,
                    Ok(true) => {}
                    Err(e) => {
                        log::debug!("终端 helper 输入负载读取失败: {e}");
                        break;
                    }
                }
            }
            match msg_type {
                MSG_TYPE_DATA => {
                    if let Some(writer) = pty_writer.as_mut() {
                        if writer.write_all(&payload[..payload_len]).is_err() {
                            break;
                        }
                        let _ = writer.flush();
                    }
                }
                MSG_TYPE_RESIZE => {
                    if payload_len >= 4 {
                        let rows = u16::from_le_bytes([payload[0], payload[1]]);
                        let cols = u16::from_le_bytes([payload[2], payload[3]]);
                        if let Ok(guard) = master.lock() {
                            if let Some(master) = guard.as_ref() {
                                let _ = master.resize(portable_pty::PtySize {
                                    rows,
                                    cols,
                                    pixel_width: 0,
                                    pixel_height: 0,
                                });
                            }
                        }
                    }
                }
                _ => {
                    log::warn!("终端 helper 收到未知消息类型: {msg_type}");
                    break;
                }
            }
        }
    })
}

fn spawn_helper_pty(
    rows: u16,
    cols: u16,
) -> Result<
    (
        HelperMaster,
        Box<dyn portable_pty::Child + Send>,
        Box<dyn Read + Send>,
        Box<dyn Write + Send>,
        u32,
    ),
    String,
> {
    let pty_system = portable_pty::native_pty_system();
    let pair = pty_system
        .openpty(portable_pty::PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("打开伪终端失败: {e}"))?;
    let shell = get_default_shell();
    let mut cmd = portable_pty::CommandBuilder::new(&shell);
    configure_utf8_shell_command(&shell, &mut cmd);
    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("启动 shell 失败: {e}"))?;
    let pid = child.process_id().unwrap_or(0);
    let writer = pair
        .master
        .take_writer()
        .map_err(|e| format!("获取终端写入端失败: {e}"))?;
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("获取终端读取端失败: {e}"))?;
    let master = Arc::new(Mutex::new(Some(pair.master)));
    Ok((master, child, reader, writer, pid))
}

fn pump_output_to_pipe(reader: &mut dyn Read, output: &mut File) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if output.write_all(&buf[..n]).is_err() {
                    break;
                }
                let _ = output.flush();
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::WouldBlock {
                    log::debug!("终端 helper 读取 shell 输出失败: {e}");
                }
                break;
            }
        }
    }
}

fn pump_output_to_writer(reader: &mut dyn Read, writer: &mut dyn Write) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if writer.write_all(&buf[..n]).is_err() {
                    break;
                }
                let _ = writer.flush();
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::WouldBlock {
                    log::debug!("终端 helper 读取 shell 输出失败: {e}");
                }
                break;
            }
        }
    }
}

/// 管道回退分支：把 stdout/stderr 的字节块串行写入同一个共享输出管道。
struct PipeOutputShim {
    output: Arc<Mutex<File>>,
}

impl PipeOutputShim {
    fn new(output: Arc<Mutex<File>>) -> Self {
        Self { output }
    }
}

impl Write for PipeOutputShim {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self.output.lock().unwrap_or_else(|e| e.into_inner());
        guard.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let mut guard = self.output.lock().unwrap_or_else(|e| e.into_inner());
        guard.flush()
    }
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<bool> {
    let mut pos = 0;
    while pos < buf.len() {
        match reader.read(&mut buf[pos..]) {
            Ok(0) => return Ok(false),
            Ok(n) => pos += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn open_pipe(pipe_name: &str, for_read: bool) -> Result<File, String> {
    let wide = to_wide(pipe_name);
    let access = if for_read {
        FILE_GENERIC_READ
    } else {
        FILE_GENERIC_WRITE
    };
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(format!(
            "打开终端 helper {} 管道 {pipe_name} 失败: {}",
            if for_read { "输入" } else { "输出" },
            std::io::Error::last_os_error()
        ));
    }
    Ok(unsafe { File::from_raw_handle(handle as _) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn 测试管道服务端(pipe_name: &str, server_writes: bool) -> HANDLE {
        let access = if server_writes {
            PIPE_ACCESS_OUTBOUND
        } else {
            PIPE_ACCESS_INBOUND
        };
        let name_wide = to_wide(pipe_name);
        let handle = unsafe {
            CreateNamedPipeW(
                name_wide.as_ptr(),
                access,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                PIPE_BUFFER_SIZE,
                PIPE_BUFFER_SIZE,
                5000,
                ptr::null(),
            )
        };
        assert_ne!(handle, INVALID_HANDLE_VALUE, "创建测试管道失败");
        handle
    }

    fn 连接测试管道(handle: HANDLE, pipe_name: &str) -> File {
        let connected = unsafe { ConnectNamedPipe(handle, ptr::null_mut()) };
        if connected == 0 {
            let err = std::io::Error::last_os_error();
            assert_eq!(
                err.raw_os_error().map(|code| code as u32),
                Some(ERROR_PIPE_CONNECTED),
                "连接测试管道 {pipe_name} 失败: {err}"
            );
        }
        // SAFETY: handle 是上面 CreateNamedPipeW 创建的有效服务端管道句柄，所有权转交 File。
        unsafe { File::from_raw_handle(handle as _) }
    }

    #[test]
    fn helper消息编解码格式与rustdesk一致() {
        let data = encode_data_message(b"hello");
        assert_eq!(data[0], MSG_TYPE_DATA);
        assert_eq!(&data[1..5], &5u32.to_le_bytes());
        assert_eq!(&data[5..], b"hello");

        let resize = encode_resize_message(30, 100);
        assert_eq!(resize.len(), MSG_HEADER_SIZE + 4);
        assert_eq!(resize[0], MSG_TYPE_RESIZE);
        assert_eq!(&resize[1..5], &4u32.to_le_bytes());
        assert_eq!(u16::from_le_bytes([resize[5], resize[6]]), 30);
        assert_eq!(u16::from_le_bytes([resize[7], resize[8]]), 100);
    }

    #[test]
    fn helper自然退出返回成功并透传shell输出() {
        let _guard = crate::terminal::REAL_SHELL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let seq = NEXT_PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
        let base = format!(
            r"\\.\pipe\rustdesklocal_term_helper_test_{}_{}",
            std::process::id(),
            seq
        );
        let input_name = format!("{base}_in");
        let output_name = format!("{base}_out");
        let input_handle = 测试管道服务端(&input_name, true);
        let output_handle = 测试管道服务端(&output_name, false);

        let args = vec![
            input_name.clone(),
            output_name.clone(),
            "24".to_string(),
            "80".to_string(),
            "7".to_string(),
        ];
        let helper = thread::spawn(move || run_terminal_helper(&args));
        let mut input = 连接测试管道(input_handle, &input_name);
        let output = 连接测试管道(output_handle, &output_name);

        // 在辅助线程读取输出，边读边周期性重发命令：ConPTY/PowerShell 启动时可能发出
        // 光标位置查询（ESC[6n）等待终端回复，且初始化阶段可能清空早期输入，
        // 固定只写一次在冷启动较慢的 CI 机器上可能丢失。
        let marker = "RESTDESK_HELPER_EXIT_OK_4821";
        let script = format!("echo {marker}\r\nexit\r\n");
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let reader = thread::spawn(move || {
            let mut output = output;
            let mut buf = [0u8; 4096];
            loop {
                match output.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let mut collected = Vec::new();
        let mut saw_marker = false;
        let mut last_sent: Option<Instant> = None;
        let mut answered_dsr = 0usize;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && !helper.is_finished() {
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(20)) {
                collected.extend_from_slice(&chunk);
                let dsr_count = collected
                    .windows(4)
                    .filter(|window| *window == b"\x1b[6n")
                    .count();
                while answered_dsr < dsr_count {
                    if input.write_all(&encode_data_message(b"\x1b[1;1R")).is_err() {
                        break;
                    }
                    let _ = input.flush();
                    answered_dsr += 1;
                }
                if String::from_utf8_lossy(&collected).contains(marker) {
                    saw_marker = true;
                }
            }
            let now = Instant::now();
            if !saw_marker
                && last_sent
                    .is_none_or(|sent| now.duration_since(sent) >= Duration::from_millis(200))
            {
                if input
                    .write_all(&encode_data_message(script.as_bytes()))
                    .is_err()
                {
                    break;
                }
                let _ = input.flush();
                last_sent = Some(now);
            }
        }
        let result = helper.join().expect("helper 线程不应 panic");
        assert!(result.is_ok(), "helper 自然退出应返回成功: {result:?}");
        // helper 退出前最多等待输出泵 300ms 排空，这里再给读线程短暂收集尾部输出
        let drain_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(chunk) => collected.extend_from_slice(&chunk),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= drain_deadline || reader.is_finished() {
                        break;
                    }
                }
            }
        }
        while let Ok(chunk) = rx.try_recv() {
            collected.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&collected);
        assert!(
            text.contains(marker),
            "helper 输出应包含命令回显，实际收到: {text:?}"
        );
    }
}
