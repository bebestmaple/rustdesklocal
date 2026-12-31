//! 远程终端本地管理器（直接 PTY / Windows ConPTY）。
//!
//! 实现结构参照 RustDesk `src/server/terminal_service.rs`：
//! - `OutputBuffer` 按行缓存并限制内存占用，保留 UTF-8 边界；
//! - `Utf8ChunkAccumulator` 防止多字节字符跨 PTY 读取被拆开；
//! - 读写线程通过有界通道与 `TerminalManager` 解耦，输出由调用方定期轮询；
//! - 使用 `portable-pty` 打开原生伪终端并启动系统默认 shell。
//!
//! - 持久终端服务注册表按服务编号保留 PTY，断线重连时恢复会话并重放最近输出（参照 RustDesk 的 `TERMINAL_SERVICES`）。

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use restdesk_protocol::{
    CloseTerminal, OpenTerminal, ResizeTerminal, TerminalActionMsg, TerminalClosed, TerminalData,
    TerminalError, TerminalOpened, TerminalResponseMsg, compress_terminal_data,
    decompress_terminal_data,
};

/// 单个终端输出重放缓存上限（1 MiB）。
const MAX_OUTPUT_BUFFER_SIZE: usize = 1024 * 1024;
/// 单个终端输出缓存最大行数。
const MAX_BUFFER_LINES: usize = 10_000;
/// 读写线程通道容量（每块最大约 4 KiB）。
const CHANNEL_BUFFER_SIZE: usize = 500;
/// 子进程已退出但 reader 尚未 EOF 时的等待上限。
const EXIT_DRAIN_GRACE: Duration = Duration::from_millis(300);
/// 持久终端服务最大数量（参照 RustDesk `MAX_SERVICES`）。
const MAX_TERMINAL_SERVICES: usize = 100;
/// 非持久服务与空持久服务的空闲回收时长（参照 RustDesk，非持久 1 小时、空持久 2 小时）。
const NON_PERSISTENT_IDLE_TIMEOUT: Duration = Duration::from_secs(3600);
const EMPTY_PERSISTENT_IDLE_TIMEOUT: Duration = Duration::from_secs(7200);
/// 重连时重放的最近输出上限（参照 RustDesk `DEFAULT_RECONNECT_BUFFER_BYTES`）。
const RECONNECT_BUFFER_BYTES: usize = 8 * 1024;

/// 真实 shell 测试串行锁（终端管理器与终端 helper 测试共用）：并行拉起多个 ConPTY/管道
/// shell 时系统负载高可能导致测试进程在超时前收不到子 shell 输出。
#[cfg(test)]
pub(crate) static REAL_SHELL_TEST_LOCK: Mutex<()> = Mutex::new(());

/// 按行缓存终端输出，供断线重连或历史回放使用。
struct OutputBuffer {
    lines: VecDeque<Vec<u8>>,
    total_size: usize,
    last_line_incomplete: bool,
}

impl OutputBuffer {
    fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            total_size: 0,
            last_line_incomplete: false,
        }
    }

    fn append(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }

        let mut start = 0;
        if self.last_line_incomplete {
            if let Some(last_line) = self.lines.back_mut() {
                if let Some(newline_pos) = data.iter().position(|&b| b == b'\n') {
                    last_line.extend_from_slice(&data[..=newline_pos]);
                    self.total_size += newline_pos + 1;
                    start = newline_pos + 1;
                    self.last_line_incomplete = false;
                } else {
                    last_line.extend_from_slice(data);
                    self.total_size += data.len();
                    start = data.len();
                }
            }
        }

        let remaining = &data[start..];
        let ends_with_newline = remaining.last() == Some(&b'\n');
        let lines: Vec<&[u8]> = remaining.split(|&b| b == b'\n').collect();

        for (i, line) in lines.iter().enumerate() {
            if i == lines.len() - 1 && !ends_with_newline && !line.is_empty() {
                self.last_line_incomplete = true;
            }
            if !line.is_empty() || i < lines.len() - 1 {
                let mut line_data = line.to_vec();
                if i < lines.len() - 1 || ends_with_newline {
                    line_data.push(b'\n');
                }
                self.total_size += line_data.len();
                self.lines.push_back(line_data);
            }
        }

        while self.total_size > MAX_OUTPUT_BUFFER_SIZE || self.lines.len() > MAX_BUFFER_LINES {
            if self.lines.len() == 1 && self.last_line_incomplete {
                let line = &mut self.lines[0];
                line.drain(..line.len().saturating_sub(MAX_OUTPUT_BUFFER_SIZE / 2));
                self.total_size = line.len();
                break;
            }
            if let Some(removed) = self.lines.pop_front() {
                self.total_size = self.total_size.saturating_sub(removed.len());
                if self.lines.is_empty() {
                    self.last_line_incomplete = false;
                }
            } else {
                self.total_size = 0;
                self.last_line_incomplete = false;
                break;
            }
        }
    }

    #[allow(dead_code)]
    fn get_recent(&self, max_bytes: usize) -> Vec<u8> {
        if max_bytes == 0 {
            return Vec::new();
        }
        let mut chunks: Vec<&[u8]> = Vec::new();
        let mut size = 0;
        for line in self.lines.iter().rev() {
            if size + line.len() > max_bytes {
                if size == 0 && line.len() > max_bytes {
                    let mut offset = line.len() - max_bytes;
                    let mut skipped = 0u8;
                    while skipped < 3
                        && offset < line.len()
                        && (line[offset] & 0b1100_0000) == 0b1000_0000
                    {
                        offset += 1;
                        skipped += 1;
                    }
                    if offset < line.len() {
                        chunks.push(&line[offset..]);
                        size = line.len() - offset;
                    }
                }
                break;
            }
            size += line.len();
            chunks.push(line);
        }
        chunks.reverse();
        let mut result = Vec::with_capacity(size);
        for chunk in chunks {
            result.extend_from_slice(chunk);
        }
        result
    }
}

