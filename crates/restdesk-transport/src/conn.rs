//! TCP 分帧连接封装。
//!
//! 与 `restdesk-protocol::frame` 中的线上格式保持一致：
//! `[u32 大端 长度(=1+负载长度)][u8 帧类型][负载]`。
//!
//! 这里基于阻塞 IO（`Read`/`Write`）实现，使用标准库线程模型即可支撑
//! “一帧视频 + 若干输入事件”的局域网远程桌面场景，无需引入异步运行时。

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::Duration;

use restdesk_protocol::clipboard::{ClipboardTransfer, encode_clipboard_transfer};
use restdesk_protocol::frame::{FrameKind, MAX_FRAME_LEN};
use restdesk_protocol::port_forward::MAX_PACKET as MAX_PORT_FORWARD_PACKET;

use crate::cipher::FrameCipher;

/// 从任意可读流中读取一帧（阻塞直到读完或出错）。
///
/// 返回 `io::ErrorKind::UnexpectedEof` 表示对端已正常关闭连接。
pub fn read_frame_from<R: Read>(reader: &mut R) -> io::Result<(FrameKind, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let total = u32::from_be_bytes(len_buf) as usize;
    if total == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "帧长度为 0"));
    }
    if total > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("帧长度超出上限: {total}"),
        ));
    }
    let mut kind_buf = [0u8; 1];
    reader.read_exact(&mut kind_buf)?;
    let kind = FrameKind::from_u8(kind_buf[0]).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("未知的帧类型: {}", kind_buf[0]),
        )
    })?;
    // 参照 RustDesk：端口转发通道帧远小于普通媒体帧，必须在分配负载前收紧上限
    if kind == FrameKind::PortForwardChannel && total > MAX_PORT_FORWARD_PACKET {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("端口转发帧长度超出上限: {total}"),
        ));
    }
    let mut payload = vec![0u8; total - 1];
    if total > 1 {
        reader.read_exact(&mut payload)?;
    }
    Ok((kind, payload))
}

/// 向任意可写流写入一帧，并立即刷新。
pub fn write_frame_to<W: Write>(writer: &mut W, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    let total = payload.len() + 1;
    let limit = if kind == FrameKind::PortForwardChannel {
        MAX_PORT_FORWARD_PACKET
    } else {
        MAX_FRAME_LEN
    };
    if total > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("待发送帧长度超出上限: {total}"),
        ));
    }
    writer.write_all(&(total as u32).to_be_bytes())?;
    writer.write_all(&[kind.as_u8()])?;
    writer.write_all(payload)?;
    writer.flush()
}

/// 一条已建立的分帧 TCP 连接。
///
/// `TcpStream` 支持 `try_clone`，可以通过 [`Conn::try_clone`] 得到独立的读写句柄，
/// 从而在一个线程阻塞读、另一个线程阻塞写。实际使用时写端常配合 `Arc<Mutex<Conn>>`。
///
/// 握手完成并协商启用加密后，可分别通过 [`Conn::set_send_cipher`] 与
/// [`Conn::set_recv_cipher`] 为写方向/读方向启用帧级 AEAD 加密；读写的计数器彼此独立。
pub struct Conn {
    stream: TcpStream,
    send_cipher: Option<FrameCipher>,
    recv_cipher: Option<FrameCipher>,
}

