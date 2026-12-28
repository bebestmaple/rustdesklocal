//! 大剪贴板分块传输的公共协议与重组状态机。
//!
//! 参照 RustDesk 支持大体积剪贴板数据的目标，结合本项目单帧 16 MiB 上限，
//! 把超过单帧安全阈值的纯文本 / 富文本剪贴板负载拆成有序块（`ClipboardChunk` 帧），
//! 由对端在内存中按顺序重组后再按原消息结构解析；单块与总大小均有明确上限，
//! 避免为了大剪贴板直接放大单帧上限而引入恶意帧内存风险。

use crate::frame::MAX_FRAME_LEN;

/// 单个分块承载的最大数据字节数（1 MiB）。
pub const MAX_CLIPBOARD_CHUNK_DATA: usize = 1024 * 1024;
/// 重组后剪贴板负载的最大字节数（64 MiB）。
pub const MAX_CLIPBOARD_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// 一次分块传输最多允许的块数。
pub const MAX_CLIPBOARD_CHUNKS: usize =
    MAX_CLIPBOARD_TOTAL_BYTES.div_ceil(MAX_CLIPBOARD_CHUNK_DATA);
/// 分块二进制帧头长度：`id(4,BE) + seq(4,BE) + total(4,BE) + kind(1)`。
pub const CLIPBOARD_CHUNK_HEADER_LEN: usize = 13;
/// 超过该长度（留 1 KiB 余量）的控制消息负载改用分块传输，否则继续走原有单帧消息。
pub const CLIPBOARD_SINGLE_FRAME_THRESHOLD: usize = MAX_FRAME_LEN - 1024;

/// 分块承载的剪贴板消息类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ClipboardChunkKind {
    /// `ClipboardMsg`（纯文本 protobuf 负载）
    Text = 0,
    /// `ClipboardRichMsg`（HTML/RTF/SVG/Excel XML protobuf 负载）
    Rich = 1,
    /// `MultiClipboardsMsg`（同时携带多种格式的剪贴板 protobuf 负载）
    Multi = 2,
}

impl ClipboardChunkKind {
    /// 从线上字节还原消息类型，未知值返回 `None`。
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Text),
            1 => Some(Self::Rich),
            2 => Some(Self::Multi),
            _ => None,
        }
    }

    /// 转为线上字节。
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// 一次剪贴板负载的发送形态：小负载保持单帧，大负载拆分为分块负载。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardTransfer {
    /// 未超过单帧阈值，直接写入原有 `Clipboard` / `ClipboardRich` 帧。
    Single(Vec<u8>),
    /// 超过单帧阈值，按顺序写入多个 `ClipboardChunk` 帧负载。
    Chunks(Vec<Vec<u8>>),
}

/// 解析后的单个分块（借用负载切片）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardChunk<'a> {
    pub id: u32,
    pub seq: u32,
    pub total: u32,
    pub kind: ClipboardChunkKind,
    pub data: &'a [u8],
}

/// 根据负载大小选择单帧或分块传输。
///
/// 超过 [`MAX_CLIPBOARD_TOTAL_BYTES`] 时返回中文错误说明，由调用方上报/记录。
pub fn encode_clipboard_transfer(
    payload: &[u8],
    kind: ClipboardChunkKind,
    id: u32,
) -> Result<ClipboardTransfer, String> {
    if payload.is_empty() {
        return Err("剪贴板负载为空".to_string());
    }
    if payload.len() > MAX_CLIPBOARD_TOTAL_BYTES {
        return Err(format!(
            "剪贴板内容过大（{} 字节，上限 {} 字节）",
            payload.len(),
            MAX_CLIPBOARD_TOTAL_BYTES
        ));
    }
    if payload.len() <= CLIPBOARD_SINGLE_FRAME_THRESHOLD {
        return Ok(ClipboardTransfer::Single(payload.to_vec()));
    }
    encode_clipboard_chunks(payload, kind, id).map(ClipboardTransfer::Chunks)
}

/// 把任意大小（不超过上限）的负载编码为按序号排列的分块负载。
///
/// 除最后一块外，每块数据长度固定为 [`MAX_CLIPBOARD_CHUNK_DATA`]。
pub fn encode_clipboard_chunks(
    payload: &[u8],
    kind: ClipboardChunkKind,
    id: u32,
) -> Result<Vec<Vec<u8>>, String> {
    if payload.is_empty() {
        return Err("剪贴板负载为空".to_string());
    }
    if payload.len() > MAX_CLIPBOARD_TOTAL_BYTES {
        return Err(format!(
            "剪贴板内容过大（{} 字节，上限 {} 字节）",
            payload.len(),
            MAX_CLIPBOARD_TOTAL_BYTES
        ));
    }
    let total = payload.len().div_ceil(MAX_CLIPBOARD_CHUNK_DATA);
    if total > MAX_CLIPBOARD_CHUNKS {
        return Err(format!(
            "剪贴板分块数过多（{total} 块，上限 {MAX_CLIPBOARD_CHUNKS} 块）"
        ));
    }
    let mut out = Vec::with_capacity(total);
    for (seq, chunk) in payload.chunks(MAX_CLIPBOARD_CHUNK_DATA).enumerate() {
        let mut buf = Vec::with_capacity(CLIPBOARD_CHUNK_HEADER_LEN + chunk.len());
        buf.extend_from_slice(&id.to_be_bytes());
        buf.extend_from_slice(&(seq as u32).to_be_bytes());
        buf.extend_from_slice(&(total as u32).to_be_bytes());
        buf.push(kind.as_u8());
        buf.extend_from_slice(chunk);
        out.push(buf);
    }
    Ok(out)
}

