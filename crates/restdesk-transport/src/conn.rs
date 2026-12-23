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

use restdesk_protocol::frame::{FrameKind, MAX_FRAME_LEN};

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
    let mut payload = vec![0u8; total - 1];
    if total > 1 {
        reader.read_exact(&mut payload)?;
    }
    Ok((kind, payload))
}

/// 向任意可写流写入一帧，并立即刷新。
pub fn write_frame_to<W: Write>(writer: &mut W, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    let total = payload.len() + 1;
    if total > MAX_FRAME_LEN {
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
pub struct Conn {
    stream: TcpStream,
}

impl Conn {
    /// 用已建立的 TCP 流创建连接封装。
    pub fn new(stream: TcpStream) -> io::Result<Self> {
        // 关闭 Nagle 算法，降低键鼠事件与小控制消息的延迟
        let _ = stream.set_nodelay(true);
        Ok(Self { stream })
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
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
        })
    }

    /// 阻塞读取一帧。
    pub fn read_frame(&mut self) -> io::Result<(FrameKind, Vec<u8>)> {
        read_frame_from(&mut self.stream)
    }

    /// 阻塞写入一帧并刷新。
    pub fn write_frame(&mut self, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
        write_frame_to(&mut self.stream, kind, payload)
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
}