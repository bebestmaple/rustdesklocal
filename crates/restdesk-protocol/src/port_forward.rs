//! 端口转发多路复用的窗口流控（参照 RustDesk `src/port_forward_mux.rs`）。
//!
//! - `RecvWindow`：接收侧记账，控制对端还能发送多少数据；本地 socket 消费到阈值后
//!   通过 `window_update` 归还额度，避免累计计数长期运行溢出。
//! - `SendCredit`：发送侧额度，额度不足时阻塞等待对端 `window_update`，通道关闭时
//!   唤醒全部等待线程。
//!
//! 常量与 RustDesk 保持一致，线上窗口值与最小帧记账规则必须固定。

use std::sync::{Condvar, Mutex, MutexGuard};

/// 在收到 `opened` 前主控端最多可发送的在途字节数（固定线上值）。
pub const INITIAL_WINDOW: u32 = 64 * 1024;
/// 一帧数据至少按该值记账，防止 1 字节帧放大队列占用。
pub const MIN_FRAME_CHARGE: u32 = 64;
/// 通道接收窗口。
pub const CHANNEL_WINDOW: u32 = 256 * 1024;
/// 单个数据帧的最大负载字节数。
pub const MAX_FRAME: usize = 64 * 1024;
/// 一次窗口更新归还额度的阈值。
pub const UPDATE_THRESHOLD: u32 = CHANNEL_WINDOW / 2;
/// 单条隧道最多同时保持的通道数。
pub const MAX_CHANNELS: usize = 256;
/// 发送侧信用上限，对端通告的窗口再大也不会超过它。
pub const MAX_SEND_CREDIT: u32 = CHANNEL_WINDOW;
/// 单条端口转发帧（含帧头、protobuf 包装与加密认证开销）的最大长度。
/// 参照 RustDesk `MAX_PACKET`：一帧 `MAX_FRAME` 数据与封装绰绰有余，
/// 避免对端用超大帧头迫使提前分配大块内存。
pub const MAX_PACKET: usize = 2 * MAX_FRAME;

/// 对端通告的窗口至少按初始窗口计算。
pub fn effective_window(advertised: u32) -> u32 {
    advertised.max(INITIAL_WINDOW)
}

/// 一帧数据按长度记账的最小值规则。
pub fn charge(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX).max(MIN_FRAME_CHARGE)
}

/// 规范化端口转发目标（参照 RustDesk `normalize_port_forward_target`）：
/// 空主机默认 `localhost`；旧式 RDP 元目标 `RDP:0` 规范为 `localhost:3389`；
/// 其余端口必须为 1-65535；返回 `(主机, 端口, 主机:端口)`。
pub fn normalize_target(host: &str, port: u32) -> Result<(String, u32, String), String> {
    let host = host.trim();
    if host.eq_ignore_ascii_case("RDP") && port == 0 {
        return Ok(("localhost".to_string(), 3389, "localhost:3389".to_string()));
    }
    let host = if host.is_empty() { "localhost" } else { host };
    if host.len() > 255
        || host.chars().any(|c| c.is_whitespace() || c.is_control())
        || host.contains('/')
    {
        return Err("端口转发目标主机无效".to_string());
    }
    if port == 0 || port > 65_535 {
        return Err("端口转发目标端口必须是 1-65535".to_string());
    }
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty() {
        return Err("端口转发目标主机不能为空".to_string());
    }
    let target = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    Ok((host.to_string(), port, target))
}

/// 解析 `主机:端口`（允许 `[IPv6]:端口`），返回去括号后的主机与端口。
///
/// 与 [`normalize_target`] 使用同一套校验规则；用于主机需要接受用户输入的登录目标、
/// 本地映射配置与多路复用 `open` 请求。
pub fn parse_target(target: &str) -> Result<(String, u16), String> {
    let target = target.trim();
    if target.is_empty()
        || target.len() > 255
        || target.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("端口转发目标地址无效（格式：主机:端口）".to_string());
    }
    let (host, port_text) = target
        .rsplit_once(':')
        .ok_or_else(|| "端口转发目标地址无效（格式：主机:端口）".to_string())?;
    if host.trim().is_empty() {
        return Err("端口转发目标主机不能为空".to_string());
    }
    // 空主机在字符串形式（":80"）里不合法；这里保留与 `normalize_target` 一致的
    // 主机校验（去 IPv6 方括号、拒绝空白/控制字符/斜杠）
    let port = port_text
        .parse::<u32>()
        .map_err(|_| "端口转发目标端口必须是 1-65535".to_string())?;
    let (host, port, _) = normalize_target(host, port)?;
    let port = u16::try_from(port).map_err(|_| "端口转发目标端口必须是 1-65535".to_string())?;
    Ok((host, port))
}

/// 接收窗口状态：剩余额度与自上次 `window_update` 以来本地消费的额度。
#[derive(Debug)]
pub struct RecvWindow {
    remaining: u32,
    drained_since_update: u32,
}

impl RecvWindow {
    pub fn new(granted: u32) -> Self {
        Self {
            remaining: effective_window(granted),
            drained_since_update: 0,
        }
    }

    /// 接收一帧；额度不足返回 `false`（协议违规）。
    pub fn accept(&mut self, len: usize) -> bool {
        match self.remaining.checked_sub(charge(len)) {
            Some(left) => {
                self.remaining = left;
                true
            }
            None => false,
        }
    }

    /// 扩大接收窗口但不发通知（额度随 `opened` 一起通告）。
    pub fn grant(&mut self, n: u32) {
        self.remaining = self.remaining.saturating_add(n);
    }