/// 解析并校验单个 `ClipboardChunk` 帧负载。
pub fn decode_clipboard_chunk(payload: &[u8]) -> Result<ClipboardChunk<'_>, String> {
    if payload.len() <= CLIPBOARD_CHUNK_HEADER_LEN {
        return Err("剪贴板分块负载过短".to_string());
    }
    let id = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let seq = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
    let total = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]);
    let kind = ClipboardChunkKind::from_u8(payload[12])
        .ok_or_else(|| format!("未知的剪贴板分块类型: {}", payload[12]))?;
    let data = &payload[CLIPBOARD_CHUNK_HEADER_LEN..];
    if total == 0 || total as usize > MAX_CLIPBOARD_CHUNKS {
        return Err(format!("非法的剪贴板分块总数: {total}"));
    }
    if seq >= total {
        return Err(format!("剪贴板分块序号越界: {seq}/{total}"));
    }
    if data.is_empty() || data.len() > MAX_CLIPBOARD_CHUNK_DATA {
        return Err(format!("非法的剪贴板分块长度: {}", data.len()));
    }
    if seq + 1 < total && data.len() != MAX_CLIPBOARD_CHUNK_DATA {
        return Err(format!("非末尾剪贴板分块长度不足: {}", data.len()));
    }
    Ok(ClipboardChunk {
        id,
        seq,
        total,
        kind,
        data,
    })
}

#[derive(Debug)]
struct PendingClipboard {
    id: u32,
    seq: u32,
    total: u32,
    kind: ClipboardChunkKind,
    data: Vec<u8>,
}

/// 接收端剪贴板分块重组状态机（同一方向同一时刻只允许一个传输）。
#[derive(Debug, Default)]
pub struct ClipboardChunkReassembler {
    pending: Option<PendingClipboard>,
}

impl ClipboardChunkReassembler {
    /// 创建空的重组器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前是否正在接收一组未完成的分块。
    pub fn is_receiving(&self) -> bool {
        self.pending.is_some()
    }

    /// 丢弃未完成的分块（权限关闭、切换内容或解析失败时调用）。
    pub fn reset(&mut self) {
        self.pending = None;
    }

