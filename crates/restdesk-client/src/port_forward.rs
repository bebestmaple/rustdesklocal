//! 端口转发主控端：会话复用 TCP 隧道，把本机监听端口的数据转发到被控端可达的目标地址。
//!
//! 参照 RustDesk 的本地端口转发：主控端请求被控端连接目标服务，随后双方通过
//! [`FrameKind::PortForwardData`] 双向转发字节流。

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use restdesk_protocol::frame::FrameKind;
use restdesk_protocol::message::{
    MAX_PORT_FORWARD_CHUNK, PortForwardClose, PortForwardOpen, PortForwardResult,
    decode_port_forward_data, encode_json, encode_port_forward_data,
};
use restdesk_transport::Conn;

/// 等待被控端建立目标连接的超时时间。
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// 可克隆的端口转发客户端：与所属会话共享连接和编号表，可移入后台线程使用。
#[derive(Clone)]
pub struct PortForwardClient {
    writer: Arc<Mutex<Conn>>,
    waiters: Arc<Mutex<HashMap<u32, Sender<PortForwardResult>>>>,
    streams: Arc<Mutex<HashMap<u32, Sender<Vec<u8>>>>>,
    next_id: Arc<AtomicU32>,
}

impl PortForwardClient {
    /// 由会话内部构造（共享写端、等待表与数据通道表）。
    pub(crate) fn new(
        writer: Arc<Mutex<Conn>>,
        waiters: Arc<Mutex<HashMap<u32, Sender<PortForwardResult>>>>,
        streams: Arc<Mutex<HashMap<u32, Sender<Vec<u8>>>>>,
        next_id: Arc<AtomicU32>,
    ) -> Self {
        Self {
            writer,
            waiters,
            streams,
            next_id,
        }
    }

    /// 请求被控端连接 `target`（`主机:端口`），成功返回转发编号和接收远端数据的通道。
    pub fn open(&self, target: &str) -> Result<(u32, Receiver<Vec<u8>>), String> {
        let target = target.trim();
        if target.is_empty()
            || target.len() > 255
            || target.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("端口转发目标地址无效".to_string());
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (wait_tx, wait_rx) = mpsc::channel();
        let (data_tx, data_rx) = mpsc::channel();
        lock(&self.waiters).insert(id, wait_tx);
        lock(&self.streams).insert(id, data_tx);
        let msg = PortForwardOpen {
            id,
            target: target.to_string(),
        };
        let payload = encode_json(&msg).map_err(|e| e.to_string())?;
        if let Err(e) = write_locked(&self.writer, FrameKind::PortForwardOpen, &payload) {
            lock(&self.waiters).remove(&id);
            lock(&self.streams).remove(&id);
            return Err(format!("发送端口转发请求失败：{e}"));
        }
        match wait_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(result) if result.ok => Ok((id, data_rx)),
            Ok(result) => {
                lock(&self.streams).remove(&id);
                Err(result
                    .error
                    .unwrap_or_else(|| "被控端拒绝了端口转发".to_string()))
            }
            Err(_) => {
                lock(&self.waiters).remove(&id);
                lock(&self.streams).remove(&id);
                Err("等待被控端建立端口转发超时".to_string())
            }
        }
    }

    /// 向指定转发连接发送数据（自动按协议上限分块）。
    pub fn send(&self, id: u32, data: &[u8]) -> Result<(), String> {
        for chunk in data.chunks(MAX_PORT_FORWARD_CHUNK) {
            let payload = encode_port_forward_data(id, chunk);
            write_locked(&self.writer, FrameKind::PortForwardData, &payload)
                .map_err(|e| format!("发送端口转发数据失败：{e}"))?;
        }
        Ok(())
    }

    /// 关闭指定转发连接（幂等）。
    pub fn close(&self, id: u32) {
        lock(&self.streams).remove(&id);
        if let Ok(payload) = encode_json(&PortForwardClose { id }) {
            let _ = write_locked(&self.writer, FrameKind::PortForwardClose, &payload);
        }
    }
}

/// 读线程收到建立结果后交给等待中的 `open` 调用。
pub(crate) fn dispatch_result(
    waiters: &Mutex<HashMap<u32, Sender<PortForwardResult>>>,
    msg: PortForwardResult,
) {
    if let Some(tx) = lock(waiters).remove(&msg.id) {
        let _ = tx.send(msg);
    }
}

/// 读线程收到转发数据后投递给对应连接的数据通道。
pub(crate) fn dispatch_data(streams: &Mutex<HashMap<u32, Sender<Vec<u8>>>>, payload: &[u8]) {
    if let Some((id, data)) = decode_port_forward_data(payload) {
        let tx = lock(streams).get(&id).cloned();
        if let Some(tx) = tx {
            if tx.send(data.to_vec()).is_err() {
                lock(streams).remove(&id);
            }
        }
    }
}

/// 读线程收到关闭通知后移除数据通道，使接收端感知连接结束。
pub(crate) fn dispatch_close(
    streams: &Mutex<HashMap<u32, Sender<Vec<u8>>>>,
    msg: PortForwardClose,
) {
    lock(streams).remove(&msg.id);
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn write_locked(writer: &Mutex<Conn>, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    lock(writer).write_frame(kind, payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn 建立结果与数据按编号分发() {
        let waiters: Mutex<HashMap<u32, Sender<PortForwardResult>>> = Mutex::new(HashMap::new());
        let (tx, rx) = mpsc::channel();
        lock(&waiters).insert(3, tx);
        dispatch_result(
            &waiters,
            PortForwardResult {
                id: 3,
                ok: true,
                error: None,
            },
        );
        assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap().ok);
        assert!(lock(&waiters).is_empty());

        let streams: Mutex<HashMap<u32, Sender<Vec<u8>>>> = Mutex::new(HashMap::new());
        let (dtx, drx) = mpsc::channel();
        lock(&streams).insert(5, dtx);
        let payload = encode_port_forward_data(5, b"ping");
        dispatch_data(&streams, &payload);
        assert_eq!(drx.recv_timeout(Duration::from_secs(1)).unwrap(), b"ping");
        // 非法负载与未知编号被忽略
        dispatch_data(&streams, &[0, 0]);
        dispatch_data(&streams, &encode_port_forward_data(9, b"x"));
        dispatch_close(&streams, PortForwardClose { id: 5 });
        assert!(lock(&streams).is_empty());
        assert!(drx.recv_timeout(Duration::from_millis(50)).is_err());
    }
}
