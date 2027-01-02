use super::view::remote_cursor_rect;
use super::*;
use egui::pos2;

fn canvas() -> Rect {
    Rect::from_min_size(pos2(0.0, 0.0), egui::vec2(800.0, 600.0))
}

/// 旧测试使用的自适应居中布局快捷方式（等价于自适应 + 自动滚动的默认布局）。
fn fit_rect(canvas: Rect, frame_w: u32, frame_h: u32) -> Rect {
    layout_remote_image(
        canvas,
        frame_w,
        frame_h,
        RemoteViewStyle::Adaptive,
        100,
        RemoteScrollStyle::Auto,
        1.0,
        egui::Vec2::ZERO,
    )
    .0
}

#[test]
fn 画面等比适配并居中() {
    let r = fit_rect(canvas(), 1920, 1080);
    assert!((r.width() - 800.0).abs() < 0.01);
    assert!((r.height() - 450.0).abs() < 0.01);
    assert!((r.center().x - 400.0).abs() < 0.01);
    assert!((r.center().y - 300.0).abs() < 0.01);
    let r = fit_rect(canvas(), 600, 1200);
    assert!((r.height() - 600.0).abs() < 0.01);
    assert!((r.width() - 300.0).abs() < 0.01);
    let r = fit_rect(canvas(), 0, 0);
    assert!(r.width().is_finite() && r.height().is_finite());
}

#[test]
fn 显示样式布局与滚动范围() {
    // 自适应：等比缩放并居中，无溢出
    let (r, max) = layout_remote_image(
        canvas(),
        1920,
        1080,
        RemoteViewStyle::Adaptive,
        100,
        RemoteScrollStyle::Bar,
        2.0,
        egui::vec2(999.0, 999.0),
    );
    assert!((r.width() - 800.0).abs() < 0.01);
    assert!((r.height() - 450.0).abs() < 0.01);
    assert_eq!(max, egui::vec2(0.0, 0.0));

    // 原始比例：远端像素与本机物理像素 1:1，ppp=2 时逻辑尺寸减半
    let (r, max) = layout_remote_image(
        canvas(),
        2000,
        1400,
        RemoteViewStyle::Original,
        100,
        RemoteScrollStyle::Bar,
        2.0,
        egui::vec2(100.0, 50.0),
    );
    assert!((r.width() - 1000.0).abs() < 0.01);
    assert!((r.height() - 700.0).abs() < 0.01);
    assert_eq!(max, egui::vec2(200.0, 100.0));
    // 滚动条/边缘滚动模式：从左上角起按偏移平移
    assert_eq!(r.min, pos2(-100.0, -50.0));

    // 自动模式溢出时居中裁切
    let (r, max) = layout_remote_image(
        canvas(),
        2000,
        1400,
        RemoteViewStyle::Original,
        100,
        RemoteScrollStyle::Auto,
        2.0,
        egui::vec2(100.0, 50.0),
    );
    assert_eq!(r.center(), canvas().center());
    assert_eq!(max, egui::vec2(200.0, 100.0));

    // 原始比例小于画布时居中显示
    let (r, max) = layout_remote_image(
        canvas(),
        400,
        300,
        RemoteViewStyle::Original,
        100,
        RemoteScrollStyle::Bar,
        1.0,
        egui::vec2(100.0, 100.0),
    );
    assert_eq!(r.center(), canvas().center());
    assert_eq!(max, egui::vec2(0.0, 0.0));
}

