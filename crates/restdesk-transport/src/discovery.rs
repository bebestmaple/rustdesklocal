//! 基于 UDP 广播的局域网设备发现。
//!
//! 每个 RustDeskLocal 实例：
//! 1. 绑定发现端口（默认 `21117/udp`），定时（默认 2 秒）向广播地址发送 `announce` 公告；
//! 2. 监听同一端口收到的 `announce`，把其他设备记入 [`DeviceBook`]（按设备码去重）；
//! 3. 收到 `query` 时立即向来源地址单播回复自己的公告，用于主控端快速刷新列表。
//!
//! 设计为“单 socket 收发一体”，同一程序内的任一台机器只需一个实例，不存在端口复用问题。

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use prost::{Message as _, Oneof};

use restdesk_protocol::DEFAULT_DISCOVERY_PORT;

/// 发现报文的魔数，用于过滤无关的 UDP 数据。
pub const DISCOVERY_MAGIC: &str = "RESTDESK-LAN/1";
/// 默认公告周期。
pub const ANNOUNCE_INTERVAL: Duration = Duration::from_secs(2);
/// 超过该时长未收到公告的设备视为离线。
pub const DEVICE_TIMEOUT: Duration = Duration::from_secs(6);
/// UDP 套接字读超时（决定发现线程响应停止信号的及时性）。
const READ_POLL: Duration = Duration::from_millis(50);

/// 发现报文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryPacket {
    /// 设备公告（定时广播 / 查询回复）
    Announce(Announce),
    /// 主控端发出的查询，请求在线设备立即公告
    Query,
}

/// 设备公告内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announce {
    /// 报文魔数，必须等于 [`DISCOVERY_MAGIC`]
    pub magic: String,
    /// 设备码（9 位数字）
    pub device_id: String,
    /// 主机名
    pub hostname: String,
    /// 控制端口（TCP）
    pub port: u16,
    /// 程序版本号
    pub version: String,
    /// 是否已有主控端正在控制
    pub busy: bool,
    /// 是否暂停接受远程控制
    pub paused: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
struct AnnounceWire {
    #[prost(string, tag = "1")]
    magic: String,
    #[prost(string, tag = "2")]
    device_id: String,
    #[prost(string, tag = "3")]
    hostname: String,
    #[prost(uint32, tag = "4")]
    port: u32,
    #[prost(string, tag = "5")]
    version: String,
    #[prost(bool, tag = "6")]
    busy: bool,
    #[prost(bool, tag = "7")]
    paused: bool,
}

#[derive(Clone, PartialEq, prost::Message)]
struct EmptyWire {}

#[derive(Clone, PartialEq, Oneof)]
enum DiscoveryKindWire {
    #[prost(message, tag = "1")]
    Announce(AnnounceWire),
    #[prost(message, tag = "2")]
    Query(EmptyWire),
}

#[derive(Clone, PartialEq, prost::Message)]
struct DiscoveryPacketWire {
    #[prost(oneof = "DiscoveryKindWire", tags = "1, 2")]
    kind: Option<DiscoveryKindWire>,
}

/// 将发现报文编码为 protobuf 二进制数据。
pub fn encode_packet(packet: &DiscoveryPacket) -> Vec<u8> {
    let wire = DiscoveryPacketWire {
        kind: Some(match packet {
            DiscoveryPacket::Announce(a) => DiscoveryKindWire::Announce(AnnounceWire {
                magic: a.magic.clone(),
                device_id: a.device_id.clone(),
                hostname: a.hostname.clone(),
                port: u32::from(a.port),
                version: a.version.clone(),
                busy: a.busy,
                paused: a.paused,
            }),
            DiscoveryPacket::Query => DiscoveryKindWire::Query(EmptyWire {}),
        }),
    };
    wire.encode_to_vec()
}

/// 解析并校验一条发现报文；非法或魔数不匹配返回 `None`。
pub fn parse_packet(data: &[u8]) -> Option<DiscoveryPacket> {
    let pkt = DiscoveryPacketWire::decode(data).ok()?;
    match pkt.kind? {
        DiscoveryKindWire::Announce(a) => {
            if a.magic != DISCOVERY_MAGIC {
                return None;
            }
            let port = u16::try_from(a.port).ok()?;
            Some(DiscoveryPacket::Announce(Announce {
                magic: a.magic,
                device_id: a.device_id,
                hostname: a.hostname,
                port,
                version: a.version,
                busy: a.busy,
                paused: a.paused,
            }))
        }
        DiscoveryKindWire::Query(_) => Some(DiscoveryPacket::Query),
    }
}

