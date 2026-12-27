//! 平台无关的键码定义（由主控端采集后经协议传输，被控端映射为系统虚拟键码）。

use serde::{Deserialize, Serialize};

/// 平台无关键码。
///
/// 命名基本沿用常见 USB HID / W3C 键值语义，便于以后扩展非 Windows 平台。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum KeyCode {
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
    J,
    K,
    L,
    M,
    N,
    O,
    P,
    Q,
    R,
    S,
    T,
    U,
    V,
    W,
    X,
    Y,
    Z,

    Digit0,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,

    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,

    Escape,
    Tab,
    CapsLock,
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    MetaLeft,
    MetaRight,

    Space,
    Enter,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,

    Minus,
    Equal,
    BracketLeft,
    BracketRight,
    Backslash,
    Semicolon,
    Quote,
    Backquote,
    Comma,
    Period,
    Slash,

    PrintScreen,
    ScrollLock,
    Pause,
    NumLock,
    ContextMenu,

    /// ISO 键盘多出的反斜杠键（`VK_OEM_102`，位于左 Shift 与 Z 之间，参照 RustDesk IntlBackslash）
    IntlBackslash,
    /// 日/韩键盘扩展 OEM 键（`VK_OEM_AX`）
    OemAx,
    /// 部分欧洲键盘扩展 OEM 键（`VK_OEM_8`）
    Oem8,
    /// 巴西 ABNT 键盘 C1 键（`VK_ABNT_C1`）
    AbntC1,
    /// 巴西 ABNT 键盘 C2 键（`VK_ABNT_C2`）
    AbntC2,

    /// 多媒体/浏览器/启动键（参照 RustDesk 多媒体键转发）
    VolumeMute,
    VolumeDown,
    VolumeUp,
    MediaNextTrack,
    MediaPrevTrack,
    MediaStop,
    MediaPlayPause,
    LaunchMail,
    LaunchMediaSelect,
    LaunchApp1,
    LaunchApp2,
    BrowserBack,
    BrowserForward,
    BrowserRefresh,
    BrowserStop,
    BrowserSearch,
    BrowserFavorites,
    BrowserHome,
}

impl KeyCode {
    /// 全部键码（用于测试与遍历校验）。
    pub const ALL: &'static [KeyCode] = &[
        Self::A,
        Self::B,
        Self::C,
        Self::D,
        Self::E,
        Self::F,
        Self::G,
        Self::H,
        Self::I,
        Self::J,
        Self::K,
        Self::L,
        Self::M,
        Self::N,
        Self::O,
        Self::P,
        Self::Q,
        Self::R,
        Self::S,
        Self::T,
        Self::U,
        Self::V,
        Self::W,
        Self::X,
        Self::Y,
        Self::Z,
        Self::Digit0,
        Self::Digit1,
        Self::Digit2,
        Self::Digit3,
        Self::Digit4,
        Self::Digit5,
        Self::Digit6,
        Self::Digit7,
        Self::Digit8,
        Self::Digit9,
        Self::F1,
        Self::F2,
        Self::F3,
        Self::F4,
        Self::F5,
        Self::F6,
        Self::F7,
        Self::F8,
        Self::F9,
        Self::F10,
        Self::F11,
        Self::F12,
        Self::Escape,
        Self::Tab,
        Self::CapsLock,
        Self::ShiftLeft,
        Self::ShiftRight,
        Self::ControlLeft,
        Self::ControlRight,
        Self::AltLeft,
        Self::AltRight,
        Self::MetaLeft,
        Self::MetaRight,
        Self::Space,
        Self::Enter,
        Self::Backspace,
        Self::Delete,
        Self::Insert,
        Self::Home,
        Self::End,
        Self::PageUp,
        Self::PageDown,
        Self::ArrowUp,
        Self::ArrowDown,
        Self::ArrowLeft,
        Self::ArrowRight,
        Self::Minus,
        Self::Equal,
        Self::BracketLeft,
        Self::BracketRight,
        Self::Backslash,
        Self::Semicolon,
        Self::Quote,
        Self::Backquote,
        Self::Comma,
        Self::Period,
        Self::Slash,
        Self::PrintScreen,
        Self::ScrollLock,
        Self::Pause,
        Self::NumLock,
        Self::ContextMenu,
        Self::IntlBackslash,
        Self::OemAx,
        Self::Oem8,
        Self::AbntC1,
        Self::AbntC2,
        Self::VolumeMute,
        Self::VolumeDown,
        Self::VolumeUp,
        Self::MediaNextTrack,
        Self::MediaPrevTrack,
        Self::MediaStop,
        Self::MediaPlayPause,
        Self::LaunchMail,
        Self::LaunchMediaSelect,
        Self::LaunchApp1,
        Self::LaunchApp2,
        Self::BrowserBack,
        Self::BrowserForward,
        Self::BrowserRefresh,
        Self::BrowserStop,
        Self::BrowserSearch,
        Self::BrowserFavorites,
        Self::BrowserHome,
    ];

    /// 是否为修饰键（Ctrl/Shift/Alt/Meta）。
    pub fn is_modifier(self) -> bool {
        matches!(
            self,
            Self::ShiftLeft
                | Self::ShiftRight
                | Self::ControlLeft
                | Self::ControlRight
                | Self::AltLeft
                | Self::AltRight
                | Self::MetaLeft
                | Self::MetaRight
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 键码枚举无重复且_json_往返() {
        let mut seen = std::collections::HashSet::new();
        for &k in KeyCode::ALL {
            assert!(seen.insert(k), "键码重复: {k:?}");
            let json = serde_json::to_string(&k).unwrap();
            let back: KeyCode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, k);
        }
        assert_eq!(seen.len(), KeyCode::ALL.len());
        assert!(KeyCode::ALL.len() > 70);
    }

    #[test]
    fn 修饰键识别正确() {
        assert!(KeyCode::ControlLeft.is_modifier());
        assert!(KeyCode::ShiftRight.is_modifier());
        assert!(KeyCode::AltLeft.is_modifier());
        assert!(KeyCode::MetaLeft.is_modifier());
        assert!(!KeyCode::A.is_modifier());
        assert!(!KeyCode::Space.is_modifier());
        assert!(!KeyCode::F12.is_modifier());
        let modifiers = KeyCode::ALL.iter().filter(|k| k.is_modifier()).count();
        assert_eq!(modifiers, 8);
    }
}