#[test]
fn 自定义显示比例布局与滑块映射() {
    // 自定义比例按百分比缩放（物理像素 = 远端像素 × 百分比 / 100），溢出时支持滚动范围
    let (r, max) = layout_remote_image(
        canvas(),
        1000,
        800,
        RemoteViewStyle::Custom,
        150,
        RemoteScrollStyle::Bar,
        1.0,
        egui::vec2(999.0, 999.0),
    );
    assert!((r.width() - 1500.0).abs() < 0.01);
    assert!((r.height() - 1200.0).abs() < 0.01);
    assert_eq!(max, egui::vec2(700.0, 600.0));
    assert_eq!(r.min, pos2(-700.0, -600.0));

    // 100% 自定义比例在高 DPI 下与原始比例一致（除以 pixels_per_point）
    let (r, max) = layout_remote_image(
        canvas(),
        1000,
        800,
        RemoteViewStyle::Custom,
        100,
        RemoteScrollStyle::Bar,
        2.0,
        egui::Vec2::ZERO,
    );
    assert!((r.width() - 500.0).abs() < 0.01);
    assert!((r.height() - 400.0).abs() < 0.01);
    assert_eq!(max, egui::vec2(0.0, 0.0));
    assert_eq!(r.center(), canvas().center());

    // 50% 缩小后小于画布，居中显示
    let (r, max) = layout_remote_image(
        canvas(),
        400,
        300,
        RemoteViewStyle::Custom,
        50,
        RemoteScrollStyle::Auto,
        1.0,
        egui::Vec2::ZERO,
    );
    assert!((r.width() - 200.0).abs() < 0.01);
    assert!((r.height() - 150.0).abs() < 0.01);
    assert_eq!(max, egui::vec2(0.0, 0.0));

    // 滑块映射：100% 位于轨道 1/3，前后分段线性映射 5..=100..=1000
    assert_eq!(custom_scale_percent_to_pos(5), 0.0);
    assert!((custom_scale_percent_to_pos(100) - 1.0 / 3.0).abs() < 1e-6);
    assert!((custom_scale_percent_to_pos(1000) - 1.0).abs() < 1e-6);
    assert_eq!(custom_scale_pos_to_percent(0.0), 5);
    assert_eq!(custom_scale_pos_to_percent(1.0), 1000);
    assert_eq!(custom_scale_pos_to_percent(CUSTOM_SCALE_PIVOT_POS), 100);
    assert_eq!(
        custom_scale_pos_to_percent(CUSTOM_SCALE_PIVOT_POS + 0.005),
        100
    );
    assert_eq!(
        custom_scale_pos_to_percent(CUSTOM_SCALE_PIVOT_POS - 0.005),
        100
    );
    assert_eq!(custom_scale_pos_to_percent(-2.0), 5);
    assert_eq!(custom_scale_pos_to_percent(2.0), 1000);
    assert_eq!(custom_scale_pos_to_percent(f32::NAN), 5);
    assert_eq!(clamp_custom_scale_percent(-10), 5);
    assert_eq!(clamp_custom_scale_percent(2000), 1000);
    for percent in [5u16, 20, 50, 100, 150, 250, 500, 800, 1000] {
        let pos = custom_scale_percent_to_pos(percent);
        let back = custom_scale_pos_to_percent(pos);
        assert!(
            back.abs_diff(percent) <= 1,
            "percent={percent} pos={pos} back={back}"
        );
    }
}

#[test]
fn 滚动条轨道滑块与边缘滚动增量() {
    let max = egui::vec2(200.0, 100.0);
    let (v_track, v_thumb, h_track, h_thumb) =
        remote_scrollbar_layout(canvas(), max, egui::vec2(0.0, 0.0)).unwrap();
    assert_eq!(v_track.width(), REMOTE_SCROLLBAR_THICKNESS);
    assert_eq!(h_track.height(), REMOTE_SCROLLBAR_THICKNESS);
    assert_eq!(v_thumb.left(), v_track.left() + 2.0);
    assert_eq!(h_thumb.top(), h_track.top() + 2.0);
    assert_eq!(v_thumb.top(), v_track.top());
    assert_eq!(h_thumb.left(), h_track.left());
    let (_, v_thumb_end, _, h_thumb_end) = remote_scrollbar_layout(canvas(), max, max).unwrap();
    assert!((v_thumb_end.bottom() - v_track.bottom()).abs() < 0.01);
    assert!((h_thumb_end.right() - h_track.right()).abs() < 0.01);
    assert!(remote_scrollbar_layout(canvas(), egui::Vec2::ZERO, egui::Vec2::ZERO).is_none());

    let dt = 1.0 / 60.0;
    let d = edge_scroll_delta(pos2(30.0, 300.0), canvas(), 100.0, dt);
    assert!(d.x < 0.0 && (d.x + 7.0).abs() < 0.01);
    assert!(d.y.abs() < 0.01);
    let d = edge_scroll_delta(pos2(790.0, 590.0), canvas(), 100.0, dt);
    assert!(d.x > 0.0 && d.y > 0.0);
    let d = edge_scroll_delta(pos2(400.0, 300.0), canvas(), 100.0, dt);
    assert_eq!(d, egui::Vec2::ZERO);
}

