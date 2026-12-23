//! 单个被控会话：握手认证 -> 创建采集/输入/剪贴板/隐私屏 -> 推流线程 + 剪贴板线程 + 读循环。
//!
//! 线程模型（每个已认证会话）：
//! - 当前线程：读循环，处理 Input / Ping / Clipboard / Quality / Privacy / FileOffer / FileChunk /
//!   FileDone / ClipboardFiles / Bye
//! - `restdesk-host-stream`：屏幕采集 -> JPEG 编码 -> 写入 VideoFrame（画面无变化时跳过）
//! - `restdesk-host-clip`：轮询本机剪贴板变化并推送给主控端
//!
//! 所有写操作通过 `Arc<Mutex<Conn>>` 串行化（推流帧最大，控制消息很小，锁竞争可忽略）。

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use restdesk_platform::{ClipboardAccess, ScreenFrame, ScreenSource};
use restdesk_protocol::auth::{NONCE_BYTES, random_hex, verify_hmac};
use restdesk_protocol::frame::{FrameKind, PROTOCOL_VERSION};
use restdesk_protocol::message::{
    AuthFail, AuthRequest, AuthResult, ByeMsg, Challenge, ClipboardMsg, FileAccept, FileDone,
    FileOffer, FileResult, InputEvent, PingMsg, PongMsg, PrivacyMsg, QualityMsg, SessionInfo,
    decode_file_chunk, decode_json, encode_json, encode_video_payload,
};
use restdesk_protocol::netaddr::is_lan_ip;
use restdesk_transport::Conn;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::encode::encode_jpeg;
use crate::file_rx::FileReceiver;
use crate::service::{ActiveClient, HostBackend, HostState};

/// 握手阶段读超时（防止连上不发数据的空连接长期占用线程）。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(6);
/// 会话中无任何数据的最长容忍时间（主控端每 2 秒发送一次 Ping）。
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(20);
/// 写超时：主控端长时间不读取导致发送阻塞时用于唤醒退出。
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
/// 剪贴板轮询间隔。
const CLIPBOARD_POLL: Duration = Duration::from_millis(300);
/// 画面无变化时的最小休眠切片。
const IDLE_SLICE: Duration = Duration::from_millis(20);

/// 会话内可动态调整的推流参数（由主控端 Quality 消息更新）。
#[derive(Debug)]
struct StreamControl {
    fps: AtomicU8,
    quality: AtomicU8,
}

impl StreamControl {
    fn new(fps: u8, quality: u8) -> Self {
        Self {
            fps: AtomicU8::new(fps.clamp(1, 60)),
            quality: AtomicU8::new(quality.clamp(10, 95)),
        }
    }
}