/// 找出不截断 UTF-8 多字节字符的最大前缀位置。
fn find_utf8_split_point(buf: &[u8]) -> usize {
    if buf.is_empty() {
        return 0;
    }
    let start = buf.len().saturating_sub(3);
    for i in (start..buf.len()).rev() {
        let b = buf[i];
        if b & 0x80 == 0 {
            return buf.len();
        }
        if b & 0xC0 == 0x80 {
            continue;
        }
        let seq_len = if b & 0xE0 == 0xC0 {
            2
        } else if b & 0xF0 == 0xE0 {
            3
        } else if b & 0xF8 == 0xF0 {
            4
        } else {
            return buf.len();
        };
        return if buf.len() - i >= seq_len {
            buf.len()
        } else {
            i
        };
    }
    buf.len()
}

/// 跨 PTY 读取块拼接被拆开的 UTF-8 字符尾部。
#[derive(Default)]
struct Utf8ChunkAccumulator {
    remainder: Vec<u8>,
}

impl Utf8ChunkAccumulator {
    fn push_chunk(&mut self, mut data: Vec<u8>) -> Option<Vec<u8>> {
        if data.is_empty() {
            return None;
        }
        let had_remainder = !self.remainder.is_empty();
        if had_remainder {
            let mut combined = std::mem::take(&mut self.remainder);
            combined.extend_from_slice(&data);
            data = combined;
        }
        let split = find_utf8_split_point(&data);
        if split == data.len() {
            return Some(data);
        }
        if !had_remainder && split > 0 && std::str::from_utf8(&data[..split]).is_err() {
            return Some(data);
        }
        self.remainder = data.split_off(split);
        if data.is_empty() { None } else { Some(data) }
    }

    fn finish(&mut self) -> Option<Vec<u8>> {
        if self.remainder.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.remainder))
        }
    }
}

fn try_send_output(
    output_tx: &SyncSender<Vec<u8>>,
    data: Vec<u8>,
    terminal_id: i32,
    mut drop_count: u64,
) -> (bool, u64) {
    match output_tx.try_send(data) {
        Ok(()) => (false, 0),
        Err(TrySendError::Full(_)) => {
            drop_count += 1;
            if drop_count == 1 || drop_count % 100 == 0 {
                log::warn!(
                    "终端 {} 输出通道已满，累计丢弃 {} 块输出",
                    terminal_id,
                    drop_count
                );
            }
            (false, drop_count)
        }
        Err(TrySendError::Disconnected(_)) => (true, drop_count),
    }
}

/// 默认 shell（与 RustDesk Windows 实现一致：优先 PowerShell 7，再 Windows PowerShell，最后 cmd）。
#[cfg(windows)]
pub(crate) fn get_default_shell() -> String {
    let pwsh_paths = [
        "pwsh.exe",
        r"C:\Program Files\PowerShell\7\pwsh.exe",
        r"C:\Program Files\PowerShell\6\pwsh.exe",
    ];
    for path in &pwsh_paths {
        if std::path::Path::new(path).exists() {
            return path.to_string();
        }
    }
    let powershell_path = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
    if std::path::Path::new(powershell_path).exists() {
        return powershell_path.to_string();
    }
    std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string())
}

#[cfg(not(windows))]
fn get_default_shell() -> String {
    if let Ok(shell) = std::env::var("SHELL") {
        if !shell.is_empty() {
            return shell;
        }
    }
    for shell in ["/bin/bash", "/bin/zsh", "/bin/sh"] {
        if std::path::Path::new(shell).exists() {
            return shell.to_string();
        }
    }
    "/bin/sh".to_string()
}

/// Windows 下强制 shell 使用 UTF-8 代码页（与 RustDesk 的 `configure_utf8_shell_command` 一致）。
#[cfg(windows)]
pub(crate) fn configure_utf8_shell_command(shell: &str, cmd: &mut portable_pty::CommandBuilder) {
    let name = std::path::Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
        .to_ascii_lowercase();
    let args: Vec<String> = if name == "cmd.exe" || name == "cmd" {
        vec!["/K".to_string(), "chcp 65001 >NUL".to_string()]
    } else if name == "pwsh.exe" || name == "pwsh" || name == "powershell.exe" {
        vec![
            "-NoLogo".to_string(),
            "-NoExit".to_string(),
            "-Command".to_string(),
            "chcp.com 65001 > $null; [Console]::InputEncoding = [System.Text.Encoding]::UTF8; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8".to_string(),
        ]
    } else {
        Vec::new()
    };
    for arg in args {
        cmd.arg(arg);
    }
}

/// 统一封装伪终端子进程与管道回退子进程。
enum TerminalChild {
    Pty(Box<dyn portable_pty::Child + Send>),
    Pipe(std::process::Child),
    /// 登录用户 token 拉起的终端 helper 进程（服务模式）
    #[cfg(windows)]
    Helper(crate::terminal_helper::HelperChild),
}

impl TerminalChild {
    fn try_wait(&mut self) -> std::io::Result<Option<i32>> {
        match self {
            Self::Pty(child) => Ok(child
                .try_wait()?
                .map(|s| i32::try_from(s.exit_code()).unwrap_or(i32::MAX))),
            Self::Pipe(child) => Ok(child.try_wait()?.map(|s| s.code().unwrap_or(0))),
            #[cfg(windows)]
            Self::Helper(child) => child.try_wait(),
        }
    }

    fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Self::Pty(child) => child.kill(),
            Self::Pipe(child) => child.kill(),
            #[cfg(windows)]
            Self::Helper(child) => child.kill(),
        }
    }

    fn wait(&mut self) -> std::io::Result<()> {
        match self {
            Self::Pty(child) => child.wait().map(|_| ()),
            Self::Pipe(child) => child.wait().map(|_| ()),
            #[cfg(windows)]
            Self::Helper(child) => child.wait(),
        }
    }
}