#[test]
fn 坐标映射到远端像素() {
    let img = fit_rect(canvas(), 1920, 1080);
    assert_eq!(
        map_pos_to_remote(pos2(img.min.x, img.min.y), img, 1920, 1080),
        Some((0, 0))
    );
    let p = pos2(img.max.x - 0.01, img.max.y - 0.01);
    assert_eq!(map_pos_to_remote(p, img, 1920, 1080), Some((1919, 1079)));
    let c = img.center();
    assert_eq!(map_pos_to_remote(c, img, 1920, 1080), Some((960, 540)));
    assert_eq!(map_pos_to_remote(pos2(10.0, 10.0), img, 1920, 1080), None);
    assert_eq!(map_pos_to_remote(img.center(), img, 0, 1080), None);
}

#[test]
fn 画面外位置夹紧到边缘() {
    let img = fit_rect(canvas(), 1920, 1080);
    assert_eq!(
        clamp_remote_pos(pos2(-500.0, -500.0), img, 1920, 1080),
        (0, 0)
    );
    assert_eq!(
        clamp_remote_pos(pos2(9999.0, 9999.0), img, 1920, 1080),
        (1919, 1079)
    );
    assert_eq!(clamp_remote_pos(pos2(1.0, 1.0), img, 0, 0), (0, 0));
}

#[test]
fn 滚轮增量换算为_wheel_delta_倍数() {
    assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Line, 1.0), 120);
    assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Line, -1.0), -120);
    assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Line, 3.0), 360);
    assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Point, 30.0), 120);
    assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Point, 15.0), 60);
    assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Page, -1.0), -360);
    assert_eq!(wheel_to_delta(egui::MouseWheelUnit::Point, 0.5), 2);
}

#[test]
fn 修饰键事件包含四个修饰键状态() {
    let s = ModState {
        ctrl: true,
        shift: true,
        alt: false,
        meta: true,
        alt_right: false,
    };
    assert_eq!(
        s.to_event(),
        InputEvent::Modifiers {
            ctrl: true,
            shift: true,
            alt: false,
            meta: true,
            alt_right: false
        }
    );
    assert_eq!(
        ModState::default().to_event(),
        InputEvent::Modifiers {
            ctrl: false,
            shift: false,
            alt: false,
            meta: false,
            alt_right: false
        }
    );
    // AltGr：Ctrl + 右 Alt 同步为 AltRight
    let altgr = ModState {
        ctrl: true,
        shift: false,
        alt: true,
        meta: false,
        alt_right: true,
    };
    assert_eq!(
        altgr.to_event(),
        InputEvent::Modifiers {
            ctrl: true,
            shift: false,
            alt: true,
            meta: false,
            alt_right: true
        }
    );
}

#[test]
fn 画质预设匹配与回退() {
    assert_eq!(preset_index(15, 55, 50), 0);
    assert_eq!(preset_index(20, 75, 75), 1);
    assert_eq!(preset_index(30, 88, 100), 2);
    assert_eq!(preset_index(30, 95, 100), 3);
    // 未知组合回退到均衡
    assert_eq!(preset_index(42, 63, 81), 1);
}

