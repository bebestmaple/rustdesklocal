//! 平台无关键码（[`KeyCode`]）到 Windows 虚拟键码（Virtual-Key Code）的映射。
//!
//! 纯函数实现，不依赖任何系统调用，便于单元测试。

use restdesk_protocol::KeyCode;

/// Windows 虚拟键码（`VIRTUAL_KEY`，u16）。
pub type VirtualKey = u16;

// 常用虚拟键码常量（与 WinUser.h 保持一致）
const VK_BACK: u16 = 0x08;
const VK_TAB: u16 = 0x09;
const VK_RETURN: u16 = 0x0D;
const VK_PAUSE: u16 = 0x13;
const VK_CAPITAL: u16 = 0x14;
const VK_ESCAPE: u16 = 0x1B;
const VK_SPACE: u16 = 0x20;
const VK_PRIOR: u16 = 0x21; // PageUp
const VK_NEXT: u16 = 0x22; // PageDown
const VK_END: u16 = 0x23;
const VK_HOME: u16 = 0x24;
const VK_LEFT: u16 = 0x25;
const VK_UP: u16 = 0x26;
const VK_RIGHT: u16 = 0x27;
const VK_DOWN: u16 = 0x28;
const VK_SNAPSHOT: u16 = 0x2C; // PrintScreen
const VK_INSERT: u16 = 0x2D;
const VK_DELETE: u16 = 0x2E;
const VK_LWIN: u16 = 0x5B;
const VK_RWIN: u16 = 0x5C;
const VK_APPS: u16 = 0x5D; // ContextMenu
const VK_NUMLOCK: u16 = 0x90;
const VK_SCROLL: u16 = 0x91;
const VK_LSHIFT: u16 = 0xA0;
const VK_RSHIFT: u16 = 0xA1;
const VK_LCONTROL: u16 = 0xA2;
const VK_RCONTROL: u16 = 0xA3;
const VK_LMENU: u16 = 0xA4; // Alt
const VK_RMENU: u16 = 0xA5;
const VK_OEM_1: u16 = 0xBA; // ;:
const VK_OEM_PLUS: u16 = 0xBB; // =+
const VK_OEM_COMMA: u16 = 0xBC; // ,<
const VK_OEM_MINUS: u16 = 0xBD; // -_
const VK_OEM_PERIOD: u16 = 0xBE; // .>
const VK_OEM_2: u16 = 0xBF; // /?
const VK_OEM_3: u16 = 0xC0; // `~
const VK_OEM_4: u16 = 0xDB; // [{
const VK_OEM_5: u16 = 0xDC; // \|
const VK_OEM_6: u16 = 0xDD; // ]}
const VK_OEM_7: u16 = 0xDE; // '"
const VK_OEM_8: u16 = 0xDF;
const VK_OEM_AX: u16 = 0xE1;
const VK_OEM_102: u16 = 0xE2;
const VK_ABNT_C1: u16 = 0xC1;
const VK_ABNT_C2: u16 = 0xC2;
const VK_F1: u16 = 0x70;
const VK_F12: u16 = 0x7B;
// 浏览器/多媒体/启动键（WinUser.h）
const VK_BROWSER_BACK: u16 = 0xA6;
const VK_BROWSER_FORWARD: u16 = 0xA7;
const VK_BROWSER_REFRESH: u16 = 0xA8;
const VK_BROWSER_STOP: u16 = 0xA9;
const VK_BROWSER_SEARCH: u16 = 0xAA;
const VK_BROWSER_FAVORITES: u16 = 0xAB;
const VK_BROWSER_HOME: u16 = 0xAC;
const VK_VOLUME_MUTE: u16 = 0xAD;
const VK_VOLUME_DOWN: u16 = 0xAE;
const VK_VOLUME_UP: u16 = 0xAF;
const VK_MEDIA_NEXT_TRACK: u16 = 0xB0;
const VK_MEDIA_PREV_TRACK: u16 = 0xB1;
const VK_MEDIA_STOP: u16 = 0xB2;
const VK_MEDIA_PLAY_PAUSE: u16 = 0xB3;
const VK_LAUNCH_MAIL: u16 = 0xB4;
const VK_LAUNCH_MEDIA_SELECT: u16 = 0xB5;
const VK_LAUNCH_APP1: u16 = 0xB6;
const VK_LAUNCH_APP2: u16 = 0xB7;

