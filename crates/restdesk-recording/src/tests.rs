use super::*;
use std::io::Cursor;

/// 等待后台录制线程至少创建/收尾出 `expected` 个 AVI 文件，避免异步队列未处理就睡眠计时
/// 导致刚打开的文件在收尾时因实际存在时间不足 1 秒被删除（高负载并行测试下会偶发）。
fn wait_avi_files(dir: &std::path::Path, expected: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let count = std::fs::read_dir(dir)
            .map(|it| {
                it.filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().is_some_and(|ext| ext == "avi"))
                    .count()
            })
            .unwrap_or(0);
        if count >= expected {
            return;
        }
        if std::time::Instant::now() >= deadline {
            panic!("等待录制文件超时：期望至少 {expected} 个 AVI，实际 {count} 个");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn jpeg(len: usize, fill: u8) -> Vec<u8> {
    assert!(len >= 4);
    let mut v = vec![fill; len];
    v[0] = 0xFF;
    v[1] = 0xD8;
    v[2] = 0xFF;
    v[3] = 0xD9;
    v
}

fn owned(ts_ms: u32, width: u16, height: u16, jpeg: Vec<u8>) -> OwnedVideoFrame {
    OwnedVideoFrame {
        seq: ts_ms + 1,
        ts_ms,
        width,
        height,
        codec: restdesk_protocol::VideoCodecKind::Jpeg,
        data: jpeg,
        rgb: None,
        chroma_444: false,
    }
}

fn u16_at(buf: &[u8], pos: usize) -> u16 {
    u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap())
}

fn u32_at(buf: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap())
}

fn i32_at(buf: &[u8], pos: usize) -> i32 {
    i32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap())
}

/// 在 list 的数据区中按块遍历，返回指定四字符码块的 (数据起始位置, 数据长度)。
fn find_chunk(buf: &[u8], mut pos: usize, end: usize, id: &[u8; 4]) -> (usize, usize) {
    while pos + 8 <= end {
        let cid = &buf[pos..pos + 4];
        let size = u32_at(buf, pos + 4) as usize;
        if cid == id {
            return (pos + 8, size);
        }
        pos += 8 + size + (size & 1);
    }
    panic!("未找到块 {:?}", String::from_utf8_lossy(id));
}

fn find_list(buf: &[u8], mut pos: usize, end: usize, list_type: &[u8; 4]) -> usize {
    while pos + 8 <= end {
        let size = u32_at(buf, pos + 4) as usize;
        if &buf[pos..pos + 4] == b"LIST" && pos + 12 <= end {
            let kind = &buf[pos + 8..pos + 12];
            if kind == list_type {
                return pos;
            }
        }
        pos += 8 + size + (size & 1);
    }
    panic!("未找到列表 {:?}", String::from_utf8_lossy(list_type));
}

/// 解析出的 AVI 结构摘要（用于断言写入器输出）。
#[derive(Debug)]
struct ParsedAvi {
    width: u32,
    height: u32,
    frames: u32,
    us_per_frame: u32,
    scale: u32,
    rate: u32,
    chunk_count: usize,
    index_offsets: Vec<u32>,
    index_sizes: Vec<u32>,
}