struct TerminalSession {
    pid: u32,
    rows: u16,
    cols: u16,
    /// ConPTY 主端句柄；管道回退与 helper 模式下为 None
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    /// helper 模式下的输入命名管道（DATA/RESIZE 帧写入端）
    helper_input: Option<Arc<Mutex<File>>>,
    child: TerminalChild,
    input_tx: SyncSender<Vec<u8>>,
    output_rx: Receiver<Vec<u8>>,
    output_buffer: OutputBuffer,
    eof: bool,
    exited_at: Option<Instant>,
    exit_code: Option<i32>,
    /// 重连时需要先发给主控端的最近输出（由输出缓存与通道积压合并生成）
    pending_replay: Option<Vec<u8>>,
}

impl TerminalSession {
    /// 重连时汇总最近输出并安排重放（参照 RustDesk 的 pending_buffer 逻辑）。
    fn prepare_reconnect(&mut self) {
        let mut backlog = 0usize;
        while backlog < CHANNEL_BUFFER_SIZE {
            match self.output_rx.try_recv() {
                Ok(chunk) => {
                    self.output_buffer.append(&chunk);
                    backlog += 1;
                }
                Err(_) => break,
            }
        }
        let recent = self.output_buffer.get_recent(RECONNECT_BUFFER_BYTES);
        if !recent.is_empty() {
            self.pending_replay = Some(recent);
        }
    }
}

/// 会话级远程终端管理器。
pub struct TerminalManager {
    service_id: String,
    next_id: i32,
    sessions: HashMap<i32, TerminalSession>,
    /// 断线后是否保留会话（对应 RustDesk 客户端 terminal_persistent 选项）
    persistent: bool,
    /// 新连接首次打开时是否把已有持久会话重新关联给客户端
    needs_session_sync: bool,
}

impl TerminalManager {
    /// 创建终端管理器；`service_id` 用于在 `TerminalOpened` 中标识终端服务。
    pub fn new(service_id: impl Into<String>) -> Self {
        Self {
            service_id: service_id.into(),
            next_id: 1,
            sessions: HashMap::new(),
            persistent: false,
            needs_session_sync: false,
        }
    }

    /// 持久服务编号。
    pub fn service_id(&self) -> &str {
        &self.service_id
    }

    /// 当前是否启用断线保留会话。
    pub fn is_persistent(&self) -> bool {
        self.persistent
    }

    /// 更新断线保留会话设置。
    pub fn set_persistent(&mut self, persistent: bool) {
        self.persistent = persistent;
    }

    /// 新连接接入时标记需要把已有会话同步给主控端。
    pub fn mark_needs_session_sync(&mut self) {
        self.needs_session_sync = true;
    }

    /// 是否仍有存活终端。
    pub fn has_sessions(&self) -> bool {
        !self.sessions.is_empty()
    }

    /// 当前仍存活的终端会话数。
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// 当前仍存活的终端会话编号列表。
    pub fn terminal_ids(&self) -> Vec<i32> {
        self.sessions.keys().copied().collect()
    }

    /// 处理一条来自主控端的终端操作；需要立即返回的响应（打开/关闭/错误）通过返回值给出。
    pub fn handle_action(&mut self, action: TerminalActionMsg) -> Option<TerminalResponseMsg> {
        match action {
            TerminalActionMsg::Open(open) => Some(self.handle_open(open)),
            TerminalActionMsg::Resize(resize) => self.handle_resize(resize),
            TerminalActionMsg::Data(data) => self.handle_data(data),
            TerminalActionMsg::Close(close) => Some(self.handle_close(close)),
        }
    }

    fn handle_open(&mut self, open: OpenTerminal) -> TerminalResponseMsg {
        // 重连时恢复已有持久会话：显式指定已存在的编号直接复用；新连接首次 open(0)
        // 时把编号最小的存活会话关联给该连接（参照 RustDesk needs_session_sync 重映射）。
        let mut reuse_id = if open.terminal_id > 0 && self.sessions.contains_key(&open.terminal_id)
        {
            Some(open.terminal_id)
        } else {
            None
        };
        if reuse_id.is_none() && self.needs_session_sync && !self.sessions.is_empty() {
            reuse_id = self.sessions.keys().copied().min();
        }
        if let Some(terminal_id) = reuse_id {
            let other_ids: Vec<i32> = self
                .sessions
                .keys()
                .copied()
                .filter(|&id| id != terminal_id)
                .collect();
            let sync = self.needs_session_sync;
            self.needs_session_sync = false;
            if let Some(session) = self.sessions.get_mut(&terminal_id) {
                session.prepare_reconnect();
                let has_pending = session.pending_replay.is_some();
                let pid = session.pid;
                return TerminalResponseMsg::Opened(TerminalOpened {
                    terminal_id,
                    success: true,
                    message: if has_pending {
                        "已恢复现有终端（重放缓存输出）".to_string()
                    } else {
                        "已恢复现有终端".to_string()
                    },
                    pid,
                    service_id: self.service_id.clone(),
                    persistent_sessions: if sync { other_ids } else { Vec::new() },
                    replay_terminal_output: has_pending,
                });
            }
        }
        let terminal_id = if open.terminal_id <= 0 {
            let id = self.next_id;
            self.next_id = self.next_id.wrapping_add(1).max(1);
            id
        } else {
            open.terminal_id
        };
        if self.sessions.contains_key(&terminal_id) {
            return TerminalResponseMsg::Error(TerminalError {
                terminal_id,
                message: format!("终端 {terminal_id} 已存在"),
            });
        }
        let rows = open.rows.clamp(1, 500) as u16;
        let cols = open.cols.clamp(1, 1000) as u16;
        match spawn_terminal(terminal_id, rows, cols) {
            Ok(session) => {
                let pid = session.pid;
                self.sessions.insert(terminal_id, session);
                self.needs_session_sync = false;
                TerminalResponseMsg::Opened(TerminalOpened {
                    terminal_id,
                    success: true,
                    message: "Terminal opened".to_string(),
                    pid,
                    service_id: self.service_id.clone(),
                    persistent_sessions: Vec::new(),
                    replay_terminal_output: false,
                })
            }
            Err(message) => TerminalResponseMsg::Error(TerminalError {
                terminal_id,
                message,
            }),
        }
    }

