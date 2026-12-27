//! 被控端画面上的主控端本机光标叠加（参照 RustDesk 的 show_my_cursor 白板光标）。
//!
//! 主控端开启“显示本机光标”后，通过 [`restdesk_protocol::InputEvent::PeerCursor`]
//! 发送其指针位置；被控端不注入本机输入，只在该帧画面上绘制一个醒目的指针图标，
//! 让主控端用户能看清自己的鼠标指在被控端屏幕的哪个位置。坐标使用被控端虚拟桌面坐标。

use restdesk_platform::ScreenFrame;

/// 绘制主控端本机光标时的颜色（红橙色填充 + 白色描边，便于在任意桌面背景上辨认）。
pub const PEER_CURSOR_COLOR: (u8, u8, u8) = (255, 72, 72);
/// 描边颜色。
pub const PEER_CURSOR_OUTLINE: (u8, u8, u8) = (255, 255, 255);

/// 16x22 指针位图：`O` 描边、`F` 填充，其余透明。
const CURSOR_MASK: [&str; 22] = [
    "O...............",
    "OO..............",
    "OFO.............",
    "OFFO............",
    "OFFFO...........",
    "OFFFFO..........",
    "OFFFFFO.........",
    "OFFFFFFO........",
    "OFFFFFFFO.......",
    "OFFFFFFFFO......",
    "OFFFFFFFFFO.....",
    "OFFFFFFFFFFO....",
    "OFFFFFFFFFFFO...",
    "OFFFFFFFFFFFFO..",
    "OFFFFFFFFFFFFFO.",
    "OFFFFFFFFFFFFFFO",
    "OFFFFFFOOOOOOO..",
    "OFFFFFO.........",
    "OFFFFO..........",
    "OFFO............",
    "OFO.............",
    "OO..............",
];

/// 在画面坐标 `(x, y)`（相对当前采集源左上角）处叠加主控端本机光标。
///
/// 超出画面范围的部分自动裁剪；返回是否实际绘制了至少一个像素。
pub fn draw_peer_cursor(frame: &mut ScreenFrame, x: i32, y: i32) -> bool {
    if frame.width == 0 || frame.height == 0 {
        return false;
    }
    let mut drew = false;
    for (row, line) in CURSOR_MASK.iter().enumerate() {
        let py = y + row as i32;
        if py < 0 || py >= frame.height as i32 {
            continue;
        }
        for (col, ch) in line.bytes().enumerate() {
            let color = match ch {
                b'O' => PEER_CURSOR_OUTLINE,
                b'F' => PEER_CURSOR_COLOR,
                _ => continue,
            };
            let px = x + col as i32;
            if px < 0 || px >= frame.width as i32 {
                continue;
            }
            let offset = ((py as usize) * (frame.width as usize) + (px as usize)) * 3;
            if let Some(px_buf) = frame.rgb.get_mut(offset..offset + 3) {
                px_buf[0] = color.0;
                px_buf[1] = color.1;
                px_buf[2] = color.2;
                drew = true;
            }
        }
    }
    drew
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, fill: u8) -> ScreenFrame {
        ScreenFrame {
            width,
            height,
            rgb: vec![fill; (width * height * 3) as usize],
        }
    }

    fn pixel(frame: &ScreenFrame, x: u32, y: u32) -> [u8; 3] {
        let offset = ((y * frame.width + x) * 3) as usize;
        [
            frame.rgb[offset],
            frame.rgb[offset + 1],
            frame.rgb[offset + 2],
        ]
    }

    #[test]
    fn 光标叠加写入描边与填充颜色() {
        let mut f = frame(64, 64, 10);
        assert!(draw_peer_cursor(&mut f, 5, 5));
        assert_eq!(pixel(&f, 5, 5), [255, 255, 255]);
        assert_eq!(pixel(&f, 6, 6), [255, 255, 255]);
        assert_eq!(pixel(&f, 7, 10), [255, 72, 72]);
        // 位图外仍是原背景
        assert_eq!(pixel(&f, 40, 40), [10, 10, 10]);
    }

    #[test]
    fn 光标超出画布时自动裁剪() {
        let mut f = frame(8, 8, 0);
        assert!(draw_peer_cursor(&mut f, -2, -2));
        assert_eq!(pixel(&f, 0, 0), [255, 255, 255]);
        let mut small = frame(4, 4, 0);
        assert!(!draw_peer_cursor(&mut small, 100, 100));
        assert!(small.rgb.iter().all(|&b| b == 0));
    }

    #[test]
    fn 空画面安全返回() {
        let mut f = ScreenFrame::default();
        assert!(!draw_peer_cursor(&mut f, 0, 0));
    }
}