#[test]
fn 合并画面裁剪区域按虚拟桌面原点计算() {
    let d0 = DisplayInfo {
        index: 0,
        name: "左屏".into(),
        width: 1920,
        height: 1080,
        origin_x: -1920,
        origin_y: 0,
        primary: false,
    };
    let d1 = DisplayInfo {
        index: 1,
        name: "右屏".into(),
        width: 2560,
        height: 1440,
        origin_x: 0,
        origin_y: 0,
        primary: true,
    };
    let mut merged = restdesk_protocol::merged_display_info(&[d0.clone(), d1.clone()]).unwrap();
    let mut displays = vec![d0, d1, merged.clone()];
    assert_eq!(
        display_crop_in_merged(&displays, 0),
        Some(DisplayCrop {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        })
    );
    assert_eq!(
        display_crop_in_merged(&displays, 1),
        Some(DisplayCrop {
            x: 1920,
            y: 0,
            width: 2560,
            height: 1440,
        })
    );
    assert_eq!(display_crop_in_merged(&displays, 9), None);
    // 合并信息缺失或裁剪区域越界时返回 None
    assert_eq!(display_crop_in_merged(&displays[..2], 0), None);
    merged.width = 3000;
    displays[2] = merged;
    assert_eq!(
        display_crop_in_merged(&displays, 1),
        Some(DisplayCrop {
            x: 1920,
            y: 0,
            width: 1080,
            height: 1440,
        })
    );
    displays[2].width = 0;
    assert_eq!(display_crop_in_merged(&displays, 0), None);
}

#[test]
fn 带偏移坐标映射用于独立显示器窗口输入() {
    let view_w = 2560;
    let view_h = 1440;
    let img = fit_rect(canvas(), view_w, view_h);
    assert!((img.width() - 800.0).abs() < 0.01);
    assert!((img.height() - 450.0).abs() < 0.01);
    assert_eq!(
        map_pos_to_view(pos2(img.min.x, img.min.y), img, view_w, view_h, 1920, 0),
        Some((1920, 0))
    );
    assert_eq!(
        map_pos_to_view(
            pos2(img.max.x - 0.01, img.max.y - 0.01),
            img,
            view_w,
            view_h,
            1920,
            0
        ),
        Some((1920 + 2559, 1439))
    );
    assert_eq!(
        map_pos_to_view(img.center(), img, view_w, view_h, 1920, 0),
        Some((1920 + 1280, 720))
    );
    assert_eq!(
        map_pos_to_view(pos2(10.0, 10.0), img, view_w, view_h, 1920, 0),
        None
    );
    assert_eq!(
        clamp_pos_to_view(pos2(-500.0, 9999.0), img, view_w, view_h, 1920, 0),
        (1920, 1439)
    );
    assert_eq!(
        clamp_pos_to_view(img.center(), img, 0, 0, 1920, 30),
        (1920, 30)
    );
}

#[test]
fn 显示器标签包含尺寸与主屏标记() {
    let mut d = DisplayInfo {
        index: 0,
        name: "\\\\.\\DISPLAY1".into(),
        width: 1920,
        height: 1080,
        origin_x: 0,
        origin_y: 0,
        primary: true,
    };
    let s = display_label(&d);
    assert!(s.contains("1920×1080"));
    assert!(s.contains("主屏"));
    d.primary = false;
    d.name.clear();
    let s = display_label(&d);
    assert!(s.contains("显示器 1"));
    assert!(!s.contains("主屏"));
}

#[test]
fn 显示器标签支持全部显示器() {
    let merged = DisplayInfo {
        index: restdesk_protocol::ALL_DISPLAYS_INDEX,
        name: "全部显示器".into(),
        width: 4480,
        height: 1640,
        origin_x: -1920,
        origin_y: 0,
        primary: false,
    };
    let s = display_label(&merged);
    assert!(s.contains("全部显示器"));
    assert!(s.contains("4480×1640"));
    assert!(!s.contains("主屏"));
}