    /// 本地消费 `len` 字节后调用；达到阈值时返回需要发送的 `window_update` 增量。
    pub fn drained(&mut self, n: usize) -> Option<u32> {
        self.drained_since_update = self.drained_since_update.saturating_add(charge(n));
        if self.drained_since_update < UPDATE_THRESHOLD {
            return None;
        }
        let add = self.drained_since_update;
        self.drained_since_update = 0;
        self.remaining = self.remaining.saturating_add(add);
        Some(add)
    }
}

struct SendCreditState {
    credit: u32,
    closed: bool,
}

/// 发送侧信用，等价于 RustDesk `SendCredit` 的阻塞版本。
pub struct SendCredit {
    state: Mutex<SendCreditState>,
    ready: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl SendCredit {
    pub fn new(initial: u32) -> Self {
        Self {
            state: Mutex::new(SendCreditState {
                credit: initial.min(MAX_SEND_CREDIT),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// 取走至多 `max` 字节对应的额度；额度不足时阻塞，通道关闭后返回 `None`。
    pub fn take(&self, max: usize) -> Option<usize> {
        debug_assert!(max >= MIN_FRAME_CHARGE as usize);
        let mut state = lock(&self.state);
        loop {
            if state.closed {
                return None;
            }
            if state.credit >= MIN_FRAME_CHARGE {
                let n = (state.credit as usize).min(max);
                state.credit -= n as u32;
                return Some(n);
            }
            state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// 等待取得恰好 `cost` 字节的额度；通道关闭后返回 `false`。
    ///
    /// 调用方已持有待发送的数据块时使用，行为等价于 RustDesk 先按块取额度再发送。
    pub fn wait_charge(&self, cost: u32) -> bool {
        let mut state = lock(&self.state);
        loop {
            if state.closed {
                return false;
            }
            if state.credit >= cost {
                state.credit -= cost;
                return true;
            }
            state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// 归还或增加额度，上限为 `MAX_SEND_CREDIT`。
    pub fn add(&self, n: u32) {
        let mut state = lock(&self.state);
        if !state.closed {
            state.credit = state.credit.saturating_add(n).min(MAX_SEND_CREDIT);
        }
        self.ready.notify_all();
    }

    /// 通道关闭后唤醒所有等待者。
    pub fn close(&self) {
        lock(&self.state).closed = true;
        self.ready.notify_all();
    }

    /// `opened` 到达后用对端窗口重设初始信用（重复调用不会重复增加）。
    pub fn raise_initial(&self, total: u32) {
        let extra = effective_window(total).saturating_sub(INITIAL_WINDOW);
        if extra > 0 {
            self.add(extra);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    #[test]
    fn 记账值与窗口阈值符合约定() {
        assert_eq!(INITIAL_WINDOW, 64 * 1024);
        assert_eq!(MIN_FRAME_CHARGE, 64);
        assert_eq!(CHANNEL_WINDOW, 256 * 1024);
        assert_eq!(UPDATE_THRESHOLD, 128 * 1024);
        assert_eq!(charge(0), 64);
        assert_eq!(charge(100), 100);
        assert_eq!(effective_window(0), INITIAL_WINDOW);
        assert_eq!(effective_window(512 * 1024), 512 * 1024);
    }

    #[test]
    fn 接收窗口拒绝超额并累计到阈值后归还() {
        let mut window = RecvWindow::new(INITIAL_WINDOW);
        assert!(window.accept(60 * 1024));
        // 剩余 4 KiB，再接收 64 KiB 超过窗口
        assert!(!window.accept(64 * 1024));

        let mut window = RecvWindow::new(INITIAL_WINDOW);
        assert!(window.accept(64 * 1024));
        assert_eq!(window.drained(60 * 1024), None);
        // 60KiB + 60KiB 仍未达到一半窗口（128KiB），不会提前发更新
        assert_eq!(window.drained(60 * 1024), None);
        assert_eq!(window.drained(8 * 1024), Some(128 * 1024));
        assert!(window.accept(120 * 1024));
    }

    #[test]
    fn 发送信用阻塞等待窗口更新并在关闭时唤醒() {
        let credit = Arc::new(SendCredit::new(INITIAL_WINDOW));
        assert_eq!(credit.take(MAX_FRAME), Some(MAX_FRAME));
        // 剩余 0，下一次取额度必须等待
        let (tx, rx) = mpsc::channel();
        let waiter = Arc::clone(&credit);
        std::thread::spawn(move || {
            let v = waiter.take(MAX_FRAME);
            let _ = tx.send(v);
        });
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        credit.add(1024);
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), Some(1024));

        let credit = Arc::new(SendCredit::new(INITIAL_WINDOW));
        assert_eq!(credit.take(MAX_FRAME), Some(MAX_FRAME));
        let (tx, rx) = mpsc::channel();
        let waiter = Arc::clone(&credit);
        std::thread::spawn(move || {
            let _ = tx.send(waiter.take(MAX_FRAME));
        });
        credit.close();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), None);
    }

    #[test]
    fn opened后按对端窗口重设初始信用且不重复增加() {
        let credit = SendCredit::new(INITIAL_WINDOW);
        credit.raise_initial(CHANNEL_WINDOW);
        assert_eq!(credit.take(MAX_FRAME), Some(MAX_FRAME));
        assert_eq!(credit.take(MAX_FRAME), Some(MAX_FRAME));
        assert_eq!(credit.take(MAX_FRAME), Some(MAX_FRAME));
        assert_eq!(credit.take(MAX_FRAME), Some(MAX_FRAME));
        // 已达 CHANNEL_WINDOW，再取必须等待，说明没有无上限叠加
        let (tx, rx) = mpsc::channel();
        let waiter = Arc::new(credit);
        let cloned = Arc::clone(&waiter);
        std::thread::spawn(move || {
            let _ = tx.send(cloned.take(MAX_FRAME));
        });
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        waiter.close();
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)).unwrap(), None);
    }
}