fn parse_avi(buf: &[u8]) -> ParsedAvi {
    assert!(buf.len() >= 12);
    assert_eq!(&buf[0..4], b"RIFF");
    assert_eq!(u32_at(buf, 4) as usize, buf.len() - 8);
    assert_eq!(&buf[8..12], b"AVI ");

    let hdrl = find_list(buf, 12, buf.len(), b"hdrl");
    let hdrl_size = u32_at(buf, hdrl + 4) as usize;
    let hdrl_data_start = hdrl + 12;
    let hdrl_end = hdrl_data_start + hdrl_size - 4;

    let (avih, avih_size) = find_chunk(buf, hdrl_data_start, hdrl_end, b"avih");
    assert_eq!(avih_size, 56);
    let width = u32_at(buf, avih + 32);
    let height = u32_at(buf, avih + 36);
    let frames = u32_at(buf, avih + 16);
    let us_per_frame = u32_at(buf, avih);
    assert_eq!(
        u32_at(buf, avih + 12) & 0x10,
        0x10,
        "应带 AVIF_HASINDEX 标志"
    );
    assert_eq!(u32_at(buf, avih + 24), 1, "视频流数量应为 1");

    let strl = find_list(buf, hdrl_data_start, hdrl_end, b"strl");
    let strl_size = u32_at(buf, strl + 4) as usize;
    let strl_data_start = strl + 12;
    let strl_end = strl_data_start + strl_size - 4;
    let (strh, strh_size) = find_chunk(buf, strl_data_start, strl_end, b"strh");
    assert_eq!(strh_size, 56);
    assert_eq!(&buf[strh..strh + 4], b"vids");
    assert_eq!(&buf[strh + 4..strh + 8], b"MJPG");
    let scale = u32_at(buf, strh + 20);
    let rate = u32_at(buf, strh + 24);
    assert_eq!(u32_at(buf, strh + 32), frames);
    assert_eq!(u16_at(buf, strh + 52) as u32, width.min(i16::MAX as u32));
    assert_eq!(u16_at(buf, strh + 54) as u32, height.min(i16::MAX as u32));

    let (strf, strf_size) = find_chunk(buf, strl_data_start, strl_end, b"strf");
    assert_eq!(strf_size, 40);
    assert_eq!(u32_at(buf, strf), 40);
    assert_eq!(i32_at(buf, strf + 4) as u32, width);
    assert_eq!(i32_at(buf, strf + 8) as u32, height);
    assert_eq!(u16_at(buf, strf + 12), 1);
    assert_eq!(u16_at(buf, strf + 14), 24);
    assert_eq!(&buf[strf + 16..strf + 20], b"MJPG");

    let movi = find_list(buf, 12, buf.len(), b"movi");
    let movi_size = u32_at(buf, movi + 4) as usize;
    let movi_fourcc_pos = movi + 8;
    let mut pos = movi + 12;
    let movi_end = movi + 8 + movi_size;
    let mut chunk_count = 0;
    while pos + 8 <= movi_end {
        assert_eq!(&buf[pos..pos + 4], b"00dc");
        let size = u32_at(buf, pos + 4) as usize;
        pos += 8 + size + (size & 1);
        chunk_count += 1;
    }
    assert_eq!(pos, movi_end, "movi 块应完整对齐到列表末尾");
    assert_eq!(&buf[movi_end..movi_end + 4], b"idx1");

    let idx_size = u32_at(buf, movi_end + 4) as usize;
    assert_eq!(idx_size % 16, 0);
    let mut index_offsets = Vec::new();
    let mut index_sizes = Vec::new();
    for i in 0..idx_size / 16 {
        let entry = movi_end + 8 + i * 16;
        assert_eq!(&buf[entry..entry + 4], b"00dc");
        assert_eq!(u32_at(buf, entry + 4), 0x10);
        let offset = u32_at(buf, entry + 8);
        let size = u32_at(buf, entry + 12);
        let chunk = movi_fourcc_pos + offset as usize;
        assert_eq!(&buf[chunk..chunk + 4], b"00dc", "索引偏移应指向数据块");
        assert_eq!(u32_at(buf, chunk + 4), size);
        index_offsets.push(offset);
        index_sizes.push(size);
    }
    assert_eq!(movi_end + 8 + idx_size, buf.len());

    ParsedAvi {
        width,
        height,
        frames,
        us_per_frame,
        scale,
        rate,
        chunk_count,
        index_offsets,
        index_sizes,
    }
}

#[test]
fn 写入两帧并收尾后文件结构与索引正确() {
    let mut writer = MjpegAviWriter::new(Cursor::new(Vec::new()), 640, 480).unwrap();
    let f1 = jpeg(5, 0x11); // 奇数长度，验证块填充
    let f2 = jpeg(8, 0x22);
    writer.write_frame(0, &f1).unwrap();
    writer.write_frame(100, &f2).unwrap();
    assert_eq!(writer.frame_count(), 2);
    assert_eq!(writer.last_ts_ms(), Some(100));
    let (cursor, summary) = writer.finish().unwrap();
    let buf = cursor.into_inner();

    assert_eq!(summary.frames, 2);
    assert_eq!(summary.duration_ms, 200);
    assert_eq!(summary.bytes, buf.len() as u64);

    let avi = parse_avi(&buf);
    assert_eq!(avi.width, 640);
    assert_eq!(avi.height, 480);
    assert_eq!(avi.frames, 2);
    assert_eq!(avi.us_per_frame, 100_000);
    assert_eq!(avi.scale, 200);
    assert_eq!(avi.rate, 2000);
    assert_eq!(avi.chunk_count, 2);
    assert_eq!(avi.index_offsets, vec![4, 18]);
    assert_eq!(avi.index_sizes, vec![5, 8]);

    // 验证 movi 中帧数据与偶数对齐填充
    let movi = find_list(&buf, 12, buf.len(), b"movi");
    let first = movi + 12;
    assert_eq!(&buf[first + 8..first + 13], &f1[..]);
    assert_eq!(buf[first + 13], 0, "奇数长度的块应填充 0 字节");
    let second = first + 8 + 6;
    assert_eq!(&buf[second + 8..second + 16], &f2[..]);
}