#[test]
fn 多格式剪贴板签名覆盖所有格式且提示列出同时同步格式() {
    let base = multi_clipboard_signature(
        Some("文本"),
        Some("<b>x</b>"),
        Some(r"{\rtf1 x}"),
        Some("<svg/>"),
        Some("<Workbook/>"),
        Some(b"png"),
    );
    assert_eq!(
        base,
        multi_clipboard_signature(
            Some("文本"),
            Some("<b>x</b>"),
            Some(r"{\rtf1 x}"),
            Some("<svg/>"),
            Some("<Workbook/>"),
            Some(b"png"),
        )
    );
    // 任意一种格式变化都会改变签名，避免漏同步
    assert_ne!(
        base,
        multi_clipboard_signature(
            Some("文本2"),
            Some("<b>x</b>"),
            Some(r"{\rtf1 x}"),
            Some("<svg/>"),
            Some("<Workbook/>"),
            Some(b"png"),
        )
    );
    assert_ne!(
        base,
        multi_clipboard_signature(
            Some("文本"),
            Some("<b>x</b>"),
            Some(r"{\rtf1 x}"),
            Some("<svg/>"),
            Some("<Workbook/>"),
            None,
        )
    );

    let content = MultiClipboardsContent {
        text: Some("文本".into()),
        html: Some("<b>x</b>".into()),
        rtf: Some(r"{\rtf1 x}".into()),
        svg: Some("<svg/>".into()),
        excel_xml: Some("<Workbook/>".into()),
        image_png: Some(vec![1, 2, 3]),
        image_width: 10,
        image_height: 20,
        ..Default::default()
    };
    assert_eq!(content.format_count(), 6);
    let notice = clipboard_sync_notice("被控端", &content);
    assert!(notice.contains("6 种格式"));
    for label in ["文本", "RTF", "HTML", "图片", "SVG", "Excel 表格"] {
        assert!(notice.contains(label), "提示应列出格式 {label}: {notice}");
    }

    let image_only = MultiClipboardsContent {
        image_png: Some(vec![1, 2, 3]),
        image_width: 10,
        image_height: 20,
        ..Default::default()
    };
    assert_eq!(
        clipboard_sync_notice("本机", &image_only),
        "已同步本机剪贴板图片（10×20）"
    );
}

#[test]
fn 鼠标左右键交换与滚轮反向映射() {
    // 关闭时保持原按键与方向
    assert_eq!(
        swap_mouse_button(MouseButton::Left, false),
        MouseButton::Left
    );
    assert_eq!(
        swap_mouse_button(MouseButton::Right, false),
        MouseButton::Right
    );
    assert_eq!(
        swap_mouse_button(MouseButton::Middle, false),
        MouseButton::Middle
    );
    assert_eq!(reverse_wheel_delta(120, false), 120);
    // 开启后仅互换左/右键，中键不变，滚轮增量取反
    assert_eq!(
        swap_mouse_button(MouseButton::Left, true),
        MouseButton::Right
    );
    assert_eq!(
        swap_mouse_button(MouseButton::Right, true),
        MouseButton::Left
    );
    assert_eq!(
        swap_mouse_button(MouseButton::Middle, true),
        MouseButton::Middle
    );
    assert_eq!(reverse_wheel_delta(120, true), -120);
    assert_eq!(reverse_wheel_delta(-240, true), 240);
    assert_eq!(reverse_wheel_delta(0, true), 0);
}

#[test]
fn 剪贴板轮询在文本同步或剪贴板文件启用时运行() {
    let poll = super::clipboard::should_poll_local_clipboard;
    // 文本同步与剪贴板文件复制粘贴互相独立，任一可用且会话活动时就轮询本机剪贴板
    assert!(poll(true, false, true, false));
    assert!(poll(true, false, false, true));
    assert!(poll(true, false, true, true));
    // 两者都不可用、非活动标签或摄像头会话都不轮询
    assert!(!poll(true, false, false, false));
    assert!(!poll(false, false, true, true));
    assert!(!poll(true, true, true, true));
}