    fn handle_resize(&mut self, resize: ResizeTerminal) -> Option<TerminalResponseMsg> {
        let Some(session) = self.sessions.get_mut(&resize.terminal_id) else {
            return Some(TerminalResponseMsg::Error(TerminalError {
                terminal_id: resize.terminal_id,
                message: format!("终端 {} 不存在", resize.terminal_id),
            }));
        };
        let rows = resize.rows.clamp(1, 500) as u16;
        let cols = resize.cols.clamp(1, 1000) as u16;
        let size = portable_pty::PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        #[cfg(windows)]
        if let Some(helper_input) = session.helper_input.as_ref() {
            let frame = crate::terminal_helper::encode_resize_message(rows, cols);
            // 在锁内一次性写入完整帧，避免与输入线程 DATA 帧交错
            let mut pipe = helper_input.lock().unwrap_or_else(|e| e.into_inner());
            let result = pipe
                .write_all(&frame)
                .and_then(|_| pipe.flush())
                .map_err(|e| format!("发送终端尺寸调整失败: {e}"));
            drop(pipe);
            return match result {
                Ok(()) => {
                    session.rows = rows;
                    session.cols = cols;
                    None
                }
                Err(message) => Some(TerminalResponseMsg::Error(TerminalError {
                    terminal_id: resize.terminal_id,
                    message,
                })),
            };
        }
        match session.master.as_ref() {
            Some(master) => match master.resize(size) {
                Ok(()) => {
                    session.rows = rows;
                    session.cols = cols;
                    None
                }
                Err(err) => Some(TerminalResponseMsg::Error(TerminalError {
                    terminal_id: resize.terminal_id,
                    message: format!("调整终端尺寸失败: {err}"),
                })),
            },
            // 管道回退模式没有伪终端尺寸概念，记录新尺寸但不报错
            None => {
                session.rows = rows;
                session.cols = cols;
                None
            }
        }
    }

    fn handle_data(&mut self, data: TerminalData) -> Option<TerminalResponseMsg> {
        let bytes = if data.compressed {
            match decompress_terminal_data(&data.data) {
                Ok(bytes) => bytes,
                Err(err) => {
                    return Some(TerminalResponseMsg::Error(TerminalError {
                        terminal_id: data.terminal_id,
                        message: format!("终端输入解压失败: {err}"),
                    }));
                }
            }
        } else {
            data.data
        };
        let Some(session) = self.sessions.get_mut(&data.terminal_id) else {
            return Some(TerminalResponseMsg::Error(TerminalError {
                terminal_id: data.terminal_id,
                message: format!("终端 {} 不存在", data.terminal_id),
            }));
        };
        match session.input_tx.try_send(bytes) {
            Ok(()) => None,
            Err(TrySendError::Full(_)) => Some(TerminalResponseMsg::Error(TerminalError {
                terminal_id: data.terminal_id,
                message: "终端输入缓冲区已满".to_string(),
            })),
            Err(TrySendError::Disconnected(_)) => Some(TerminalResponseMsg::Error(TerminalError {
                terminal_id: data.terminal_id,
                message: "终端输入通道已关闭".to_string(),
            })),
        }
    }

    fn handle_close(&mut self, close: CloseTerminal) -> TerminalResponseMsg {
        let Some(mut session) = self.sessions.remove(&close.terminal_id) else {
            return TerminalResponseMsg::Error(TerminalError {
                terminal_id: close.terminal_id,
                message: format!("终端 {} 不存在", close.terminal_id),
            });
        };
        let exit_code = terminate_session(&mut session);
        TerminalResponseMsg::Closed(TerminalClosed {
            terminal_id: close.terminal_id,
            exit_code,
        })
    }

    /// 轮询所有终端会话：收集新输出、压缩后生成响应，并在进程退出后发出关闭通知。
    pub fn poll_outputs(&mut self) -> Vec<TerminalResponseMsg> {
        let mut responses = Vec::new();
        let mut to_remove = Vec::new();
        let ids: Vec<i32> = self.sessions.keys().copied().collect();
        for id in ids {
            let Some(session) = self.sessions.get_mut(&id) else {
                continue;
            };
            // 重连缓存先于新输出发送，保证界面先看到断线前的上下文
            if let Some(pending) = session.pending_replay.take() {
                let (data, compressed) = compress_terminal_data(&pending);
                responses.push(TerminalResponseMsg::Data(TerminalData {
                    terminal_id: id,
                    data,
                    compressed,
                }));
            }
            let mut received = Vec::new();
            loop {
                match session.output_rx.try_recv() {
                    Ok(chunk) => received.push(chunk),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        session.eof = true;
                        break;
                    }
                }
            }
            for chunk in &received {
                session.output_buffer.append(chunk);
            }
            for chunk in received {
                let (data, compressed) = compress_terminal_data(&chunk);
                responses.push(TerminalResponseMsg::Data(TerminalData {
                    terminal_id: id,
                    data,
                    compressed,
                }));
            }

            if session.exit_code.is_none() {
                match session.child.try_wait() {
                    Ok(Some(code)) => {
                        session.exit_code = Some(code);
                        session.exited_at = Some(Instant::now());
                    }
                    Ok(None) => {}
                    Err(err) => {
                        log::warn!("查询终端 {id} 退出状态失败: {err}");
                    }
                }
            }

            let exited = session.exit_code.is_some();
            let drain_elapsed = session
                .exited_at
                .map(|t| t.elapsed() >= EXIT_DRAIN_GRACE)
                .unwrap_or(false);
            if exited && (session.eof || drain_elapsed) {
                let exit_code = session.exit_code.unwrap_or(0);
                responses.push(TerminalResponseMsg::Closed(TerminalClosed {
                    terminal_id: id,
                    exit_code,
                }));
                to_remove.push(id);
            }
        }
        for id in to_remove {
            if let Some(mut session) = self.sessions.remove(&id) {
                // 会话已自然退出，清理残留子进程并释放 PTY 句柄
                let _ = session.child.kill();
            }
        }
        responses
    }

    /// 结束当前全部终端会话（连接断开或服务停止时调用）。
    pub fn shutdown_all(&mut self) {
        let sessions: Vec<_> = self.sessions.drain().map(|(_, s)| s).collect();
        for mut session in sessions {
            terminate_session(&mut session);
        }
    }
}