#[test]
fn 单帧按默认间隔收尾且空写入器可收尾() {
    let mut writer = MjpegAviWriter::new(Cursor::new(Vec::new()), 100, 80).unwrap();
    writer.write_frame(0, &jpeg(4, 0x33)).unwrap();
    let (cursor, summary) = writer.finish().unwrap();
    assert_eq!(summary.frames, 1);
    assert_eq!(summary.duration_ms, 33);
    let avi = parse_avi(&cursor.into_inner());
    assert_eq!(avi.us_per_frame, 33_000);
    assert_eq!(avi.scale, 33);
    assert_eq!(avi.rate, 1000);

    let writer = MjpegAviWriter::new(Cursor::new(Vec::new()), 40, 30).unwrap();
    let (cursor, summary) = writer.finish().unwrap();
    assert_eq!(summary.frames, 0);
    let avi = parse_avi(&cursor.into_inner());
    assert_eq!(avi.chunk_count, 0);
}

#[test]
fn 非法帧与时间戳回退会被拒绝且不破坏已有帧() {
    let mut writer = MjpegAviWriter::new(Cursor::new(Vec::new()), 64, 48).unwrap();
    assert!(matches!(
        writer.write_frame(0, &[0x00, 0x01, 0x02, 0x03]),
        Err(AviError::InvalidFrame(_))
    ));
    assert!(matches!(
        MjpegAviWriter::new(Cursor::new(Vec::new()), 0, 48),
        Err(AviError::InvalidFrame(_))
    ));
    writer.write_frame(100, &jpeg(6, 0x44)).unwrap();
    assert!(matches!(
        writer.write_frame(50, &jpeg(6, 0x55)),
        Err(AviError::TimestampWentBack)
    ));
    assert_eq!(writer.frame_count(), 1);
    assert_eq!(writer.last_ts_ms(), Some(100));
    // 相同时间戳允许（静态画面可能复用时间戳）
    writer.write_frame(100, &jpeg(6, 0x66)).unwrap();
    let (cursor, summary) = writer.finish().unwrap();
    assert_eq!(summary.frames, 2);
    // 两帧时间戳相同（无间隔）时按每帧 33 ms 估算
    assert_eq!(summary.duration_ms, 66);
    let avi = parse_avi(&cursor.into_inner());
    assert_eq!(avi.us_per_frame, 33_000);
}