/// 将平台无关键码映射为 Windows 虚拟键码。
///
/// 所有 [`KeyCode`] 变体都有对应映射；遇到未来新增变体时兜底返回 0（无操作）。
pub fn vk_for(code: KeyCode) -> VirtualKey {
    use KeyCode::*;
    match code {
        A => b'A' as u16,
        B => b'B' as u16,
        C => b'C' as u16,
        D => b'D' as u16,
        E => b'E' as u16,
        F => b'F' as u16,
        G => b'G' as u16,
        H => b'H' as u16,
        I => b'I' as u16,
        J => b'J' as u16,
        K => b'K' as u16,
        L => b'L' as u16,
        M => b'M' as u16,
        N => b'N' as u16,
        O => b'O' as u16,
        P => b'P' as u16,
        Q => b'Q' as u16,
        R => b'R' as u16,
        S => b'S' as u16,
        T => b'T' as u16,
        U => b'U' as u16,
        V => b'V' as u16,
        W => b'W' as u16,
        X => b'X' as u16,
        Y => b'Y' as u16,
        Z => b'Z' as u16,

        Digit0 => b'0' as u16,
        Digit1 => b'1' as u16,
        Digit2 => b'2' as u16,
        Digit3 => b'3' as u16,
        Digit4 => b'4' as u16,
        Digit5 => b'5' as u16,
        Digit6 => b'6' as u16,
        Digit7 => b'7' as u16,
        Digit8 => b'8' as u16,
        Digit9 => b'9' as u16,

        F1 => VK_F1,
        F2 => VK_F1 + 1,
        F3 => VK_F1 + 2,
        F4 => VK_F1 + 3,
        F5 => VK_F1 + 4,
        F6 => VK_F1 + 5,
        F7 => VK_F1 + 6,
        F8 => VK_F1 + 7,
        F9 => VK_F1 + 8,
        F10 => VK_F1 + 9,
        F11 => VK_F1 + 10,
        F12 => VK_F12,

        Escape => VK_ESCAPE,
        Tab => VK_TAB,
        CapsLock => VK_CAPITAL,
        ShiftLeft => VK_LSHIFT,
        ShiftRight => VK_RSHIFT,
        ControlLeft => VK_LCONTROL,
        ControlRight => VK_RCONTROL,
        AltLeft => VK_LMENU,
        AltRight => VK_RMENU,
        MetaLeft => VK_LWIN,
        MetaRight => VK_RWIN,

        Space => VK_SPACE,
        Enter => VK_RETURN,
        Backspace => VK_BACK,
        Delete => VK_DELETE,
        Insert => VK_INSERT,
        Home => VK_HOME,
        End => VK_END,
        PageUp => VK_PRIOR,
        PageDown => VK_NEXT,
        ArrowUp => VK_UP,
        ArrowDown => VK_DOWN,
        ArrowLeft => VK_LEFT,
        ArrowRight => VK_RIGHT,

        Minus => VK_OEM_MINUS,
        Equal => VK_OEM_PLUS,
        BracketLeft => VK_OEM_4,
        BracketRight => VK_OEM_6,
        Backslash => VK_OEM_5,
        Semicolon => VK_OEM_1,
        Quote => VK_OEM_7,
        Backquote => VK_OEM_3,
        Comma => VK_OEM_COMMA,
        Period => VK_OEM_PERIOD,
        Slash => VK_OEM_2,

        PrintScreen => VK_SNAPSHOT,
        ScrollLock => VK_SCROLL,
        Pause => VK_PAUSE,
        NumLock => VK_NUMLOCK,
        ContextMenu => VK_APPS,

        IntlBackslash => VK_OEM_102,
        OemAx => VK_OEM_AX,
        Oem8 => VK_OEM_8,
        AbntC1 => VK_ABNT_C1,
        AbntC2 => VK_ABNT_C2,

        VolumeMute => VK_VOLUME_MUTE,
        VolumeDown => VK_VOLUME_DOWN,
        VolumeUp => VK_VOLUME_UP,
        MediaNextTrack => VK_MEDIA_NEXT_TRACK,
        MediaPrevTrack => VK_MEDIA_PREV_TRACK,
        MediaStop => VK_MEDIA_STOP,
        MediaPlayPause => VK_MEDIA_PLAY_PAUSE,
        LaunchMail => VK_LAUNCH_MAIL,
        LaunchMediaSelect => VK_LAUNCH_MEDIA_SELECT,
        LaunchApp1 => VK_LAUNCH_APP1,
        LaunchApp2 => VK_LAUNCH_APP2,
        BrowserBack => VK_BROWSER_BACK,
        BrowserForward => VK_BROWSER_FORWARD,
        BrowserRefresh => VK_BROWSER_REFRESH,
        BrowserStop => VK_BROWSER_STOP,
        BrowserSearch => VK_BROWSER_SEARCH,
        BrowserFavorites => VK_BROWSER_FAVORITES,
        BrowserHome => VK_BROWSER_HOME,
    }
}