impl Drop for TerminalManager {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

/// 进程级持久终端服务注册表（对应 RustDesk 的 `TERMINAL_SERVICES`）。
struct TerminalRegistryEntry {
    manager: Arc<Mutex<TerminalManager>>,
    last_activity: Instant,
}

static TERMINAL_SERVICES: OnceLock<Mutex<HashMap<String, TerminalRegistryEntry>>> = OnceLock::new();

fn terminal_registry() -> &'static Mutex<HashMap<String, TerminalRegistryEntry>> {
    TERMINAL_SERVICES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cleanup_idle_services(services: &mut HashMap<String, TerminalRegistryEntry>) {
    let now = Instant::now();
    let mut removed = Vec::new();
    services.retain(|id, entry| {
        let keep = match entry.manager.lock() {
            Ok(manager) => {
                if !manager.is_persistent() {
                    now.duration_since(entry.last_activity) <= NON_PERSISTENT_IDLE_TIMEOUT
                } else if !manager.has_sessions() {
                    now.duration_since(entry.last_activity) <= EMPTY_PERSISTENT_IDLE_TIMEOUT
                } else {
                    true
                }
            }
            Err(_) => false,
        };
        if !keep {
            removed.push(id.clone());
        }
        keep
    });
    for id in &removed {
        log::info!("清理空闲终服务: {id}");
    }
}

/// 获取或创建持久终端服务；`requested_id` 为空时使用 `fallback_id` 作为新服务编号。
pub fn acquire_terminal_service(
    requested_id: &str,
    fallback_id: String,
    persistent: bool,
) -> Result<Arc<Mutex<TerminalManager>>, String> {
    let requested_id = requested_id.trim();
    let service_id = if requested_id.is_empty() {
        fallback_id
    } else if requested_id.len() <= 128 {
        requested_id.to_string()
    } else {
        return Err("终端服务编号过长".to_string());
    };
    let mut services = terminal_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    cleanup_idle_services(&mut services);
    if let Some(entry) = services.get_mut(&service_id) {
        let manager = Arc::clone(&entry.manager);
        entry.last_activity = Instant::now();
        drop(services);
        if let Ok(mut guard) = manager.lock() {
            guard.set_persistent(persistent);
            guard.mark_needs_session_sync();
        }
        return Ok(manager);
    }
    if services.len() >= MAX_TERMINAL_SERVICES {
        return Err(format!("终端服务数量已达上限（{MAX_TERMINAL_SERVICES}）"));
    }
    let manager = Arc::new(Mutex::new(TerminalManager::new(service_id.clone())));
    if let Ok(mut guard) = manager.lock() {
        guard.set_persistent(persistent);
    }
    services.insert(
        service_id,
        TerminalRegistryEntry {
            manager: Arc::clone(&manager),
            last_activity: Instant::now(),
        },
    );
    Ok(manager)
}

/// 会话结束时归还服务：永久保留时只刷新活动时间，非持久时从注册表移除并结束终端。
pub fn finish_terminal_service(
    service_id: &str,
    manager: &Arc<Mutex<TerminalManager>>,
    keep_alive: bool,
) {
    let mut services = terminal_registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if keep_alive {
        if let Some(entry) = services.get_mut(service_id) {
            entry.last_activity = Instant::now();
        }
        return;
    }
    services.remove(service_id);
    drop(services);
    if let Ok(mut guard) = manager.lock() {
        guard.shutdown_all();
    }
}

/// 立即销毁会话所属的终端服务（权限被收回或服务停止时调用，无论是否持久）。
pub fn release_terminal_service(service_id: &str, manager: &Arc<Mutex<TerminalManager>>) {
    if let Some(mut services) = terminal_registry().lock().ok() {
        services.remove(service_id);
    }
    if let Ok(mut guard) = manager.lock() {
        guard.shutdown_all();
    }
}

fn terminate_session(session: &mut TerminalSession) -> i32 {
    let exit_code = match session.child.try_wait() {
        Ok(Some(code)) => code,
        _ => {
            let _ = session.child.kill();
            let _ = session.child.wait();
            0
        }
    };
    // 唤醒写线程并丢弃通道，促使读写线程退出
    let _ = session.input_tx.try_send(Vec::new());
    exit_code
}

/// Windows 下启动 shell 的参数列表（与 RustDesk `utf8_shell_args` 一致）。
pub(crate) fn utf8_shell_args(shell: &str) -> Vec<String> {
    let name = std::path::Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(shell)
        .to_ascii_lowercase();
    if name == "cmd.exe" || name == "cmd" {
        vec!["/K".to_string(), "chcp 65001 >NUL".to_string()]
    } else if name == "pwsh.exe" || name == "pwsh" || name == "powershell.exe" {
        vec![
            "-NoLogo".to_string(),
            "-NoExit".to_string(),
            "-Command".to_string(),
            "chcp.com 65001 > $null; [Console]::InputEncoding = [System.Text.Encoding]::UTF8; [Console]::OutputEncoding = [System.Text.Encoding]::UTF8".to_string(),
        ]
    } else {
        Vec::new()
    }
}

/// 把任意 `Read` 的输出经 UTF-8 边界处理后泵入输出通道。
fn pump_reader(mut reader: Box<dyn Read + Send>, output_tx: SyncSender<Vec<u8>>, id: i32) {
    let mut buf = vec![0u8; 4096];
    let mut utf8_chunks = Utf8ChunkAccumulator::default();
    let mut drop_count: u64 = 0;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                if let Some(data) = utf8_chunks.finish() {
                    let _ = try_send_output(&output_tx, data, id, drop_count);
                }
                break;
            }
            Ok(n) => {
                if let Some(data) = utf8_chunks.push_chunk(buf[..n].to_vec()) {
                    let (disconnected, next_drops) =
                        try_send_output(&output_tx, data, id, drop_count);
                    drop_count = next_drops;
                    if disconnected {
                        break;
                    }
                }
            }
            Err(err) => {
                if err.kind() != std::io::ErrorKind::Interrupted {
                    log::debug!("终端 {id} 读取结束: {err}");
                }
                if let Some(data) = utf8_chunks.finish() {
                    let _ = try_send_output(&output_tx, data, id, drop_count);
                }
                break;
            }
        }
    }
}