/// 处理一条新接入的 TCP 连接（在独立线程中执行）。
pub fn handle_connection(
    mut conn: Conn,
    peer: SocketAddr,
    state: Arc<HostState>,
    backend: Arc<dyn HostBackend>,
) {
    let ip = peer.ip();

    // ---- 1. 仅允许局域网（私有/回环/链路本地）地址 ----
    if !is_lan_ip(ip) {
        log::warn!("拒绝非局域网地址的连接: {peer}");
        reject(&mut conn, AuthFail::NotLan);
        return;
    }

    // ---- 2. 握手：下发挑战，等待认证请求 ----
    if let Err(e) = conn.set_read_timeout(Some(HANDSHAKE_TIMEOUT)) {
        log::warn!("设置握手读超时失败: {e}");
        conn.shutdown();
        return;
    }
    let nonce = random_hex(NONCE_BYTES);
    let challenge = Challenge {
        protocol: PROTOCOL_VERSION,
        device_id: state.device_id.clone(),
        hostname: state.hostname.clone(),
        nonce: nonce.clone(),
    };
    if write_json(&mut conn, FrameKind::Challenge, &challenge).is_err() {
        conn.shutdown();
        return;
    }
    let req: AuthRequest = match read_json(&mut conn, FrameKind::Auth) {
        Ok(v) => v,
        Err(e) => {
            log::debug!("来自 {peer} 的握手失败: {e}");
            conn.shutdown();
            return;
        }
    };

    // ---- 3. 限速、暂停状态与密码校验 ----
    let auth_guard = state.auth_guard();
    if auth_guard.is_locked(ip, Instant::now()) {
        log::warn!("{ip} 处于认证锁定期，拒绝连接");
        reject(&mut conn, AuthFail::BadPassword);
        return;
    }
    if state.is_paused() {
        log::info!("本机已暂停接受远程控制，拒绝 {peer}");
        reject(&mut conn, AuthFail::Paused);
        return;
    }
    let password = state.password();
    if !verify_hmac(&password, &nonce, &req.hmac) {
        auth_guard.record_failure(ip, Instant::now());
        log::warn!("来自 {peer} 的访问密码错误");
        reject(&mut conn, AuthFail::BadPassword);
        return;
    }
    auth_guard.record_success(ip);

    // ---- 4. 占位控制会话（同时只允许一个主控端） ----
    let client_name = sanitize_client_name(&req.client_name, peer);
    let Some(session_guard) = state.try_begin_session(client_name, peer) else {
        log::info!("已有其他主控端在控制中，拒绝 {peer}");
        reject(&mut conn, AuthFail::Busy);
        return;
    };

    // ---- 5. 创建屏幕采集源并回复认证成功 ----
    let screen = match backend.create_screen() {
        Ok(s) => s,
        Err(e) => {
            log::error!("创建屏幕采集源失败: {e}");
            reject(&mut conn, AuthFail::Internal);
            return;
        }
    };
    let (sw, sh) = screen.dimensions();
    if sw == 0 || sh == 0 {
        log::error!("屏幕尺寸无效: {sw}x{sh}");
        reject(&mut conn, AuthFail::Internal);
        return;
    }
    let ctl = Arc::new(StreamControl::new(state.fps(), state.quality()));
    let info = SessionInfo {
        device_id: state.device_id.clone(),
        hostname: state.hostname.clone(),
        screen_width: sw,
        screen_height: sh,
        fps: ctl.fps.load(Ordering::Relaxed),
        quality: ctl.quality.load(Ordering::Relaxed),
    };
    if write_json(&mut conn, FrameKind::AuthResult, &AuthResult::success(info)).is_err() {
        conn.shutdown();
        return;
    }
    let client_info = session_guard.client();
    log::info!(
        "主控端 {}（{peer}）认证通过，屏幕 {sw}x{sh}，开始远程会话",
        client_info.name
    );

    // ---- 6. 准备写端与共享状态 ----
    let writer = match conn.try_clone() {
        Ok(c) => {
            let _ = c.set_write_timeout(Some(WRITE_TIMEOUT));
            Arc::new(Mutex::new(c))
        }
        Err(e) => {
            log::error!("克隆连接句柄失败: {e}");
            return;
        }
    };
    // 会话期间读超时放宽到空闲超时；主控端每 2 秒一次的 Ping 会持续刷新
    let _ = conn.set_read_timeout(Some(SESSION_IDLE_TIMEOUT));

    let clipboard: Arc<Mutex<Box<dyn ClipboardAccess>>> = Arc::new(Mutex::new(backend.create_clipboard()));
    // 以当前剪贴板内容作为基准，避免一连上就把旧内容推给主控端
    let last_clip: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(lock_clip(&clipboard).get_text()));
    let stop = Arc::new(AtomicBool::new(false));

    // ---- 7. 启动推流线程与剪贴板线程 ----
    let producer = {
        let writer = Arc::clone(&writer);
        let ctl = Arc::clone(&ctl);
        let stop = Arc::clone(&stop);
        let client_info = client_info.clone();
        thread::Builder::new()
            .name("restdesk-host-stream".to_string())
            .spawn(move || {
                let mut screen = screen;
                stream_loop(screen.as_mut(), &writer, &ctl, &stop, &client_info);
            })
    };
    let clip_thread = {
        let writer = Arc::clone(&writer);
        let stop = Arc::clone(&stop);
        let clipboard = Arc::clone(&clipboard);
        let last_clip = Arc::clone(&last_clip);
        thread::Builder::new()
            .name("restdesk-host-clip".to_string())
            .spawn(move || {
                clipboard_loop(&clipboard, &writer, &last_clip, &stop);
            })
    };

    // ---- 8. 读循环（当前线程）----
    let mut input_sink = backend.create_input();
    // 隐私屏遮罩与文件接收器随会话创建，会话结束时随作用域析构自动关闭遮罩/清理临时文件
    let mut privacy = backend.create_privacy();
    let mut file_rx = FileReceiver::new(state.receive_dir().to_path_buf());
    let mut bye_reason = String::new();
    loop {
        match conn.read_frame() {
            Ok((kind, payload)) => match kind {
                FrameKind::Input => match decode_json::<InputEvent>(&payload) {
                    Ok(ev) => input_sink.dispatch(&ev),
                    Err(e) => log::debug!("收到非法的输入事件: {e}"),
                },
                FrameKind::Ping => {
                    if let Ok(ping) = decode_json::<PingMsg>(&payload) {
                        let pong = PongMsg {
                            ts_ms: ping.ts_ms,
                            host_ts_ms: now_ms(),
                        };
                        if let Ok(bytes) = encode_json(&pong) {
                            let _ = write_locked(&writer, FrameKind::Pong, &bytes);
                        }
                    }
                }
                FrameKind::Clipboard => {
                    if let Ok(msg) = decode_json::<ClipboardMsg>(&payload) {
                        // 写入本机剪贴板，并记录为“最近同步内容”，防止剪贴板线程再回发给主控端
                        let ok = lock_clip(&clipboard).set_text(&msg.text);
                        if ok {
                            *lock_mutex(&last_clip) = Some(msg.text);
                        }
                    }
                }
                FrameKind::Quality => {
                    if let Ok(q) = decode_json::<QualityMsg>(&payload) {
                        ctl.fps.store(q.fps.clamp(1, 60), Ordering::Relaxed);
                        ctl.quality.store(q.quality.clamp(10, 95), Ordering::Relaxed);
                    }
                }
                FrameKind::Privacy => {
                    if let Ok(msg) = decode_json::<PrivacyMsg>(&payload) {
                        // 请求开启但系统不支持时保持关闭，并把实际生效状态回发给主控端
                        let actual = match privacy.set_enabled(msg.enabled) {
                            Ok(()) => msg.enabled,
                            Err(e) => {
                                log::warn!("切换隐私屏失败: {e}");
                                false
                            }
                        };
                        client_info.set_privacy(actual);
                        if actual != msg.enabled {
                            // 确保遮罩处于关闭状态
                            let _ = privacy.set_enabled(false);
                        }
                        log::info!("隐私屏{}", if actual { "已开启" } else { "已关闭" });
                        if let Ok(bytes) = encode_json(&PrivacyMsg { enabled: actual }) {
                            let _ = write_locked(&writer, FrameKind::Privacy, &bytes);
                        }
                    }
                }
                FrameKind::FileOffer => {
                    if let Ok(offer) = decode_json::<FileOffer>(&payload) {
                        let accept = match file_rx.offer(offer.id, &offer.name, offer.size, offer.to_clipboard) {
                            Ok(()) => {
                                log::info!("开始接收文件: {}（{} 字节）", offer.name, offer.size);
                                FileAccept {
                                    id: offer.id,
                                    accepted: true,
                                    reason: None,
                                }
                            }
                            Err(reason) => {
                                log::warn!("拒绝文件 {}: {reason}", offer.name);
                                FileAccept {
                                    id: offer.id,
                                    accepted: false,
                                    reason: Some(reason),
                                }
                            }
                        };
                        if let Ok(bytes) = encode_json(&accept) {
                            let _ = write_locked(&writer, FrameKind::FileAccept, &bytes);
                        }
                    }
                }
                FrameKind::FileChunk => match decode_file_chunk(&payload) {
                    Ok((id, data)) => {
                        let was_receiving = file_rx.is_receiving();
                        if let Err(reason) = file_rx.write_chunk(id, data) {
                            log::warn!("写入文件块失败（id={id}）: {reason}");
                            // 仅在确实处理过该文件时回复失败结果；已中止后的残余块直接忽略，避免刷屏
                            if was_receiving {
                                let result = FileResult {
                                    id,
                                    ok: false,
                                    path: None,
                                    reason: Some(reason),
                                };
                                if let Ok(bytes) = encode_json(&result) {
                                    let _ = write_locked(&writer, FrameKind::FileResult, &bytes);
                                }
                            }
                        }
                    }
                    Err(e) => log::debug!("收到非法的文件块: {e}"),
                },
                FrameKind::FileDone => {
                    if let Ok(done) = decode_json::<FileDone>(&payload) {
                        let result = match file_rx.finish(done.id) {
                            Ok(path) => {
                                let path_str = path.to_string_lossy().to_string();
                                state.record_received_file(&path_str);
                                log::info!("文件接收完成，已保存到 {path_str}");
                                FileResult {
                                    id: done.id,
                                    ok: true,
                                    path: Some(path_str),
                                    reason: None,
                                }
                            }
                            Err(reason) => {
                                log::warn!("文件接收失败（id={}）: {reason}", done.id);
                                FileResult {
                                    id: done.id,
                                    ok: false,
                                    path: None,
                                    reason: Some(reason),
                                }
                            }
                        };
                        if let Ok(bytes) = encode_json(&result) {
                            let _ = write_locked(&writer, FrameKind::FileResult, &bytes);
                        }
                    }
                }
                FrameKind::ClipboardFiles => {
                    // 把本轮接收完成且要求放入剪贴板的文件写入被控端剪贴板，供本地 Ctrl+V 粘贴
                    let paths = file_rx.take_clipboard_files();
                    if !paths.is_empty() {
                        let ok = lock_clip(&clipboard).set_files(&paths);
                        if ok {
                            *lock_mutex(&last_clip) = None;
                            log::info!("已将 {} 个文件放入被控端剪贴板", paths.len());
                        } else {
                            log::warn!("写入被控端剪贴板失败");
                        }
                    }
                }
                FrameKind::Bye => {
                    if let Ok(bye) = decode_json::<ByeMsg>(&payload) {
                        bye_reason = bye.reason;
                    }
                    break;
                }
                other => log::debug!("忽略未预期的帧类型: {other:?}"),
            },
            Err(e) => {
                if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
                    bye_reason = "空闲超时".to_string();
                    log::info!("会话空闲超时，断开 {peer}");
                }
                break;
            }
        }
    }

    // ---- 9. 收尾：通知其他线程退出并等待回收 ----
    stop.store(true, Ordering::Relaxed);
    writer.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
    conn.shutdown();
    if let Ok(h) = producer {
        let _ = h.join();
    }
    if let Ok(h) = clip_thread {
        let _ = h.join();
    }
    // 会话结束立即撤下隐私屏遮罩（Drop 同样会兜底关闭）并清掉未接收完的临时文件
    let _ = privacy.set_enabled(false);
    drop(privacy);
    file_rx.abort();
    drop(session_guard);
    log::info!(
        "会话结束: {peer}（{}）",
        if bye_reason.is_empty() {
            "连接已断开"
        } else {
            &bye_reason
        }
    );
}