/// 在线设备条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceEntry {
    pub device_id: String,
    pub hostname: String,
    pub ip: Ipv4Addr,
    pub port: u16,
    pub version: String,
    pub busy: bool,
    pub paused: bool,
    /// 最近一次收到公告的时间
    pub last_seen: Instant,
}

impl DeviceEntry {
    /// 该设备的控制连接地址。
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(self.ip, self.port))
    }

    /// 是否已过期（超过 timeout 未更新）。
    pub fn is_expired(&self, now: Instant, timeout: Duration) -> bool {
        now.duration_since(self.last_seen) > timeout
    }
}

/// 局域网在线设备簿（线程安全）。
#[derive(Debug, Default)]
pub struct DeviceBook {
    inner: Mutex<HashMap<String, DeviceEntry>>,
}

impl DeviceBook {
    /// 创建空设备簿。
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, DeviceEntry>> {
        // 即使持锁线程 panic 也不影响数据一致性，这里直接取内部数据
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 插入或更新一台设备，返回是否为新增设备。
    pub fn upsert(&self, entry: DeviceEntry) -> bool {
        let mut map = self.lock();
        let existed = map.contains_key(&entry.device_id);
        map.insert(entry.device_id.clone(), entry);
        !existed
    }

    /// 返回当前所有设备（按主机名、IP、端口排序，便于界面稳定展示）。
    pub fn list(&self) -> Vec<DeviceEntry> {
        let mut v: Vec<DeviceEntry> = self.lock().values().cloned().collect();
        v.sort_by(|a, b| {
            a.hostname
                .to_lowercase()
                .cmp(&b.hostname.to_lowercase())
                .then(a.ip.octets().cmp(&b.ip.octets()))
                .then(a.port.cmp(&b.port))
        });
        v
    }

    /// 移除过期设备，返回被移除的数量。
    pub fn prune(&self, now: Instant, timeout: Duration) -> usize {
        let mut map = self.lock();
        let before = map.len();
        map.retain(|_, e| !e.is_expired(now, timeout));
        before - map.len()
    }

    /// 当前设备数量。
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// 按设备码查询。
    pub fn get(&self, device_id: &str) -> Option<DeviceEntry> {
        self.lock().get(device_id).cloned()
    }

    /// 按设备码移除，返回是否移除成功。
    pub fn remove(&self, device_id: &str) -> bool {
        self.lock().remove(device_id).is_some()
    }

    /// 清空设备簿。
    pub fn clear(&self) {
        self.lock().clear();
    }
}

/// 发现服务配置。
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    /// 发现端口（UDP）
    pub discovery_port: u16,
    /// 本机设备码
    pub device_id: String,
    /// 本机主机名
    pub hostname: String,
    /// 本机控制端口（TCP）
    pub control_port: u16,
    /// 版本号
    pub version: String,
    /// 公告周期
    pub interval: Duration,
    /// 设备过期时间
    pub timeout: Duration,
    /// 是否向常规广播地址发送（测试时可关闭）
    pub enable_broadcast: bool,
    /// 额外的单播目标地址（测试或跨网段手工指定时使用）
    pub extra_targets: Vec<SocketAddr>,
    /// 是否对外发送自身公告/回复查询（仅主控模式设为 `false`，只被动接收其他设备公告）
    pub announce: bool,
}

impl DiscoveryConfig {
    /// 使用默认端口与周期构造配置。
    pub fn new(
        device_id: impl Into<String>,
        hostname: impl Into<String>,
        control_port: u16,
    ) -> Self {
        Self {
            discovery_port: DEFAULT_DISCOVERY_PORT,
            device_id: device_id.into(),
            hostname: hostname.into(),
            control_port,
            version: env!("CARGO_PKG_VERSION").to_string(),
            interval: ANNOUNCE_INTERVAL,
            timeout: DEVICE_TIMEOUT,
            enable_broadcast: true,
            extra_targets: Vec::new(),
            announce: true,
        }
    }

    /// 计算本次公告要发送的全部目标地址。
    fn targets(&self) -> Vec<SocketAddr> {
        let mut targets = if self.enable_broadcast {
            broadcast_addrs(self.discovery_port)
        } else {
            Vec::new()
        };
        for t in &self.extra_targets {
            if !targets.contains(t) {
                targets.push(*t);
            }
        }
        targets
    }