#[test]
fn 录像文件名遵循_rustdesk_命名并清理非法字符() {
    assert_eq!(
        recording_file_name("12/34:*", 0, "20261226123456789"),
        "outgoing_12_34___20261226123456789_display0_mjpeg.avi"
    );
    let all = recording_file_name("123 456", ALL_DISPLAYS_INDEX, "20261226123456789");
    assert_eq!(
        all,
        "outgoing_123 456_20261226123456789_display_all_mjpeg.avi"
    );
    // 被控端自动录制传入会话使用 incoming_ 前缀（对应 RustDesk 服务端录制）
    let incoming = recording_file_name_for(
        RecordingDirection::Incoming,
        "123456789",
        1,
        "20261226123456789",
    );
    assert_eq!(
        incoming,
        "incoming_123456789_20261226123456789_display1_mjpeg.avi"
    );
    let incoming_all = recording_file_name_for(
        RecordingDirection::Incoming,
        "12/34",
        ALL_DISPLAYS_INDEX,
        "20261226123456789",
    );
    assert_eq!(
        incoming_all,
        "incoming_12_34_20261226123456789_display_all_mjpeg.avi"
    );
    assert_eq!(numbered_file_name("a.avi", 0), "a.avi");
    assert_eq!(numbered_file_name("a.avi", 2), "a_2.avi");
    assert!(!sanitize_filename_component("a\nb\tc").contains('\n'));
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "restdesk-recording-{}-{}-{}",
            std::process::id(),
            tag,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn 后台录制在切换显示器分辨率及时间戳回退时拆分文件() {
    let tmp = TempDir::new("rotate");
    let switch = RecorderSwitch::new();
    switch
        .start(
            tmp.0.clone(),
            "123456789".to_string(),
            RecordingDirection::Outgoing,
        )
        .unwrap();
    assert!(switch.is_recording());
    // 重复开始应被拒绝
    assert!(
        switch
            .start(
                tmp.0.clone(),
                "123456789".to_string(),
                RecordingDirection::Outgoing
            )
            .is_err()
    );

    // 同一显示器同分辨率两帧
    switch.write_frame(&owned(0, 100, 80, jpeg(10, 1)), 0);
    switch.write_frame(&owned(40, 100, 80, jpeg(12, 2)), 0);
    // 遵循 RustDesk MIN_SECS=1：每个分段文件需持续满 1 秒才会保留；
    // 先等录制线程真正创建文件再计时，避免并行测试抢占线程导致存在时间被误算。
    wait_avi_files(&tmp.0, 1);
    std::thread::sleep(std::time::Duration::from_millis(1250));
    // 分辨率变化 → 另起文件
    switch.write_frame(&owned(50, 200, 160, jpeg(14, 3)), 0);
    wait_avi_files(&tmp.0, 2);
    std::thread::sleep(std::time::Duration::from_millis(1250));
    // 显示器切换 → 另起文件
    switch.write_frame(&owned(60, 200, 160, jpeg(16, 4)), 1);
    wait_avi_files(&tmp.0, 3);
    std::thread::sleep(std::time::Duration::from_millis(1250));
    // 非法帧被跳过并记录错误
    switch.write_frame(&owned(70, 200, 160, vec![0, 1, 2, 3]), 1);
    // 时间戳回退 → 另起文件
    switch.write_frame(&owned(30, 200, 160, jpeg(18, 5)), 1);
    wait_avi_files(&tmp.0, 4);
    std::thread::sleep(std::time::Duration::from_millis(1250));

    let summary = switch.stop().unwrap();
    assert!(!switch.is_recording());
    assert!(switch.stop().is_err());
    assert_eq!(summary.frames, 5);
    assert_eq!(
        summary.files.len(),
        4,
        "应按分辨率/显示器/时间戳回退拆成 4 个文件"
    );
    assert_eq!(summary.errors.len(), 1);
    assert!(summary.errors[0].contains("JPEG"));
    assert_eq!(summary.duration_ms, 80 + 33 + 33 + 33);

    let mut names: Vec<String> = summary
        .files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    names.sort();
    assert_eq!(names.len(), 4);
    assert!(names.iter().all(|n| n.starts_with("outgoing_123456789_")));
    assert!(names.iter().all(|n| n.ends_with("_mjpeg.avi")));
    let display0: Vec<_> = names.iter().filter(|n| n.contains("_display0_")).collect();
    let display1: Vec<_> = names.iter().filter(|n| n.contains("_display1_")).collect();
    assert_eq!(display0.len(), 2);
    assert_eq!(display1.len(), 2);

    // 逐个解析输出文件，验证尺寸与帧数
    let mut dims: Vec<(u32, u32, u32)> = Vec::new();
    for path in &summary.files {
        let buf = std::fs::read(path).unwrap();
        let avi = parse_avi(&buf);
        dims.push((avi.width, avi.height, avi.frames));
    }
    dims.sort();
    assert_eq!(
        dims,
        vec![(100, 80, 2), (200, 160, 1), (200, 160, 1), (200, 160, 1)]
    );
}

#[test]
fn 开始后未收到画面就停止不会留下空文件() {
    let tmp = TempDir::new("empty");
    let switch = RecorderSwitch::new();
    switch
        .start(
            tmp.0.clone(),
            "999".to_string(),
            RecordingDirection::Outgoing,
        )
        .unwrap();
    let summary = switch.stop().unwrap();
    assert!(summary.files.is_empty());
    assert_eq!(summary.frames, 0);
    let entries = std::fs::read_dir(&tmp.0).unwrap().count();
    assert_eq!(entries, 0);
}

#[test]
fn 不可写的录像目录在开始时返回错误() {
    // 用一个普通文件充当目录，create_dir_all 必然失败
    let tmp = TempDir::new("bad-dir");
    std::fs::create_dir_all(&tmp.0).unwrap();
    let file = tmp.0.join("not-a-dir");
    std::fs::write(&file, b"x").unwrap();
    let switch = RecorderSwitch::new();
    let err = switch
        .start(file, "1".to_string(), RecordingDirection::Outgoing)
        .unwrap_err();
    assert!(err.contains("创建录像目录失败"));
    assert!(!switch.is_recording());
}

#[test]
fn 被控端传入方向录制写出_incoming_前缀文件并可使用原始帧写入() {
    let tmp = TempDir::new("incoming");
    let switch = RecorderSwitch::new();
    switch
        .start(
            tmp.0.clone(),
            "123456789".to_string(),
            RecordingDirection::Incoming,
        )
        .unwrap();
    // 推流线程使用原始 JPEG 字节投递，无需构造 OwnedVideoFrame
    let frame = jpeg(12, 5);
    switch.write_frame_data(0, 80, 60, 2, &frame);
    switch.write_frame_data(33, 80, 60, 2, &frame);
    wait_avi_files(&tmp.0, 1);
    std::thread::sleep(std::time::Duration::from_millis(1250));
    let summary = switch.stop().unwrap();
    assert_eq!(summary.frames, 2);
    assert_eq!(summary.files.len(), 1);
    assert!(summary.errors.is_empty());
    let name = summary.files[0]
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(name.starts_with("incoming_123456789_"), "文件名: {name}");
    assert!(name.contains("_display2_"), "文件名: {name}");
    assert!(name.ends_with("_mjpeg.avi"), "文件名: {name}");
    let bytes = std::fs::read(&summary.files[0]).unwrap();
    assert_eq!(&bytes[0..4], b"RIFF");
    assert_eq!(&bytes[8..12], b"AVI ");
}

#[test]
fn 不足一秒的录像在停止时自动删除() {
    let tmp = TempDir::new("short");
    let switch = RecorderSwitch::new();
    switch
        .start(
            tmp.0.clone(),
            "123456789".to_string(),
            RecordingDirection::Outgoing,
        )
        .unwrap();
    switch.write_frame_data(0, 80, 60, 0, &jpeg(12, 1));
    // 立即停止：写入器存在时间不足 MIN_RECORDING_SECS，收尾后文件应被删除
    let summary = switch.stop().unwrap();
    assert_eq!(summary.frames, 1);
    assert!(summary.files.is_empty(), "不足 1 秒的录像不应记入保存列表");
    assert_eq!(summary.duration_ms, 0);
    let avi_count = std::fs::read_dir(&tmp.0)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "avi"))
        .count();
    assert_eq!(avi_count, 0, "不足 1 秒的录像文件应已删除");
}