/// 拒绝认证并关闭连接。
fn reject(conn: &mut Conn, reason: AuthFail) {
    let _ = conn.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = write_json(conn, FrameKind::AuthResult, &AuthResult::failure(reason));
    conn.shutdown();
}

/// 读取并解析一帧期望类型的 JSON 消息。
fn read_json<T: DeserializeOwned>(conn: &mut Conn, expect: FrameKind) -> Result<T, String> {
    let (kind, payload) = conn.read_frame().map_err(|e| e.to_string())?;
    if kind != expect {
        return Err(format!("期望 {expect:?} 帧，实际收到 {kind:?}"));
    }
    decode_json::<T>(&payload).map_err(|e| e.to_string())
}

/// 编码并写入一帧 JSON 消息。
fn write_json<T: Serialize>(conn: &mut Conn, kind: FrameKind, msg: &T) -> Result<(), String> {
    let payload = encode_json(msg).map_err(|e| e.to_string())?;
    conn.write_frame(kind, &payload).map_err(|e| e.to_string())
}

/// 加锁写入一帧（锁中毒时继续使用内部数据）。
fn write_locked(writer: &Mutex<Conn>, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
    w.write_frame(kind, payload)
}

fn lock_clip(c: &Mutex<Box<dyn ClipboardAccess>>) -> MutexGuard<'_, Box<dyn ClipboardAccess>> {
    c.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_mutex<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// 把主控端提交的名称清理为安全的展示名（去控制字符、限长，空则用 IP）。