    /// 构造本机公告报文。
    fn build_announce(&self, busy: bool, paused: bool) -> DiscoveryPacket {
        DiscoveryPacket::Announce(Announce {
            magic: DISCOVERY_MAGIC.to_string(),
            device_id: self.device_id.clone(),
            hostname: self.hostname.clone(),
            port: self.control_port,
            version: self.version.clone(),
            busy,
            paused,
        })
    }
}

/// 发现服务句柄：持有设备簿、共享状态与后台线程。
pub struct DiscoveryHandle {
    book: Arc<DeviceBook>,
    targets: Arc<Mutex<Vec<SocketAddr>>>,
    stop: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    local_addr: SocketAddr,
    /// 发送端 socket 副本：仅用于主动发送查询报文（`query`）
    sender: Option<UdpSocket>,
    join: Option<JoinHandle<()>>,
}

impl DiscoveryHandle {
    /// 获取设备簿（可跨线程共享）。
    pub fn book(&self) -> Arc<DeviceBook> {
        Arc::clone(&self.book)
    }

    /// 立即向所有公告目标发送一次查询报文，促使局域网内设备立刻回复公告。
    ///
    /// 返回成功发送的目标数量（用于界面上的“刷新”按钮）。
    pub fn query(&self) -> usize {
        let Some(socket) = &self.sender else {
            return 0;
        };
        let data = encode_packet(&DiscoveryPacket::Query);
        let targets = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        let mut sent = 0;
        for target in targets.iter() {
            if socket.send_to(&data, target).is_ok() {
                sent += 1;
            }
        }
        sent
    }

    /// 运行期追加一个单播公告目标（例如手动指定的设备地址），已存在时忽略。
    ///
    /// 追加后对方会收到本机公告，本机也能通过对方的查询/公告发现对方。
    pub fn add_target(&self, addr: SocketAddr) {
        let mut targets = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        if !targets.contains(&addr) {
            targets.push(addr);
        }
    }

    /// 当前全部公告目标地址（副本）。
    pub fn targets(&self) -> Vec<SocketAddr> {
        self.targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 更新“是否忙碌”状态，下次公告生效。
    pub fn set_busy(&self, busy: bool) {
        self.busy.store(busy, Ordering::Relaxed);
    }

    /// 更新“是否暂停接受控制”状态，下次公告生效。
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// 当前忙碌状态。
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }

    /// 当前暂停状态。
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// 实际绑定的本地发现地址（正常应为 `0.0.0.0:发现端口`）。
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 停止后台线程并等待其退出（幂等）。
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for DiscoveryHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 启动局域网发现服务。
///
/// 若发现端口被占用，会降级为“仅发送”模式（绑定随机端口），此时无法接收其他设备公告。
pub fn start_discovery(cfg: DiscoveryConfig) -> io::Result<DiscoveryHandle> {
    let socket = match UdpSocket::bind(("0.0.0.0", cfg.discovery_port)) {
        Ok(s) => s,
        Err(e) => {
            log::warn!(
                "绑定发现端口 UDP {} 失败（{e}），降级为仅发送模式：无法发现其他设备",
                cfg.discovery_port
            );
            UdpSocket::bind(("0.0.0.0", 0))?
        }
    };
    socket.set_broadcast(true)?;
    socket.set_read_timeout(Some(READ_POLL))?;
    let local_addr = socket.local_addr()?;
    // 克隆一份 socket 给句柄，用于主动发送查询报文
    let sender = socket.try_clone().ok();

    let book = Arc::new(DeviceBook::new());
    let stop = Arc::new(AtomicBool::new(false));
    let busy = Arc::new(AtomicBool::new(false));
    let paused = Arc::new(AtomicBool::new(false));
    let targets = Arc::new(Mutex::new(cfg.targets()));

    let thread_book = Arc::clone(&book);
    let thread_stop = Arc::clone(&stop);
    let thread_busy = Arc::clone(&busy);
    let thread_paused = Arc::clone(&paused);
    let thread_targets = Arc::clone(&targets);

    let join = thread::Builder::new()
        .name("restdesk-discovery".to_string())
        .spawn(move || {
            run_loop(
                socket,
                cfg,
                thread_book,
                thread_stop,
                thread_busy,
                thread_paused,
                thread_targets,
            );
        })?;

    Ok(DiscoveryHandle {
        book,
        targets,
        stop,
        busy,
        paused,
        local_addr,
        sender,
        join: Some(join),
    })
}

fn run_loop(
    socket: UdpSocket,
    cfg: DiscoveryConfig,
    book: Arc<DeviceBook>,
    stop: Arc<AtomicBool>,
    busy: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    targets: Arc<Mutex<Vec<SocketAddr>>>,
) {
    let mut buf = [0u8; 2048];
    let mut last_announce: Option<Instant> = None;

    while !stop.load(Ordering::Relaxed) {
        // 1. 接收并处理到达的报文（读超时 50ms，保证停止信号及时响应）
        match socket.recv_from(&mut buf) {
            Ok((n, src)) => {
                handle_incoming(&buf[..n], src, &cfg, &book, &busy, &paused, &socket);
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            }
            Err(e) => {
                log::debug!("发现服务接收报文出错: {e}");
            }
        }

        // 2. 到时间则广播自身公告（仅主控模式下不对外公告，只被动发现其他设备）
        let due = cfg.announce && last_announce.is_none_or(|t| t.elapsed() >= cfg.interval);
        if due {
            let packet =
                cfg.build_announce(busy.load(Ordering::Relaxed), paused.load(Ordering::Relaxed));
            let data = encode_packet(&packet);
            // 目标列表可在运行期通过 DiscoveryHandle::add_target 追加
            let targets = targets.lock().unwrap_or_else(|e| e.into_inner());
            for target in targets.iter() {
                // 部分网卡不可达时发送会报错，忽略即可
                let _ = socket.send_to(&data, target);
            }
            last_announce = Some(Instant::now());
        }

        // 3. 清理超时未公告的设备
        book.prune(Instant::now(), cfg.timeout);
    }
    log::debug!("发现服务线程已退出");
}

/// 处理一条收到的发现报文。
fn handle_incoming(
    data: &[u8],
    src: SocketAddr,
    cfg: &DiscoveryConfig,
    book: &DeviceBook,
    busy: &AtomicBool,
    paused: &AtomicBool,
    socket: &UdpSocket,
) {
    let Some(packet) = parse_packet(data) else {
        return;
    };
    // 仅处理 IPv4 来源（局域网发现面向 IPv4）
    let IpAddr::V4(src_ip) = src.ip() else {
        return;
    };
    match packet {
        DiscoveryPacket::Announce(a) => {
            // 忽略自己发出的公告（广播会回环到本机）
            if a.device_id == cfg.device_id || a.device_id.is_empty() || a.hostname.is_empty() {
                return;
            }
            if a.port == 0 {
                return;
            }
            let is_new = book.upsert(DeviceEntry {
                device_id: a.device_id.clone(),
                hostname: a.hostname.clone(),
                ip: src_ip,
                port: a.port,
                version: a.version,
                busy: a.busy,
                paused: a.paused,
                last_seen: Instant::now(),
            });
            if is_new {
                log::info!(
                    "发现局域网设备: {} ({}) @ {}",
                    a.hostname,
                    a.device_id,
                    src_ip
                );
            }
        }
        DiscoveryPacket::Query => {
            // 仅主控模式不回复查询，避免向局域网暴露自己可被连接
            if !cfg.announce {
                return;
            }
            // 收到查询后立即单播回复自己的公告，主控端刷新更快
            let reply =
                cfg.build_announce(busy.load(Ordering::Relaxed), paused.load(Ordering::Relaxed));
            let d = encode_packet(&reply);
            let _ = socket.send_to(&d, src);
        }
    }
}

/// 本机一个 IPv4 接口的地址与掩码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Interface {
    pub ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
}

/// 由 IP 与子网掩码计算定向广播地址。
///
/// 要求掩码是合法的连续前缀掩码（如 `255.255.255.0`、`255.255.0.0`），
/// 掩码为 0 或非连续时返回 `None`。
pub fn subnet_broadcast(ip: Ipv4Addr, netmask: Ipv4Addr) -> Option<Ipv4Addr> {
    let mask = u32::from(netmask);
    if mask == 0 {
        return None;
    }
    // 连续掩码判定：按位取反后应当是 2^k - 1（全 1 的低位）
    let inverted = !mask;
    if (inverted & inverted.wrapping_add(1)) != 0 {
        return None;
    }
    let ip_u = u32::from(ip);
    Some(Ipv4Addr::from((ip_u & mask) | !mask))
}