/// helper 输入管道写线程：把主控端输入帧封装为 DATA 消息写入受限命名管道。
#[cfg(windows)]
fn spawn_helper_writer_thread(
    pipe: Arc<Mutex<File>>,
    input_rx: Receiver<Vec<u8>>,
    id: i32,
) -> Result<(), String> {
    thread::Builder::new()
        .name(format!("terminal-helper-writer-{id}"))
        .spawn(move || {
            while let Ok(data) = input_rx.recv() {
                if data.is_empty() {
                    continue;
                }
                let frame = crate::terminal_helper::encode_data_message(&data);
                let mut guard = pipe.lock().unwrap_or_else(|e| e.into_inner());
                if let Err(err) = guard.write_all(&frame) {
                    log::warn!("终端 helper 输入管道写入失败: {err}");
                    break;
                }
                let _ = guard.flush();
            }
        })
        .map_err(|e| format!("启动终端 helper 写线程失败: {e}"))?;
    Ok(())
}

/// 启动写入线程：把输入通道的数据写入 shell 标准输入。
fn spawn_writer_thread(
    mut writer: Box<dyn Write + Send>,
    input_rx: Receiver<Vec<u8>>,
    id: i32,
) -> Result<(), String> {
    thread::Builder::new()
        .name(format!("terminal-writer-{id}"))
        .spawn(move || {
            while let Ok(data) = input_rx.recv() {
                if data.is_empty() {
                    continue;
                }
                if let Err(err) = writer.write_all(&data) {
                    log::warn!("终端 {id} 写入失败: {err}");
                    break;
                }
                let _ = writer.flush();
            }
        })
        .map_err(|e| format!("启动终端写线程失败: {e}"))?;
    Ok(())
}

struct ShellPipes {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
    stderr: Option<Box<dyn Read + Send>>,
    pid: u32,
}