impl Conn {
    /// 用已建立的 TCP 流创建连接封装。
    pub fn new(stream: TcpStream) -> io::Result<Self> {
        // 关闭 Nagle 算法，降低键鼠事件与小控制消息的延迟
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream,
            send_cipher: None,
            recv_cipher: None,
        })
    }

    /// 为写方向启用帧级加密（发送计数器从 0 开始）。
    pub fn set_send_cipher(&mut self, key: &[u8; 32]) {
        self.send_cipher = Some(FrameCipher::new(key));
    }

    /// 为读方向启用帧级加密（接收计数器从 0 开始）。
    pub fn set_recv_cipher(&mut self, key: &[u8; 32]) {
        self.recv_cipher = Some(FrameCipher::new(key));
    }

    /// 写方向是否已启用加密。
    pub fn is_send_encrypted(&self) -> bool {
        self.send_cipher.is_some()
    }

    /// 读方向是否已启用加密。
    pub fn is_recv_encrypted(&self) -> bool {
        self.recv_cipher.is_some()
    }

    /// 主动连接到远端并封装。
    pub fn connect(addr: SocketAddr, timeout: Option<Duration>) -> io::Result<Self> {
        let stream = match timeout {
            Some(t) => TcpStream::connect_timeout(&addr, t)?,
            None => TcpStream::connect(addr)?,
        };
        Self::new(stream)
    }

    /// 克隆出一个指向同一底层连接的句柄（用于读写分离）。
    ///
    /// 加密状态不会复制：克隆后用 [`Conn::set_send_cipher`] / [`Conn::set_recv_cipher`]
    /// 按方向单独配置（或直接对克隆前的连接配置后再克隆的旧用法仅适用于明文）。
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            send_cipher: None,
            recv_cipher: None,
        })
    }

    /// 阻塞读取一帧（已启用接收加密时自动解密并校验）。
    pub fn read_frame(&mut self) -> io::Result<(FrameKind, Vec<u8>)> {
        let (kind, payload) = read_frame_from(&mut self.stream)?;
        match self.recv_cipher.as_mut() {
            Some(cipher) => {
                let plain = cipher.open(kind, &payload)?;
                Ok((kind, plain))
            }
            None => Ok((kind, payload)),
        }
    }

    /// 阻塞写入一帧并刷新（已启用发送加密时先加密）。
    pub fn write_frame(&mut self, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
        match self.send_cipher.as_mut() {
            Some(cipher) => {
                let sealed = cipher.seal(kind, payload)?;
                write_frame_to(&mut self.stream, kind, &sealed)
            }
            None => write_frame_to(&mut self.stream, kind, payload),
        }
    }

    /// 设置读超时（`None` 表示永久阻塞）。
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(timeout)
    }

    /// 设置写超时（`None` 表示永久阻塞）。
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.stream.set_write_timeout(timeout)
    }

    /// 对端地址。
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.stream.peer_addr()
    }

    /// 本端地址。
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.stream.local_addr()
    }

    /// 关闭底层套接字的读写方向。
    pub fn shutdown(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

impl std::fmt::Debug for Conn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Conn")
            .field("peer", &self.stream.peer_addr().ok())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn 内存读写帧往返() {
        let mut buf: Vec<u8> = Vec::new();
        write_frame_to(&mut buf, FrameKind::Challenge, b"{\"protocol\":1}").unwrap();
        write_frame_to(&mut buf, FrameKind::VideoFrame, &[0u8; 1024]).unwrap();
        write_frame_to(&mut buf, FrameKind::Bye, b"").unwrap();

        let mut cur = Cursor::new(buf);
        let (k, p) = read_frame_from(&mut cur).unwrap();
        assert_eq!(k, FrameKind::Challenge);
        assert_eq!(p, b"{\"protocol\":1}");
        let (k, p) = read_frame_from(&mut cur).unwrap();
        assert_eq!(k, FrameKind::VideoFrame);
        assert_eq!(p.len(), 1024);
        let (k, p) = read_frame_from(&mut cur).unwrap();
        assert_eq!(k, FrameKind::Bye);
        assert!(p.is_empty());
        // 读完后再读应得到 UnexpectedEof
        let err = read_frame_from(&mut cur).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn 拒绝超长帧声明() {
        let mut data = Vec::new();
        data.extend_from_slice(&((MAX_FRAME_LEN + 1) as u32).to_be_bytes());
        data.push(FrameKind::Ping.as_u8());
        let mut cur = Cursor::new(data);
        let err = read_frame_from(&mut cur).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("超出上限"));
    }

    #[test]
    fn 拒绝超长端口转发帧声明() {
        let mut data = Vec::new();
        data.extend_from_slice(&((MAX_PORT_FORWARD_PACKET + 1) as u32).to_be_bytes());
        data.push(FrameKind::PortForwardChannel.as_u8());
        // 不追加负载：上限检查必须在分配并读取负载前完成
        let mut cur = Cursor::new(data);
        let err = read_frame_from(&mut cur).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("端口转发帧长度超出上限"));

        let mut sink = Vec::new();
        let huge = vec![0u8; MAX_PORT_FORWARD_PACKET];
        let err = write_frame_to(&mut sink, FrameKind::PortForwardChannel, &huge).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn 拒绝零长度帧() {
        let mut cur = Cursor::new(0u32.to_be_bytes().to_vec());
        let err = read_frame_from(&mut cur).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn 拒绝未知帧类型() {
        let mut data = Vec::new();
        data.extend_from_slice(&2u32.to_be_bytes());
        data.push(200);
        data.push(0);
        let mut cur = Cursor::new(data);
        let err = read_frame_from(&mut cur).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("未知的帧类型"));
    }

    #[test]
    fn 写入超长帧被拒绝() {
        let mut sink = Vec::new();
        let huge = vec![0u8; MAX_FRAME_LEN];
        let err = write_frame_to(&mut sink, FrameKind::VideoFrame, &huge).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn tcp_连接双向收发与克隆句柄() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut conn = Conn::new(stream).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (kind, payload) = conn.read_frame().unwrap();
            assert_eq!(kind, FrameKind::Auth);
            assert_eq!(payload, b"hello");
            conn.write_frame(FrameKind::AuthResult, b"world").unwrap();
            // 用克隆句柄再写一帧
            let mut clone = conn.try_clone().unwrap();
            clone.write_frame(FrameKind::Bye, b"").unwrap();
            conn.peer_addr().unwrap();
            conn.local_addr().unwrap();
            conn.shutdown();
        });

        let mut conn = Conn::connect(addr, Some(Duration::from_secs(5))).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        conn.write_frame(FrameKind::Auth, b"hello").unwrap();
        let (kind, payload) = conn.read_frame().unwrap();
        assert_eq!(kind, FrameKind::AuthResult);
        assert_eq!(payload, b"world");
        let (kind, payload) = conn.read_frame().unwrap();
        assert_eq!(kind, FrameKind::Bye);
        assert!(payload.is_empty());
        assert!(format!("{conn:?}").contains("Conn"));
        server.join().unwrap();
    }

    #[test]
    fn 连接不存在的端口返回错误() {
        // 先占一个端口再释放，得到一个大概率无人监听的地址
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let result = Conn::connect(addr, Some(Duration::from_millis(500)));
        assert!(result.is_err());
    }

    #[test]
    fn 加密连接双向收发并拒绝被篡改的帧() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let c2h = [0x11u8; 32];
        let h2c = [0x22u8; 32];
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut conn = Conn::new(stream).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            conn.set_recv_cipher(&c2h);
            // 克隆句柄单独设置写方向密钥
            let mut writer = conn.try_clone().unwrap();
            writer.set_send_cipher(&h2c);
            assert!(writer.is_send_encrypted());
            assert!(conn.is_recv_encrypted());
            let (kind, payload) = conn.read_frame().unwrap();
            assert_eq!(kind, FrameKind::Input);
            assert_eq!(payload, b"hello");
            writer.write_frame(FrameKind::Quality, b"world").unwrap();
            writer.write_frame(FrameKind::Ping, b"again").unwrap();
        });
        let mut conn = Conn::connect(addr, Some(Duration::from_secs(5))).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        conn.set_send_cipher(&c2h);
        let mut reader = conn.try_clone().unwrap();
        reader.set_recv_cipher(&h2c);
        conn.write_frame(FrameKind::Input, b"hello").unwrap();
        let (kind, payload) = reader.read_frame().unwrap();
        assert_eq!(kind, FrameKind::Quality);
        assert_eq!(payload, b"world");
        let (kind, payload) = reader.read_frame().unwrap();
        assert_eq!(kind, FrameKind::Ping);
        assert_eq!(payload, b"again");
        server.join().unwrap();
    }

    #[test]
    fn 加密帧在网络上不可读且篡改后读取失败() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let key = [5u8; 32];
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // 直接抓取原始线上字节，确认不是明文
            let (kind, raw) = read_frame_from(&mut stream).unwrap();
            assert_eq!(kind, FrameKind::Ping);
            assert_ne!(raw, b"secret-text");
            // 改一个字节后回写同样长度的坏帧
            let mut bad = raw.clone();
            bad[0] ^= 0x55;
            write_frame_to(&mut stream, kind, &bad).unwrap();
        });
        let mut conn = Conn::connect(addr, Some(Duration::from_secs(5))).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        conn.set_send_cipher(&key);
        conn.write_frame(FrameKind::Ping, b"secret-text").unwrap();
        let mut reader = conn.try_clone().unwrap();
        reader.set_recv_cipher(&key);
        let err = reader.read_frame().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("解密失败"));
        server.join().unwrap();
    }
}

/// 写入一次 `MultiClipboards` 负载：小负载走单帧，大负载自动拆分为多个 `ClipboardChunk` 帧。
///
/// 调用方需持有对连接的唯一写锁；所有分块在同一个 `&mut Conn` 上连续写出，避免与其他帧交错。
pub fn write_clipboard_payload(conn: &mut Conn, payload: &[u8], id: u32) -> io::Result<()> {
    match encode_clipboard_transfer(payload, id) {
        Ok(ClipboardTransfer::Single(bytes)) => {
            conn.write_frame(FrameKind::MultiClipboards, &bytes)
        }
        Ok(ClipboardTransfer::Chunks(chunks)) => {
            for chunk in chunks {
                conn.write_frame(FrameKind::ClipboardChunk, &chunk)?;
            }
            Ok(())
        }
        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidInput, e)),
    }
}