fn sanitize_client_name(raw: &str, peer: SocketAddr) -> String {
    let s: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect();
    if s.is_empty() {
        peer.ip().to_string()
    } else {
        s
    }
}

/// 当前毫秒时间戳（用于 Pong 的 host_ts_ms）。
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 帧内容哈希（8 字节分块 FNV-1a），用于检测画面是否变化。
///
/// 所有字节都参与计算，任何单字节变化都会改变结果；分块处理以降低 1080p 帧的计算开销。
pub fn content_hash(data: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = OFFSET;
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let v = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
        h = (h ^ v).wrapping_mul(PRIME);
    }
    for &b in chunks.remainder() {
        h = (h ^ u64::from(b)).wrapping_mul(PRIME);
    }
    h
}

/// 可被停止信号打断的睡眠。
fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    let deadline = Instant::now() + duration;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(IDLE_SLICE));
    }
}

/// 推流线程主循环。
fn stream_loop(
    screen: &mut dyn ScreenSource,
    writer: &Mutex<Conn>,
    ctl: &StreamControl,
    stop: &AtomicBool,
    client: &ActiveClient,
) {
    let mut frame = ScreenFrame::default();
    let mut jpeg: Vec<u8> = Vec::with_capacity(512 * 1024);
    let mut last_hash: Option<u64> = None;
    let mut seq: u32 = 0;
    let start = Instant::now();
    let mut window_start = Instant::now();
    let mut window_frames: u32 = 0;

    while !stop.load(Ordering::Relaxed) {
        let frame_start = Instant::now();
        let fps = u32::from(ctl.fps.load(Ordering::Relaxed).max(1));
        let quality = ctl.quality.load(Ordering::Relaxed);

        // 1. 采集
        if let Err(e) = screen.capture(&mut frame) {
            log::warn!("采集屏幕失败: {e}");
            sleep_interruptible(Duration::from_millis(250), stop);
            continue;
        }

        // 2. 画面未变化：跳过编码与发送（主控端依靠 Ping/Pong 保活）
        let hash = content_hash(&frame.rgb);
        if last_hash == Some(hash) {
            sleep_interruptible(Duration::from_millis(1000 / u64::from(fps)), stop);
            continue;
        }

        // 3. JPEG 编码
        if let Err(e) = encode_jpeg(
            &frame.rgb,
            frame.width as u16,
            frame.height as u16,
            quality,
            &mut jpeg,
        ) {
            log::warn!("JPEG 编码失败: {e}");
            sleep_interruptible(Duration::from_millis(100), stop);
            continue;
        }

        // 4. 组装并发送视频帧
        seq = seq.wrapping_add(1);
        let ts_ms = start.elapsed().as_millis() as u32;
        let payload = encode_video_payload(
            seq,
            ts_ms,
            frame.width as u16,
            frame.height as u16,
            &jpeg,
        );
        if let Err(e) = write_locked(writer, FrameKind::VideoFrame, &payload) {
            log::info!("推流写入失败（主控端已断开）: {e}");
            stop.store(true, Ordering::Relaxed);
            break;
        }
        last_hash = Some(hash);
        client.frames.fetch_add(1, Ordering::Relaxed);
        client.bytes.fetch_add(payload.len() as u64, Ordering::Relaxed);

        // 5. 每秒统计一次实时帧率
        window_frames += 1;
        let elapsed = window_start.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let fps_now = f64::from(window_frames) / elapsed.as_secs_f64();
            client
                .fps_x10
                .store((fps_now * 10.0).round() as u32, Ordering::Relaxed);
            window_start = Instant::now();
            window_frames = 0;
        }

        // 6. 帧间隔控制（扣除本帧处理耗时）
        let interval = Duration::from_millis(1000 / u64::from(fps));
        if let Some(rest) = interval.checked_sub(frame_start.elapsed()) {
            sleep_interruptible(rest, stop);
        }
    }
    log::debug!("推流线程已退出");
}