#[test]
fn 会话间剪贴板转发条目覆盖全部格式且跳过空内容() {
    let content = MultiClipboardsContent {
        text: Some("文本".into()),
        html: Some("<b>x</b>".into()),
        rtf: Some(r"{\rtf1 x}".into()),
        svg: Some("<svg/>".into()),
        excel_xml: Some("<Workbook/>".into()),
        image_png: Some(vec![1, 2, 3]),
        image_width: 10,
        image_height: 20,
        ..Default::default()
    };
    let entries = super::clipboard::clipboard_entries_from_content(&content);
    let formats: Vec<ClipboardFormat> = entries.iter().map(|e| e.format).collect();
    assert_eq!(
        formats,
        vec![
            ClipboardFormat::Text,
            ClipboardFormat::Rtf,
            ClipboardFormat::Html,
            ClipboardFormat::ImagePng,
            ClipboardFormat::ImageSvg,
            ClipboardFormat::Special,
        ]
    );
    assert_eq!(entries[3].width, 10);
    assert_eq!(entries[3].height, 20);
    assert_eq!(
        entries[5].special_name,
        restdesk_protocol::CLIPBOARD_FORMAT_EXCEL_XML
    );
    assert!(
        super::clipboard::clipboard_entries_from_content(&MultiClipboardsContent::default())
            .is_empty()
    );
}

#[test]
fn 会话统计按秒结算帧率与码率() {
    let t0 = Instant::now();
    let mut stats = SessionStats::new(t0);
    stats.on_frame(10_000);
    stats.tick(t0 + Duration::from_millis(500));
    assert_eq!(stats.fps, 0.0);
    assert_eq!(stats.total_frames, 1);

    stats.on_frame(10_000);
    stats.tick(t0 + Duration::from_secs(1));
    assert!((stats.fps - 2.0).abs() < 1e-3);
    assert!((stats.kbps - 160.0).abs() < 1e-2);
    assert_eq!(stats.total_frames, 2);
    assert_eq!(stats.total_bytes, 20_000);

    stats.on_frame(5_000);
    stats.tick(t0 + Duration::from_secs(3));
    assert!((stats.fps - 0.5).abs() < 1e-3);
    assert!((stats.kbps - 20.0).abs() < 1e-2);
    assert_eq!(stats.total_frames, 3);
}

#[test]
fn 质量监测浮层格式化与_rustdesk_一致() {
    assert_eq!(format_quality_speed(0.0), "0.00kB/s");
    // 819.2 kbps = 102400 B/s = 100 kB/s
    assert_eq!(format_quality_speed(819.2), "100.00kB/s");

    assert_eq!(format_quality_delay(None, 30.0), "-");
    // 帧率为 0（四舍五入后）时延迟显示 0，与 RustDesk 浮层一致
    assert_eq!(format_quality_delay(Some(18), 0.0), "0ms");
    assert_eq!(format_quality_delay(Some(18), 0.4), "0ms");
    assert_eq!(format_quality_delay(Some(18), 0.6), "18ms");
    assert_eq!(format_quality_delay(Some(18), 30.0), "18ms");

    assert_eq!(format_quality_target_bitrate(None), "-");
    assert_eq!(format_quality_target_bitrate(Some(2073)), "2073kb");

    assert_eq!(quality_chroma(VideoCodecKind::Jpeg, false), "-");
    assert_eq!(quality_chroma(VideoCodecKind::Jpeg, true), "-");
    for codec in [
        VideoCodecKind::H264,
        VideoCodecKind::Hevc,
        VideoCodecKind::Vp8,
        VideoCodecKind::Vp9,
        VideoCodecKind::Av1,
    ] {
        assert_eq!(quality_chroma(codec, false), "4:2:0");
    }
    // 4:4:4 真彩色帧仅在 VP9/AV1 软件编码下产生
    assert_eq!(quality_chroma(VideoCodecKind::Vp9, true), "4:4:4");
    assert_eq!(quality_chroma(VideoCodecKind::Av1, true), "4:4:4");
}