#[cfg(windows)]
fn spawn_piped_shell() -> Result<(TerminalChild, ShellPipes), String> {
    use std::process::{Command, Stdio};

    let shell = get_default_shell();
    let mut command = Command::new(&shell);
    for arg in utf8_shell_args(&shell) {
        command.arg(arg);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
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
    Ok((
        TerminalChild::Pipe(child),
        ShellPipes {
            reader: Box::new(stdout),
            writer: Box::new(stdin),
            stderr: stderr.map(|e| Box::new(e) as Box<dyn Read + Send>),
            pid,
        },
    ))
}

#[cfg(not(windows))]
fn spawn_piped_shell() -> Result<(TerminalChild, ShellPipes), String> {
    Err("当前平台不支持终端回退".to_string())
}

/// 优先使用 RustDesk 同款 portable-pty（Windows ConPTY）；在 ConPTY 不可用的环境
/// （如部分精简系统/受限会话）自动回退为标准管道 shell，保证基础命令交互可用。
fn spawn_terminal(id: i32, rows: u16, cols: u16) -> Result<TerminalSession, String> {
    // 后台服务 worker 以 SYSTEM 运行在活动会话中：优先通过登录用户 token 拉起 helper 进程
    // （参照 RustDesk terminal_helper，解决 SYSTEM 服务创建 ConPTY + 用户进程 TUI 挂起问题）；
    // 若无法取得登录用户 token（普通桌面进程），直接在当前进程创建本地伪终端。
    #[cfg(windows)]
    if let Some(token) = crate::terminal_helper::current_logon_user_token() {
        let helper = crate::terminal_helper::launch_helper(token, id, rows, cols)?;
        let (input_tx, input_rx) = mpsc::sync_channel::<Vec<u8>>(CHANNEL_BUFFER_SIZE);
        let (output_tx, output_rx) = mpsc::sync_channel::<Vec<u8>>(CHANNEL_BUFFER_SIZE);
        let input_pipe = Arc::new(Mutex::new(helper.input_pipe));
        spawn_helper_writer_thread(Arc::clone(&input_pipe), input_rx, id)?;
        let output_file = helper.output_pipe;
        thread::Builder::new()
            .name(format!("terminal-helper-reader-{id}"))
            .spawn(move || pump_reader(Box::new(output_file), output_tx, id))
            .map_err(|e| format!("启动终端 helper 读线程失败: {e}"))?;
        return Ok(TerminalSession {
            pid: helper.pid,
            rows,
            cols,
            master: None,
            helper_input: Some(input_pipe),
            child: TerminalChild::Helper(helper.child),
            input_tx,
            output_rx,
            output_buffer: OutputBuffer::new(),
            eof: false,
            exited_at: None,
            exit_code: None,
            pending_replay: None,
        });
    }

    let (input_tx, input_rx) = mpsc::sync_channel::<Vec<u8>>(CHANNEL_BUFFER_SIZE);
    let (output_tx, output_rx) = mpsc::sync_channel::<Vec<u8>>(CHANNEL_BUFFER_SIZE);

    match spawn_pty_shell(rows, cols) {
        Ok((master, child, reader, writer, _stderr, pid)) => {
            spawn_writer_thread(writer, input_rx, id)?;
            thread::Builder::new()
                .name(format!("terminal-reader-{id}"))
                .spawn(move || pump_reader(reader, output_tx, id))
                .map_err(|e| format!("启动终端读线程失败: {e}"))?;
            Ok(TerminalSession {
                pid,
                rows,
                cols,
                master: Some(master),
                helper_input: None,
                child,
                input_tx,
                output_rx,
                output_buffer: OutputBuffer::new(),
                eof: false,
                exited_at: None,
                exit_code: None,
                pending_replay: None,
            })
        }
        Err(pty_err) => {
            log::warn!("打开伪终端失败，回退为管道终端: {pty_err}");
            let (child, pipes) = spawn_piped_shell()?;
            let ShellPipes {
                reader,
                writer,
                stderr,
                pid,
            } = pipes;
            spawn_writer_thread(writer, input_rx, id)?;
            let reader_tx = output_tx.clone();
            thread::Builder::new()
                .name(format!("terminal-reader-{id}"))
                .spawn(move || pump_reader(reader, reader_tx, id))
                .map_err(|e| format!("启动终端读线程失败: {e}"))?;
            if let Some(stderr) = stderr {
                thread::Builder::new()
                    .name(format!("terminal-stderr-{id}"))
                    .spawn(move || pump_reader(stderr, output_tx, id))
                    .map_err(|e| format!("启动终端错误流线程失败: {e}"))?;
            }
            Ok(TerminalSession {
                pid,
                rows,
                cols,
                master: None,
                helper_input: None,
                child,
                input_tx,
                output_rx,
                output_buffer: OutputBuffer::new(),
                eof: false,
                exited_at: None,
                exit_code: None,
                pending_replay: None,
            })
        }
    }
}

type PtyShell = (
    Box<dyn portable_pty::MasterPty + Send>,
    TerminalChild,
    Box<dyn Read + Send>,
    Box<dyn Write + Send>,
    Option<Box<dyn Read + Send>>,
    u32,
);

fn spawn_pty_shell(rows: u16, cols: u16) -> Result<PtyShell, String> {
    let pty_system = portable_pty::native_pty_system();
    let pty_pair = pty_system
        .openpty(portable_pty::PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("打开伪终端失败: {e}"))?;

    let shell = get_default_shell();
    let mut cmd = portable_pty::CommandBuilder::new(&shell);
    #[cfg(windows)]
    configure_utf8_shell_command(&shell, &mut cmd);

    let child = pty_pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("启动终端 shell 失败: {e}"))?;
    let pid = child.process_id().unwrap_or(0);

    let writer = pty_pair
        .master
        .take_writer()
        .map_err(|e| format!("获取终端写入端失败: {e}"))?;
    let reader = pty_pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("获取终端读取端失败: {e}"))?;

    Ok((
        pty_pair.master,
        TerminalChild::Pty(child),
        reader,
        writer,
        None,
        pid,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 输出缓存按行追加并限制大小() {
        let mut buffer = OutputBuffer::new();
        buffer.append(b"hello\nwor");
        buffer.append(b"ld\n");
        let recent = buffer.get_recent(1024);
        assert_eq!(recent, b"hello\nworld\n");
        assert!(!buffer.last_line_incomplete);

        // 单行超过上限时只保留尾部
        let mut huge = OutputBuffer::new();
        let data = vec![b'x'; MAX_OUTPUT_BUFFER_SIZE + 4096];
        huge.append(&data);
        assert!(huge.total_size <= MAX_OUTPUT_BUFFER_SIZE);
        assert!(huge.get_recent(1024).len() <= 1024);
    }

    #[test]
    fn utf8累加器不拆开多字节字符() {
        let mut acc = Utf8ChunkAccumulator::default();
        // "中" 的 UTF-8 编码为 E4 B8 AD，拆成 2+1 两块
        assert_eq!(acc.push_chunk(vec![0xE4, 0xB8]), None);
        assert_eq!(acc.push_chunk(vec![0xAD]), Some(vec![0xE4, 0xB8, 0xAD]));
        // 非法序列按原样透传，不无限滞留
        assert_eq!(acc.push_chunk(vec![0xFF, 0xFE]), Some(vec![0xFF, 0xFE]));
    }

    #[test]
    fn 查找utf8切分点() {
        assert_eq!(find_utf8_split_point(b"abc"), 3);
        assert_eq!(find_utf8_split_point(&[0xE4, 0xB8]), 0);
        assert_eq!(find_utf8_split_point(&[b'a', 0xE4, 0xB8]), 1);
        assert_eq!(find_utf8_split_point(&[b'a', 0xE4, 0xB8, 0xAD]), 4);
    }

    #[test]
    fn 不存在的终端返回错误响应() {
        let mut manager = TerminalManager::new("svc-test");
        let resp =
            manager.handle_action(TerminalActionMsg::Close(CloseTerminal { terminal_id: 99 }));
        assert!(matches!(resp, Some(TerminalResponseMsg::Error(_))));
        let resp = manager.handle_action(TerminalActionMsg::Data(TerminalData {
            terminal_id: 99,
            data: b"ls\r".to_vec(),
            compressed: false,
        }));
        assert!(matches!(resp, Some(TerminalResponseMsg::Error(_))));
        manager.shutdown_all();
        assert_eq!(manager.session_count(), 0);
    }

    #[test]
    fn 打开真实shell并回显命令输出() {
        let _guard = REAL_SHELL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut manager = TerminalManager::new("svc-test");
        let resp = manager.handle_action(TerminalActionMsg::Open(OpenTerminal {
            terminal_id: 0,
            rows: 24,
            cols: 80,
        }));
        let opened = match resp {
            Some(TerminalResponseMsg::Opened(o)) => o,
            other => panic!("预期 Opened，实际: {other:?}"),
        };
        assert!(opened.success);
        let id = opened.terminal_id;
        assert!(opened.pid > 0);
        assert_eq!(manager.session_count(), 1);

        // 先等待 shell 产生首批输出（提示符/横幅）再写入命令，
        // 避免并行跑测试时固定等待 300ms 不够导致输入被丢弃。
        let mut collected = Vec::new();
        let ready_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < ready_deadline {
            for resp in manager.poll_outputs() {
                if let TerminalResponseMsg::Data(data) = resp {
                    let raw = if data.compressed {
                        decompress_terminal_data(&data.data).unwrap()
                    } else {
                        data.data
                    };
                    collected.extend_from_slice(&raw);
                }
            }
            if !collected.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let marker = "RESTDESK_TERM_OK_9527";
        let cmd = format!("echo {marker}\r\n");
        let resp = manager.handle_action(TerminalActionMsg::Data(TerminalData {
            terminal_id: id,
            data: cmd.into_bytes(),
            compressed: false,
        }));
        assert!(resp.is_none(), "输入不应立即返回错误: {resp:?}");

        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            for resp in manager.poll_outputs() {
                if let TerminalResponseMsg::Data(data) = resp {
                    let raw = if data.compressed {
                        decompress_terminal_data(&data.data).unwrap()
                    } else {
                        data.data
                    };
                    collected.extend_from_slice(&raw);
                }
            }
            if String::from_utf8_lossy(&collected).contains(marker) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let text = String::from_utf8_lossy(&collected);
        assert!(
            text.contains(marker),
            "终端输出中未找到回显标记，已收到: {text:?}"
        );

        // 调整尺寸与关闭
        let resp = manager.handle_action(TerminalActionMsg::Resize(ResizeTerminal {
            terminal_id: id,
            rows: 30,
            cols: 100,
        }));
        assert!(resp.is_none());
        let resp =
            manager.handle_action(TerminalActionMsg::Close(CloseTerminal { terminal_id: id }));
        assert!(matches!(resp, Some(TerminalResponseMsg::Closed(_))));
        assert_eq!(manager.session_count(), 0);
    }

    #[test]
    fn 持久终端重连恢复会话并重放最近输出() {
        let _guard = REAL_SHELL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut manager = TerminalManager::new("ts_persist_test");
        manager.set_persistent(true);
        let opened = match manager.handle_action(TerminalActionMsg::Open(OpenTerminal {
            terminal_id: 0,
            rows: 24,
            cols: 80,
        })) {
            Some(TerminalResponseMsg::Opened(o)) => o,
            other => panic!("预期 Opened，实际: {other:?}"),
        };
        assert!(opened.success);
        assert_eq!(opened.service_id, "ts_persist_test");
        let id = opened.terminal_id;
        let pid = opened.pid;

        thread::sleep(Duration::from_millis(300));
        let marker = "RESTDESK_TERM_PERSIST_7319";
        manager.handle_action(TerminalActionMsg::Data(TerminalData {
            terminal_id: id,
            data: format!("echo {marker}\r\n").into_bytes(),
            compressed: false,
        }));
        let mut collected = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            for resp in manager.poll_outputs() {
                if let TerminalResponseMsg::Data(data) = resp {
                    let raw = if data.compressed {
                        decompress_terminal_data(&data.data).unwrap()
                    } else {
                        data.data
                    };
                    collected.extend_from_slice(&raw);
                }
            }
            if String::from_utf8_lossy(&collected).contains(marker) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            String::from_utf8_lossy(&collected).contains(marker),
            "首次连接应收到命令回显"
        );

        // 模拟断开后以同一持久服务重新连接：open(0) 恢复原终端并重放缓存输出
        manager.mark_needs_session_sync();
        let reopened = match manager.handle_action(TerminalActionMsg::Open(OpenTerminal {
            terminal_id: 0,
            rows: 30,
            cols: 100,
        })) {
            Some(TerminalResponseMsg::Opened(o)) => o,
            other => panic!("预期重连 Opened，实际: {other:?}"),
        };
        assert!(reopened.success);
        assert_eq!(reopened.terminal_id, id, "应恢复原终端编号");
        assert_eq!(reopened.pid, pid, "应恢复同一 shell 进程");
        assert_eq!(reopened.service_id, "ts_persist_test");
        assert!(reopened.replay_terminal_output, "应重放断线前缓存输出");

        let mut replay = Vec::new();
        for resp in manager.poll_outputs() {
            if let TerminalResponseMsg::Data(data) = resp {
                let raw = if data.compressed {
                    decompress_terminal_data(&data.data).unwrap()
                } else {
                    data.data
                };
                replay.extend_from_slice(&raw);
            }
        }
        assert!(
            String::from_utf8_lossy(&replay).contains(marker),
            "重连首包应包含断线前的命令回显"
        );

        // 重连后仍可继续向同一个 shell 发送命令
        let marker2 = "RESTDESK_TERM_PERSIST_AFTER";
        manager.handle_action(TerminalActionMsg::Data(TerminalData {
            terminal_id: id,
            data: format!("echo {marker2}\r\n").into_bytes(),
            compressed: false,
        }));
        let mut after = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            for resp in manager.poll_outputs() {
                if let TerminalResponseMsg::Data(data) = resp {
                    let raw = if data.compressed {
                        decompress_terminal_data(&data.data).unwrap()
                    } else {
                        data.data
                    };
                    after.extend_from_slice(&raw);
                }
            }
            if String::from_utf8_lossy(&after).contains(marker2) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(String::from_utf8_lossy(&after).contains(marker2));
        manager.shutdown_all();
    }

    #[test]
    fn 持久终端重连返回多个会话列表并可逐个恢复() {
        let _guard = REAL_SHELL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut manager = TerminalManager::new("ts_multi_test");
        manager.set_persistent(true);
        let open = |manager: &mut TerminalManager, id: i32| match manager.handle_action(
            TerminalActionMsg::Open(OpenTerminal {
                terminal_id: id,
                rows: 24,
                cols: 80,
            }),
        ) {
            Some(TerminalResponseMsg::Opened(o)) => o,
            other => panic!("预期 Opened，实际: {other:?}"),
        };
        let first = open(&mut manager, 0);
        assert!(first.success);
        let second = open(&mut manager, 0);
        assert!(second.success);
        assert_ne!(first.terminal_id, second.terminal_id);
        assert_eq!(manager.session_count(), 2);

        // 断线重连首次 open(0) 恢复一个终端并通过 persistent_sessions 告知其余会话编号
        manager.mark_needs_session_sync();
        let reopened = open(&mut manager, 0);
        assert_eq!(reopened.terminal_id, first.terminal_id);
        assert_eq!(reopened.persistent_sessions, vec![second.terminal_id]);

        // 客户端按列表逐个发送原编号打开，恢复同一 shell 且不再返回额外列表
        let restored = open(&mut manager, second.terminal_id);
        assert!(restored.success);
        assert_eq!(restored.terminal_id, second.terminal_id);
        assert_eq!(restored.pid, second.pid);
        assert!(restored.persistent_sessions.is_empty());
        assert_eq!(manager.session_count(), 2);
        manager.shutdown_all();
    }
}