#[test]
fn 硬件编码帧在录制开启时自动转成jpeg写入录像() {
    let tmp = TempDir::new("hw-rgb");
    let switch = RecorderSwitch::new();
    // 未开启录制时投递硬件帧不应产生任何文件
    let rgb: Vec<u8> = (0..16 * 8 * 3).map(|i| (i * 7) as u8).collect();
    let hw_frame = OwnedVideoFrame {
        seq: 1,
        ts_ms: 0,
        width: 16,
        height: 8,
        codec: restdesk_protocol::VideoCodecKind::H264,
        data: vec![0, 0, 0, 1, 0x27],
        rgb: Some(rgb.clone()),
        chroma_444: false,
    };
    switch.write_frame(&hw_frame, 0);
    assert!(!switch.is_recording());

    switch
        .start(
            tmp.0.clone(),
            "123456789".to_string(),
            RecordingDirection::Outgoing,
        )
        .unwrap();
    switch.write_frame(&hw_frame, 0);
    let mut second = hw_frame.clone();
    second.seq = 2;
    second.ts_ms = 33;
    switch.write_frame(&second, 0);
    wait_avi_files(&tmp.0, 1);
    std::thread::sleep(std::time::Duration::from_millis(1250));
    let summary = switch.stop().unwrap();
    assert_eq!(summary.frames, 2);
    assert_eq!(summary.files.len(), 1);
    assert!(summary.errors.is_empty(), "错误: {:?}", summary.errors);
    let bytes = std::fs::read(&summary.files[0]).unwrap();
    let has_jpeg_soi = bytes.windows(2).any(|w| w == [0xFF, 0xD8]);
    let has_jpeg_eoi = bytes.windows(2).any(|w| w == [0xFF, 0xD9]);
    assert!(
        has_jpeg_soi && has_jpeg_eoi,
        "RGB 帧应转码为完整 JPEG 写入 AVI"
    );
}