/// 该键是否为“扩展键”（发送 `SendInput` 时需要带 `KEYEVENTF_EXTENDEDKEY`）。
///
/// 方向键、编辑键区、右 Ctrl / 右 Alt、Win 键、NumLock、PrintScreen、菜单键属于扩展键。
pub fn is_extended_key(code: KeyCode) -> bool {
    use KeyCode::*;
    matches!(
        code,
        ArrowUp
            | ArrowDown
            | ArrowLeft
            | ArrowRight
            | Insert
            | Delete
            | Home
            | End
            | PageUp
            | PageDown
            | ControlRight
            | AltRight
            | MetaLeft
            | MetaRight
            | NumLock
            | PrintScreen
            | ContextMenu
            | VolumeMute
            | VolumeDown
            | VolumeUp
            | MediaNextTrack
            | MediaPrevTrack
            | MediaStop
            | MediaPlayPause
            | LaunchMail
            | LaunchMediaSelect
            | LaunchApp1
            | LaunchApp2
            | BrowserBack
            | BrowserForward
            | BrowserRefresh
            | BrowserStop
            | BrowserSearch
            | BrowserFavorites
            | BrowserHome
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 所有键码都有非零映射() {
        for &code in KeyCode::ALL {
            assert_ne!(vk_for(code), 0, "键码 {code:?} 缺少虚拟键码映射");
        }
    }

    #[test]
    fn 字母数字功能键映射符合_winuser_定义() {
        assert_eq!(vk_for(KeyCode::A), 0x41);
        assert_eq!(vk_for(KeyCode::Z), 0x5A);
        assert_eq!(vk_for(KeyCode::Digit0), 0x30);
        assert_eq!(vk_for(KeyCode::Digit9), 0x39);
        assert_eq!(vk_for(KeyCode::F1), 0x70);
        assert_eq!(vk_for(KeyCode::F12), 0x7B);
        assert_eq!(vk_for(KeyCode::Enter), 0x0D);
        assert_eq!(vk_for(KeyCode::Escape), 0x1B);
        assert_eq!(vk_for(KeyCode::Backspace), 0x08);
        assert_eq!(vk_for(KeyCode::Space), 0x20);
        assert_eq!(vk_for(KeyCode::Tab), 0x09);
        assert_eq!(vk_for(KeyCode::Delete), 0x2E);
        assert_eq!(vk_for(KeyCode::ArrowLeft), 0x25);
        assert_eq!(vk_for(KeyCode::ControlLeft), 0xA2);
        assert_eq!(vk_for(KeyCode::ShiftRight), 0xA1);
        assert_eq!(vk_for(KeyCode::AltLeft), 0xA4);
    }

    #[test]
    fn 扩展键集合正确() {
        let extended: Vec<KeyCode> = KeyCode::ALL
            .iter()
            .copied()
            .filter(|c| is_extended_key(*c))
            .collect();
        assert!(extended.contains(&KeyCode::ArrowUp));
        assert!(extended.contains(&KeyCode::Delete));
        assert!(extended.contains(&KeyCode::ControlRight));
        assert!(extended.contains(&KeyCode::AltRight));
        assert!(extended.contains(&KeyCode::MetaLeft));
        assert!(!extended.contains(&KeyCode::A));
        assert!(!extended.contains(&KeyCode::ControlLeft));
        assert!(!extended.contains(&KeyCode::Enter));
        assert!(!extended.contains(&KeyCode::F1));
        assert!(extended.contains(&KeyCode::MediaPlayPause));
        assert!(extended.contains(&KeyCode::BrowserBack));
        assert_eq!(extended.len(), 35);
    }

    #[test]
    fn 映射结果互不冲突() {
        // 除 F 系列按序递增外，所有键码应映射到不同的虚拟键码
        let mut seen = std::collections::HashMap::new();
        for &code in KeyCode::ALL {
            let vk = vk_for(code);
            if let Some(prev) = seen.insert(vk, code) {
                panic!("键码 {code:?} 与 {prev:?} 映射到相同虚拟键码 {vk:#x}");
            }
        }
        assert_eq!(seen.len(), KeyCode::ALL.len());
    }
}