    /// 接收一个分块负载。
    ///
    /// - 返回 `Ok(None)` 表示已接收但尚未拼完；
    /// - 返回 `Ok(Some((kind, data)))` 表示一组分块已完成，`data` 为完整控制消息负载；
    /// - 返回 `Err(说明)` 表示分块非法或乱序，同时已丢弃当前未完成状态；
    ///   调用方可记录日志并继续等待下一组从 `seq = 0` 开始的分块。
    pub fn accept(
        &mut self,
        payload: &[u8],
    ) -> Result<Option<(ClipboardChunkKind, Vec<u8>)>, String> {
        let chunk = match decode_clipboard_chunk(payload) {
            Ok(chunk) => chunk,
            Err(e) => {
                self.pending = None;
                return Err(e);
            }
        };
        if chunk.seq == 0 {
            let mut data = Vec::new();
            if chunk.data.len() > MAX_CLIPBOARD_TOTAL_BYTES {
                return Err("剪贴板分块超过总大小上限".to_string());
            }
            data.extend_from_slice(chunk.data);
            if chunk.total == 1 {
                self.pending = None;
                return Ok(Some((chunk.kind, data)));
            }
            self.pending = Some(PendingClipboard {
                id: chunk.id,
                seq: 1,
                total: chunk.total,
                kind: chunk.kind,
                data,
            });
            return Ok(None);
        }

        let Some(pending) = self.pending.as_mut() else {
            return Err("收到缺少起始块的剪贴板分块".to_string());
        };
        if pending.id != chunk.id
            || pending.kind != chunk.kind
            || pending.total != chunk.total
            || pending.seq != chunk.seq
        {
            self.pending = None;
            return Err("剪贴板分块的编号、类型或顺序不匹配".to_string());
        }
        if pending.data.len().saturating_add(chunk.data.len()) > MAX_CLIPBOARD_TOTAL_BYTES {
            self.pending = None;
            return Err("剪贴板分块重组超过总大小上限".to_string());
        }
        pending.data.extend_from_slice(chunk.data);
        pending.seq += 1;
        if pending.seq == pending.total {
            let done = self.pending.take().expect("上面已确认存在未完成分块");
            Ok(Some((done.kind, done.data)))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 小负载走单帧大负载按块拆分并可完整重组() {
        let small = b"{\"text\":\"hello\"}";
        assert_eq!(
            encode_clipboard_transfer(small, ClipboardChunkKind::Text, 1).unwrap(),
            ClipboardTransfer::Single(small.to_vec())
        );

        let payload: Vec<u8> = (0..(MAX_CLIPBOARD_CHUNK_DATA * 2 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let chunks = encode_clipboard_chunks(&payload, ClipboardChunkKind::Rich, 7).unwrap();
        assert_eq!(chunks.len(), 3);
        assert_eq!(
            decode_clipboard_chunk(&chunks[0]).unwrap().data.len(),
            MAX_CLIPBOARD_CHUNK_DATA
        );
        assert_eq!(decode_clipboard_chunk(&chunks[2]).unwrap().data.len(), 123);

        let mut reassembler = ClipboardChunkReassembler::new();
        let mut done = None;
        for (i, chunk) in chunks.iter().enumerate() {
            let res = reassembler.accept(chunk).unwrap();
            if i + 1 < chunks.len() {
                assert!(res.is_none());
                assert!(reassembler.is_receiving());
            } else {
                done = res;
            }
        }
        let (kind, data) = done.expect("最后一块应完成重组");
        assert_eq!(kind, ClipboardChunkKind::Rich);
        assert_eq!(data, payload);
        assert!(!reassembler.is_receiving());
    }

    #[test]
    fn 大文本负载选择分块传输() {
        let payload = vec![b'a'; CLIPBOARD_SINGLE_FRAME_THRESHOLD + 1];
        let transfer = encode_clipboard_transfer(&payload, ClipboardChunkKind::Text, 9).unwrap();
        let ClipboardTransfer::Chunks(chunks) = transfer else {
            panic!("超过单帧阈值应走分块传输");
        };
        assert_eq!(
            chunks.len(),
            payload.len().div_ceil(MAX_CLIPBOARD_CHUNK_DATA)
        );
        assert!(chunks.len() > 1);
        let mut reassembler = ClipboardChunkReassembler::new();
        let mut done = None;
        for chunk in &chunks {
            done = reassembler.accept(chunk).unwrap();
        }
        let (kind, data) = done.expect("最后一块应完成重组");
        assert_eq!(kind, ClipboardChunkKind::Text);
        assert_eq!(data, payload);
    }

    #[test]
    fn 分块总大小与块数超限被拒绝() {
        let too_big = vec![0u8; MAX_CLIPBOARD_TOTAL_BYTES + 1];
        let err = encode_clipboard_transfer(&too_big, ClipboardChunkKind::Text, 1).unwrap_err();
        assert!(err.contains("剪贴板内容过大"), "err={err}");
        let err = encode_clipboard_chunks(&[], ClipboardChunkKind::Text, 1).unwrap_err();
        assert!(err.contains("剪贴板负载为空"), "err={err}");
    }

    #[test]
    fn 乱序缺块与非法分块头被拒绝且清空状态() {
        let payload: Vec<u8> = (0..(MAX_CLIPBOARD_CHUNK_DATA * 2 + 10))
            .map(|i| (i % 255) as u8)
            .collect();
        let chunks = encode_clipboard_chunks(&payload, ClipboardChunkKind::Text, 3).unwrap();
        assert_eq!(chunks.len(), 3);
        let mut reassembler = ClipboardChunkReassembler::new();
        assert!(reassembler.accept(&chunks[0]).unwrap().is_none());
        // 跳过第 1 块直接收到第 2 块（序号不连续）
        assert!(reassembler.accept(&chunks[2]).is_err());
        assert!(!reassembler.is_receiving());
        // 缺少起始块
        assert!(reassembler.accept(&chunks[1]).is_err());

        // 非法短负载、未知类型与越界序号
        assert!(decode_clipboard_chunk(b"short").is_err());
        let mut bad = chunks[0].clone();
        bad[12] = 9;
        assert!(decode_clipboard_chunk(&bad).is_err());
        let mut bad = chunks[0].clone();
        bad[4..8].copy_from_slice(&9u32.to_be_bytes());
        assert!(decode_clipboard_chunk(&bad).is_err());
        // 非末尾块长度不足
        let mut bad = chunks[0].clone();
        bad.truncate(CLIPBOARD_CHUNK_HEADER_LEN + 10);
        assert!(decode_clipboard_chunk(&bad).is_err());
    }

    #[test]
    fn 新起始块覆盖未完成旧传输() {
        let payload: Vec<u8> = (0..(MAX_CLIPBOARD_CHUNK_DATA + 10))
            .map(|i| (i % 255) as u8)
            .collect();
        let first = encode_clipboard_chunks(&payload, ClipboardChunkKind::Text, 1).unwrap();
        let second = encode_clipboard_chunks(b"small-second", ClipboardChunkKind::Rich, 2).unwrap();
        assert_eq!(second.len(), 1);
        let mut reassembler = ClipboardChunkReassembler::new();
        assert!(reassembler.accept(&first[0]).unwrap().is_none());
        // 新传输从 seq=0 开始，应覆盖旧状态
        let done = reassembler.accept(&second[0]).unwrap().unwrap();
        assert_eq!(done.0, ClipboardChunkKind::Rich);
        assert_eq!(done.1, b"small-second");
    }
}