/// 剪贴板同步线程：轮询本机剪贴板，变化时推送给主控端。
fn clipboard_loop(
    clipboard: &Mutex<Box<dyn ClipboardAccess>>,
    writer: &Mutex<Conn>,
    last_clip: &Mutex<Option<String>>,
    stop: &AtomicBool,
) {
    let mut last_seq = lock_clip(clipboard).sequence_number();
    while !stop.load(Ordering::Relaxed) {
        sleep_interruptible(CLIPBOARD_POLL, stop);
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let text = {
            let mut cb = lock_clip(clipboard);
            let seq = cb.sequence_number();
            if seq == last_seq {
                continue;
            }
            last_seq = seq;
            cb.get_text()
        };
        let Some(text) = text else { continue };
        if text.is_empty() {
            continue;
        }
        // 与最近一次已同步的内容相同（例如由主控端写入），不回发形成环路
        if lock_mutex(last_clip).as_deref() == Some(text.as_str()) {
            continue;
        }
        let Ok(payload) = encode_json(&ClipboardMsg { text: text.clone() }) else {
            continue;
        };
        match write_locked(writer, FrameKind::Clipboard, &payload) {
            Ok(()) => {
                *lock_mutex(last_clip) = Some(text);
            }
            Err(e) => {
                log::debug!("推送剪贴板失败（连接已断开）: {e}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 内容哈希对数据变化敏感() {
        let a = vec![1u8; 4096];
        let mut b = a.clone();
        assert_eq!(content_hash(&a), content_hash(&b));
        // 任意单字节变化都会改变哈希
        b[0] = 2;
        assert_ne!(content_hash(&a), content_hash(&b));
        b = a.clone();
        b[4095] = 9;
        assert_ne!(content_hash(&a), content_hash(&b));
        // 非 8 字节对齐的长度
        assert_ne!(content_hash(&[1, 2, 3]), content_hash(&[1, 2, 4]));
        assert_eq!(content_hash(&[]), content_hash(&[]));
        assert_ne!(content_hash(&[]), content_hash(&[0]));
        // 尾部余数字节参与计算
        let x = [1u8, 2, 3, 4, 5, 6, 7, 8, 9];
        let mut y = x;
        y[8] = 10;
        assert_ne!(content_hash(&x), content_hash(&y));
    }

    #[test]
    fn 客户端名称清理规则() {
        let peer: SocketAddr = "192.168.1.8:5000".parse().unwrap();
        assert_eq!(sanitize_client_name("  Alice PC  ", peer), "Alice PC");
        assert_eq!(sanitize_client_name("", peer), "192.168.1.8");
        assert_eq!(sanitize_client_name("   \n\t ", peer), "192.168.1.8");
        assert_eq!(sanitize_client_name("a\u{0007}b", peer), "ab");
        let long = "x".repeat(100);
        assert_eq!(sanitize_client_name(&long, peer).len(), 48);
    }

    #[test]
    fn 毫秒时间戳可用() {
        let t = now_ms();
        assert!(t > 1_700_000_000_000, "系统时间异常: {t}");
    }

    #[test]
    fn 可打断睡眠及时响应停止信号() {
        let stop = AtomicBool::new(true);
        let start = Instant::now();
        sleep_interruptible(Duration::from_secs(5), &stop);
        assert!(start.elapsed() < Duration::from_millis(200));

        let stop = AtomicBool::new(false);
        let start = Instant::now();
        sleep_interruptible(Duration::from_millis(60), &stop);
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(55), "睡眠时间不足: {elapsed:?}");
        assert!(elapsed < Duration::from_millis(500));
    }

    #[test]
    fn 推流控制参数夹紧() {
        let c = StreamControl::new(0, 0);
        assert_eq!(c.fps.load(Ordering::Relaxed), 1);
        assert_eq!(c.quality.load(Ordering::Relaxed), 10);
        let c = StreamControl::new(200, 255);
        assert_eq!(c.fps.load(Ordering::Relaxed), 60);
        assert_eq!(c.quality.load(Ordering::Relaxed), 95);
    }
}