#[test]
fn 文件列表签名稳定且随列表与文件变化() {
    let dir = std::env::temp_dir().join(format!("restdesk-sig-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    std::fs::write(&a, b"hello").unwrap();
    std::fs::write(&b, b"world").unwrap();

    let s1 = files_signature(&[a.clone(), b.clone()]);
    assert_eq!(s1, files_signature(&[a.clone(), b.clone()]));
    assert_ne!(s1, files_signature(&[b.clone(), a.clone()]));
    assert_ne!(s1, files_signature(&[a.clone()]));
    assert_ne!(files_signature(&[]), s1);
    std::fs::write(&a, b"hello world, longer content").unwrap();
    assert_ne!(s1, files_signature(&[a.clone(), b.clone()]));
    let ghost = dir.join("不存在.bin");
    assert!(!is_sendable_file(&ghost));
    assert!(is_sendable_file(&a));
    assert!(!is_sendable_file(&dir));
    // 目录可以整体发送（递归展开），存在的路径均可作为拖拽/发送入口
    assert!(is_sendable_path(&dir));
    assert!(is_sendable_path(&a));
    assert!(!is_sendable_path(&ghost));
    assert_eq!(files_signature(&[ghost.clone()]), files_signature(&[ghost]));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn 远程文件管理器状态过滤隐藏项并重置选择() {
    let resp = DirResponse {
        id: 1,
        ok: true,
        path: r"C:\Users\test".into(),
        home: r"C:\Users\test".into(),
        parent: None,
        entries: vec![
            DirEntryInfo {
                name: "docs".into(),
                path: r"C:\Users\test\docs".into(),
                is_dir: true,
                size: 0,
                modified_ms: 0,
                hidden: false,
            },
            DirEntryInfo {
                name: ".secret".into(),
                path: r"C:\Users\test\.secret".into(),
                is_dir: false,
                size: 3,
                modified_ms: 1_709_210_096_000,
                hidden: true,
            },
        ],
        error: None,
    };
    let mut fm = RemoteFileManager::from_listing(resp);
    assert_eq!(fm.visible_entries().count(), 1);
    fm.show_hidden = true;
    assert_eq!(fm.visible_entries().count(), 2);
    fm.selected = Some(r"C:\Users\test\docs".into());
    assert!(fm.selected_entry().unwrap().is_dir);
    fm.confirm_delete = true;
    fm.new_folder = true;
    // 重新加载列表后选择、确认删除与新建输入状态被重置
    fm.apply_listing(DirResponse {
        id: 2,
        ok: true,
        path: r"C:\Users\test\docs".into(),
        home: r"C:\Users\test".into(),
        parent: Some(r"C:\Users\test".into()),
        entries: Vec::new(),
        error: None,
    });
    assert_eq!(fm.path, r"C:\Users\test\docs");
    assert_eq!(fm.path_input, fm.path);
    assert_eq!(fm.parent.as_deref(), Some(r"C:\Users\test"));
    assert!(fm.selected.is_none());
    assert!(!fm.confirm_delete && !fm.new_folder);
    assert!(fm.entries.is_empty());
}

#[test]
fn 本地目录列表文件夹优先并支持隐藏过滤() {
    let base = std::env::temp_dir().join(format!(
        "restdesk-local-list-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(base.join("b_dir")).unwrap();
    std::fs::create_dir_all(base.join("a_dir")).unwrap();
    std::fs::write(base.join("z.txt"), b"hello").unwrap();
    std::fs::write(base.join(".hidden"), b"secret").unwrap();

    let visible = list_local_dir(&base, false).unwrap();
    let names: Vec<&str> = visible.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["a_dir", "b_dir", "z.txt"]);
    assert!(visible[0].is_dir && visible[1].is_dir && !visible[2].is_dir);
    assert_eq!(visible[2].size, 5);

    let all = list_local_dir(&base, true).unwrap();
    assert!(all.iter().any(|e| e.name == ".hidden"));
    assert!(list_local_dir(&base.join("not-exist"), false).is_err());
    let _ = std::fs::remove_dir_all(&base);
}
#[test]
fn 远端光标按视图原点缩放与热点换算() {
    let frame = fit_rect(canvas(), 1920, 1080);
    let view = RemoteCanvasView::full(1920, 1080);
    // 光标位于采集原点 (100,50) 的画面中心，缩放 800/1920，热点 (2,3)
    let rect = remote_cursor_rect(
        (100 + 960, 50 + 540, true),
        (100, 50),
        &view,
        (2, 3),
        (32, 32),
        frame,
        true,
    )
    .expect("视图内的可见光标应可绘制");
    let scale = 800.0 / 1920.0;
    assert!((rect.width() - 32.0 * scale).abs() < 0.001);
    assert!((rect.height() - 32.0 * scale).abs() < 0.001);
    assert!((rect.min.x - (frame.min.x + (960.0 - 2.0) * scale)).abs() < 0.001);
    assert!((rect.min.y - (frame.min.y + (540.0 - 3.0) * scale)).abs() < 0.001);
    // 关闭缩放光标：尺寸保持本机像素，仅把热点对齐到远端光标位置
    let fixed = remote_cursor_rect(
        (100 + 960, 50 + 540, true),
        (100, 50),
        &view,
        (2, 3),
        (32, 32),
        frame,
        false,
    )
    .expect("视图内的可见光标应可绘制");
    assert!((fixed.width() - 32.0).abs() < 0.001);
    assert!((fixed.height() - 32.0).abs() < 0.001);
    assert!((fixed.min.x - (frame.min.x + 960.0 * scale - 2.0)).abs() < 0.001);
    assert!((fixed.min.y - (frame.min.y + 540.0 * scale - 3.0)).abs() < 0.001);
    // 负坐标（左侧副屏）同样按虚拟桌面原点换算
    let crop_view = RemoteCanvasView {
        uv: Rect::from_min_max(pos2(0.0, 0.0), pos2(0.5, 1.0)),
        view_w: 960,
        view_h: 1080,
        offset_x: 0,
        offset_y: 0,
    };
    let frame_left = fit_rect(canvas(), 960, 1080);
    let left = remote_cursor_rect(
        (-100 + 10, 20, true),
        (-100, 0),
        &crop_view,
        (0, 0),
        (10, 10),
        frame_left,
        true,
    )
    .expect("负坐标视图内光标应可绘制");
    assert!((left.min.x - (frame_left.min.x + 10.0 * (frame_left.width() / 960.0))).abs() < 0.001);
    // 视图外、隐藏或尺寸为 0 均不绘制
    assert!(
        remote_cursor_rect(
            (100 + 1920, 50, true),
            (100, 50),
            &view,
            (0, 0),
            (8, 8),
            frame,
            true
        )
        .is_none()
    );
    assert!(
        remote_cursor_rect(
            (100, 50, false),
            (100, 50),
            &view,
            (0, 0),
            (8, 8),
            frame,
            true
        )
        .is_none()
    );
    assert!(
        remote_cursor_rect(
            (100, 50, true),
            (100, 50),
            &view,
            (0, 0),
            (0, 8),
            frame,
            true
        )
        .is_none()
    );
    let zero_view = RemoteCanvasView {
        uv: Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        view_w: 0,
        view_h: 0,
        offset_x: 0,
        offset_y: 0,
    };
    assert!(
        remote_cursor_rect(
            (100, 50, true),
            (100, 50),
            &zero_view,
            (0, 0),
            (8, 8),
            frame,
            true
        )
        .is_none()
    );
}