/// 枚举本机所有有效的局域网 IPv4 接口（过滤回环与 169.254 链路本地地址）。
pub fn local_ipv4_interfaces() -> Vec<Ipv4Interface> {
    let mut out = Vec::new();
    let interfaces = match if_addrs::get_if_addrs() {
        Ok(list) => list,
        Err(e) => {
            log::debug!("枚举本机网卡失败: {e}");
            return out;
        }
    };
    for iface in interfaces {
        if iface.is_loopback() {
            continue;
        }
        if let if_addrs::IfAddr::V4(v4) = iface.addr {
            if v4.ip.is_loopback() || v4.ip.is_link_local() || v4.ip.is_unspecified() {
                continue;
            }
            out.push(Ipv4Interface {
                ip: v4.ip,
                netmask: v4.netmask,
            });
        }
    }
    out
}

/// 枚举本机有效的局域网 IPv4 地址。
pub fn local_ipv4_addresses() -> Vec<Ipv4Addr> {
    local_ipv4_interfaces().into_iter().map(|i| i.ip).collect()
}

/// 计算广播目标列表：受限广播 `255.255.255.255` + 各网卡的子网定向广播地址。
pub fn broadcast_addrs(port: u16) -> Vec<SocketAddr> {
    let mut out = vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port)];
    for iface in local_ipv4_interfaces() {
        if let Some(b) = subnet_broadcast(iface.ip, iface.netmask) {
            let addr = SocketAddr::new(IpAddr::V4(b), port);
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use restdesk_protocol::DEFAULT_CONTROL_PORT;

    fn announce(device_id: &str, hostname: &str) -> DiscoveryPacket {
        DiscoveryPacket::Announce(Announce {
            magic: DISCOVERY_MAGIC.to_string(),
            device_id: device_id.to_string(),
            hostname: hostname.to_string(),
            port: DEFAULT_CONTROL_PORT,
            version: "0.1.0".to_string(),
            busy: false,
            paused: false,
        })
    }

    fn entry(device_id: &str, hostname: &str, ip: [u8; 4], last_seen: Instant) -> DeviceEntry {
        DeviceEntry {
            device_id: device_id.to_string(),
            hostname: hostname.to_string(),
            ip: Ipv4Addr::from(ip),
            port: DEFAULT_CONTROL_PORT,
            version: "0.1.0".to_string(),
            busy: false,
            paused: false,
            last_seen,
        }
    }

    #[test]
    fn 发现报文采用protobuf往返() {
        let pkt = announce("123456789", "PC-A");
        let data = encode_packet(&pkt);
        let back = parse_packet(&data).unwrap();
        assert_eq!(back, pkt);
        // protobuf 二进制布局：字段 1（announce 子消息）
        assert_eq!(data[0], 0x0a);

        let q = DiscoveryPacket::Query;
        let data = encode_packet(&q);
        assert_eq!(parse_packet(&data).unwrap(), DiscoveryPacket::Query);
        // 空子消息也需要保留存在性：字段 2、长度 0
        assert_eq!(data, vec![0x12, 0x00]);
    }

    #[test]
    fn 非法报文被过滤() {
        assert_eq!(parse_packet(b""), None);
        assert_eq!(parse_packet(b"not protobuf"), None);
        assert_eq!(parse_packet(b"{}"), None);
        assert_eq!(parse_packet(&[0x00, 0x01]), None);
        // 魔数不匹配
        let mut pkt = announce("111111111", "x");
        if let DiscoveryPacket::Announce(a) = &mut pkt {
            a.magic = "OTHER".into();
        }
        let data = encode_packet(&pkt);
        assert_eq!(parse_packet(&data), None);
        // 端口超出 u16 范围被拒绝
        let bad_port = AnnounceWire {
            magic: DISCOVERY_MAGIC.into(),
            device_id: "111111111".into(),
            hostname: "PC".into(),
            port: 70_000,
            version: "0.1.0".into(),
            busy: false,
            paused: false,
        };
        let bad_packet = DiscoveryPacketWire {
            kind: Some(DiscoveryKindWire::Announce(bad_port)),
        };
        assert_eq!(parse_packet(&bad_packet.encode_to_vec()), None);
        // 截断数据被拒绝
        let truncated = [0x0a, 0x05, 0x0a];
        assert_eq!(parse_packet(&truncated), None);
    }

    #[test]
    fn 设备簿增删查与排序() {
        let book = DeviceBook::new();
        assert!(book.is_empty());
        let now = Instant::now();
        assert!(book.upsert(entry("222222222", "beta", [192, 168, 1, 20], now)));
        assert!(book.upsert(entry("111111111", "Alpha", [192, 168, 1, 10], now)));
        // 重复插入同一设备码应为更新而非新增
        assert!(!book.upsert(entry("111111111", "Alpha", [192, 168, 1, 11], now)));
        assert_eq!(book.len(), 2);

        let list = book.list();
        // 不区分大小写按主机名排序：Alpha 在 beta 前
        assert_eq!(list[0].device_id, "111111111");
        assert_eq!(list[0].ip, Ipv4Addr::new(192, 168, 1, 11));
        assert_eq!(list[1].device_id, "222222222");

        assert_eq!(book.get("111111111").unwrap().hostname, "Alpha");
        assert!(book.get("999999999").is_none());
        assert!(book.remove("222222222"));
        assert!(!book.remove("222222222"));
        assert_eq!(book.len(), 1);
        book.clear();
        assert!(book.is_empty());
    }

    #[test]
    fn 设备排序主机名相同按_ip_与端口() {
        let book = DeviceBook::new();
        let now = Instant::now();
        let mut a = entry("333333333", "same", [192, 168, 1, 30], now);
        a.port = 21118;
        let mut b = entry("111111111", "same", [192, 168, 1, 20], now);
        b.port = 21118;
        let mut c = entry("222222222", "same", [192, 168, 1, 20], now);
        c.port = 21117;
        book.upsert(a);
        book.upsert(b);
        book.upsert(c);
        let order: Vec<String> = book.list().into_iter().map(|e| e.device_id).collect();
        assert_eq!(order, vec!["222222222", "111111111", "333333333"]);
    }

    #[test]
    fn 过期设备被清理() {
        let book = DeviceBook::new();
        let now = Instant::now();
        book.upsert(entry("111111111", "old", [10, 0, 0, 1], now));
        // 通过缩短超时模拟过期（避免真实等待）
        let removed = book.prune(now + Duration::from_secs(10), Duration::from_secs(6));
        assert_eq!(removed, 1);
        assert!(book.is_empty());

        book.upsert(entry("222222222", "fresh", [10, 0, 0, 2], now));
        let removed = book.prune(now + Duration::from_secs(1), Duration::from_secs(6));
        assert_eq!(removed, 0);
        assert_eq!(book.len(), 1);
    }

    #[test]
    fn 设备地址与过期判断() {
        let now = Instant::now();
        let e = entry("111111111", "h", [192, 168, 1, 5], now);
        assert_eq!(
            e.socket_addr(),
            "192.168.1.5:21118".parse::<SocketAddr>().unwrap()
        );
        assert!(!e.is_expired(now, DEVICE_TIMEOUT));
        assert!(!e.is_expired(now + Duration::from_secs(6), DEVICE_TIMEOUT));
        assert!(e.is_expired(now + Duration::from_millis(6001), DEVICE_TIMEOUT));
    }

    #[test]
    fn 子网广播地址计算正确() {
        let cases = [
            ("192.168.1.10", "255.255.255.0", Some("192.168.1.255")),
            ("10.0.5.6", "255.255.0.0", Some("10.0.255.255")),
            ("172.16.3.4", "255.255.240.0", Some("172.16.15.255")),
            ("10.126.126.5", "255.255.255.252", Some("10.126.126.7")),
            ("1.2.3.4", "255.255.255.255", Some("1.2.3.4")),
        ];
        for (ip, mask, expected) in cases {
            let got = subnet_broadcast(ip.parse().unwrap(), mask.parse().unwrap());
            assert_eq!(
                got.map(|b| b.to_string()),
                expected.map(String::from),
                "{ip}/{mask}"
            );
        }
        // 非法掩码
        assert_eq!(
            subnet_broadcast("10.0.0.1".parse().unwrap(), "0.0.0.0".parse().unwrap()),
            None
        );
        assert_eq!(
            subnet_broadcast("10.0.0.1".parse().unwrap(), "255.0.255.0".parse().unwrap()),
            None
        );
        assert_eq!(
            subnet_broadcast(
                "10.0.0.1".parse().unwrap(),
                "255.0.255.255".parse().unwrap()
            ),
            None
        );
    }

    #[test]
    fn 配置构造与公告内容() {
        let mut cfg = DiscoveryConfig::new("123456789", "MY-PC", 21118);
        cfg.enable_broadcast = false;
        cfg.extra_targets = vec!["127.0.0.1:40000".parse().unwrap()];
        assert_eq!(cfg.discovery_port, DEFAULT_DISCOVERY_PORT);
        assert_eq!(
            cfg.targets(),
            vec!["127.0.0.1:40000".parse::<SocketAddr>().unwrap()]
        );
        // 重复目标去重
        cfg.extra_targets.push("127.0.0.1:40000".parse().unwrap());
        assert_eq!(cfg.targets().len(), 1);

        match cfg.build_announce(true, true) {
            DiscoveryPacket::Announce(a) => {
                assert_eq!(a.magic, DISCOVERY_MAGIC);
                assert_eq!(a.device_id, "123456789");
                assert_eq!(a.hostname, "MY-PC");
                assert_eq!(a.port, 21118);
                assert!(a.busy);
                assert!(a.paused);
                assert!(!a.version.is_empty());
            }
            _ => panic!("应为公告报文"),
        }
    }

    #[test]
    fn 本机广播地址包含受限广播() {
        let addrs = broadcast_addrs(21117);
        assert!(addrs.contains(&"255.255.255.255:21117".parse().unwrap()));
        // 不包含重复项
        let mut dedup = addrs.clone();
        dedup.sort();
        dedup.dedup();
        assert_eq!(dedup.len(), addrs.len());
    }

    /// 端到端发现测试：两个实例通过本机回环互相发现，并验证状态更新与停止。
    #[test]
    fn 发现服务双向发现与状态同步() {
        // 用 0 让系统分配端口，再通过 local_addr 拿到实际端口
        let mut cfg_a = DiscoveryConfig::new("111111111", "HOST-A", 21118);
        cfg_a.discovery_port = 0;
        cfg_a.enable_broadcast = false;
        cfg_a.interval = Duration::from_millis(60);
        cfg_a.timeout = Duration::from_secs(2);
        let a = start_discovery(cfg_a).unwrap();
        let port_a = a.local_addr().port();
        assert_ne!(port_a, 0);

        // B 的单播目标指向 A，因此 B 的公告会发给 A
        let mut cfg_b = DiscoveryConfig::new("222222222", "HOST-B", 21118);
        cfg_b.discovery_port = 0;
        cfg_b.enable_broadcast = false;
        cfg_b.interval = Duration::from_millis(60);
        cfg_b.timeout = Duration::from_secs(2);
        cfg_b.extra_targets = vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port_a)];
        let b = start_discovery(cfg_b).unwrap();
        let port_b = b.local_addr().port();
        assert_ne!(port_b, 0);

        // 运行期把 B 的端口追加为 A 的单播目标（等价于界面“手动添加设备地址”）
        let addr_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port_b);
        a.add_target(addr_b);
        a.add_target(addr_b); // 重复添加应去重
        assert_eq!(a.targets().iter().filter(|t| **t == addr_b).count(), 1);

        // 等待双方互相发现
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if !a.book().is_empty() && !b.book().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        // A 应当从 B 的公告里发现 B；B 应当从 A 的查询回复里发现 A
        let book_a = a.book();
        let book_b = b.book();
        let entry_b = book_a.get("222222222").expect("A 应发现 B");
        assert_eq!(entry_b.hostname, "HOST-B");
        assert_eq!(entry_b.ip, Ipv4Addr::LOCALHOST);
        assert_eq!(entry_b.port, 21118);
        let entry_a = book_b.get("111111111").expect("B 应发现 A");
        assert_eq!(entry_a.hostname, "HOST-A");
        assert_eq!(entry_a.ip, Ipv4Addr::LOCALHOST);

        // 状态同步：A 设置 busy/paused 后，B 的条目应随之更新
        a.set_busy(true);
        a.set_paused(true);
        assert!(a.is_busy() && a.is_paused());
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut updated = false;
        while Instant::now() < deadline {
            if let Some(e) = book_b.get("111111111") {
                if e.busy && e.paused {
                    updated = true;
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(updated, "A 的状态变化未同步到 B");

        // 停止两个服务，端口应释放
        let mut a = a;
        let mut b = b;
        a.stop();
        b.stop();
        // 幂等停止
        a.stop();
        let _ = port_b;
    }

    /// 仅主控模式（announce=false）：能被动发现其他设备，但不发公告也不回复查询。
    #[test]
    fn 仅主控模式发现服务不对外公告也不回复查询() {
        let mut cfg_p = DiscoveryConfig::new("666666666", "PASSIVE", 21118);
        cfg_p.discovery_port = 0;
        cfg_p.enable_broadcast = false;
        cfg_p.interval = Duration::from_millis(30);
        cfg_p.timeout = Duration::from_secs(2);
        cfg_p.announce = false;
        let p = start_discovery(cfg_p).unwrap();
        let addr_p = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p.local_addr().port());

        let mut cfg_a = DiscoveryConfig::new("777777777", "ACTIVE", 21118);
        cfg_a.discovery_port = 0;
        cfg_a.enable_broadcast = false;
        cfg_a.interval = Duration::from_millis(40);
        cfg_a.timeout = Duration::from_secs(2);
        cfg_a.extra_targets = vec![addr_p];
        let a = start_discovery(cfg_a).unwrap();

        // 被动模式仍能收到并记录其他设备的公告
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && p.book().get("777777777").is_none() {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            p.book().get("777777777").is_some(),
            "被动模式应能发现主动设备"
        );

        // 被动模式不公告自身，所以主动设备不应发现它
        thread::sleep(Duration::from_millis(250));
        assert!(
            a.book().get("666666666").is_none(),
            "仅主控模式不应向局域网公告自己"
        );

        // 收到查询也不应回复公告
        let probe = UdpSocket::bind("127.0.0.1:0").unwrap();
        probe
            .set_read_timeout(Some(Duration::from_millis(250)))
            .unwrap();
        let query = encode_packet(&DiscoveryPacket::Query);
        probe.send_to(&query, addr_p).unwrap();
        let mut buf = [0u8; 2048];
        assert!(
            probe.recv_from(&mut buf).is_err(),
            "仅主控模式不应回复发现查询"
        );

        drop(p);
        drop(a);
    }

    #[test]
    fn 自身公告不会进入自己的设备簿() {
        let mut cfg = DiscoveryConfig::new("555555555", "SELF", 21118);
        cfg.discovery_port = 0;
        cfg.enable_broadcast = false;
        cfg.interval = Duration::from_millis(30);
        let port_placeholder = {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            sock.local_addr().unwrap()
        };
        // 先启动服务拿到端口，再把它自己设为单播目标，验证自己的公告被忽略
        let h = start_discovery(cfg).unwrap();
        let self_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), h.local_addr().port());
        // 重新构造一份配置，让它指向同一端口
        let mut cfg2 = DiscoveryConfig::new("555555555", "SELF", 21118);
        cfg2.discovery_port = 0;
        cfg2.enable_broadcast = false;
        cfg2.interval = Duration::from_millis(30);
        cfg2.extra_targets = vec![self_addr, port_placeholder];
        let h2 = start_discovery(cfg2).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(
            h2.book().get("555555555").is_none(),
            "不应把自己的公告记入设备簿"
        );
        drop(h);
        drop(h2);
    }

    #[test]
    fn 主动查询可立即获得设备回复() {
        // B 不广播、不主动发送、公告间隔很长：只有收到 Query 才会单播回复
        let mut cfg_b = DiscoveryConfig::new("333333333", "HOST-B", 21118);
        cfg_b.discovery_port = 0;
        cfg_b.enable_broadcast = false;
        cfg_b.interval = Duration::from_secs(30);
        cfg_b.timeout = Duration::from_secs(5);
        let b = start_discovery(cfg_b).unwrap();
        let addr_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), b.local_addr().port());

        let mut cfg_a = DiscoveryConfig::new("444444444", "HOST-A", 21118);
        cfg_a.discovery_port = 0;
        cfg_a.enable_broadcast = false;
        // 周期性重发公告，避免并行测试负载下单个 UDP 报文偶发延迟导致用例不稳定
        cfg_a.interval = Duration::from_millis(100);
        cfg_a.timeout = Duration::from_secs(5);
        cfg_a.extra_targets = vec![addr_b];
        let a = start_discovery(cfg_a).unwrap();

        // 等待 A 的首轮公告发出（B 应发现 A），此时 B 未公告过，A 的设备簿应为空
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && b.book().get("444444444").is_none() {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(b.book().get("444444444").is_some(), "B 应收到 A 的公告");
        assert!(a.book().get("333333333").is_none(), "查询前 A 不应发现 B");

        // 主动查询：A 发送 Query，B 立即单播回复公告
        assert!(a.query() >= 1, "应有至少一个查询目标");
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut found = false;
        while Instant::now() < deadline {
            if a.book().get("333333333").is_some() {
                found = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(found, "A 查询后应立即发现 B");
    }
}
