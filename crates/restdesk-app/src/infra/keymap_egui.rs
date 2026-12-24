//! egui 按键到 RustDeskLocal 平台无关键码的映射（纯函数，便于单元测试）。

use eframe::egui::{Key, PointerButton};
use restdesk_protocol::{KeyCode, MouseButton};

/// 将 egui 的逻辑按键映射为协议键码；无法映射（如虚拟的复制/粘贴键、F13 以上）返回 `None`。
///
/// 带 Shift 的符号键（如 `+`、`?`）映射到对应的基础键位（`=`、`/`），
/// Shift 状态由修饰键同步逻辑单独发送，从而在远端得到正确的字符。
pub fn map_key(key: Key) -> Option<KeyCode> {
    use Key as K;
    use KeyCode as C;
    Some(match key {
        K::A => C::A,
        K::B => C::B,
        K::C => C::C,
        K::D => C::D,
        K::E => C::E,
        K::F => C::F,
        K::G => C::G,
        K::H => C::H,
        K::I => C::I,
        K::J => C::J,
        K::K => C::K,
        K::L => C::L,
        K::M => C::M,
        K::N => C::N,
        K::O => C::O,
        K::P => C::P,
        K::Q => C::Q,
        K::R => C::R,
        K::S => C::S,
        K::T => C::T,
        K::U => C::U,
        K::V => C::V,
        K::W => C::W,
        K::X => C::X,
        K::Y => C::Y,
        K::Z => C::Z,

        K::Num0 => C::Digit0,
        K::Num1 => C::Digit1,
        K::Num2 => C::Digit2,
        K::Num3 => C::Digit3,
        K::Num4 => C::Digit4,
        K::Num5 => C::Digit5,
        K::Num6 => C::Digit6,
        K::Num7 => C::Digit7,
        K::Num8 => C::Digit8,
        K::Num9 => C::Digit9,

        K::F1 => C::F1,
        K::F2 => C::F2,
        K::F3 => C::F3,
        K::F4 => C::F4,
        K::F5 => C::F5,
        K::F6 => C::F6,
        K::F7 => C::F7,
        K::F8 => C::F8,
        K::F9 => C::F9,
        K::F10 => C::F10,
        K::F11 => C::F11,
        K::F12 => C::F12,

        K::Escape => C::Escape,
        K::Tab => C::Tab,
        K::Space => C::Space,
        K::Enter => C::Enter,
        K::Backspace => C::Backspace,
        K::Delete => C::Delete,
        K::Insert => C::Insert,
        K::Home => C::Home,
        K::End => C::End,
        K::PageUp => C::PageUp,
        K::PageDown => C::PageDown,

        // Windows 键 / Super / Meta 键直接转发
        K::SuperLeft => C::MetaLeft,
        K::SuperRight => C::MetaRight,
        K::ArrowUp => C::ArrowUp,
        K::ArrowDown => C::ArrowDown,
        K::ArrowLeft => C::ArrowLeft,
        K::ArrowRight => C::ArrowRight,

        // 符号键：映射到不带 Shift 的基础键位
        K::Minus => C::Minus,
        K::Equals | K::Plus => C::Equal,
        K::OpenBracket | K::OpenCurlyBracket => C::BracketLeft,
        K::CloseBracket | K::CloseCurlyBracket => C::BracketRight,
        K::Backslash | K::Pipe => C::Backslash,
        K::Semicolon | K::Colon => C::Semicolon,
        K::Quote => C::Quote,
        K::Backtick => C::Backquote,
        K::Comma => C::Comma,
        K::Period => C::Period,
        K::Slash | K::Questionmark => C::Slash,
        K::Exclamationmark => C::Digit1,

        // egui 的虚拟按键（Copy/Cut/Paste）与 F13+ 不转发到远端
        _ => return None,
    })
}

/// 将 egui 的鼠标按键映射为协议鼠标按键。
pub fn map_pointer_button(button: PointerButton) -> Option<MouseButton> {
    match button {
        PointerButton::Primary => Some(MouseButton::Left),
        PointerButton::Secondary => Some(MouseButton::Right),
        PointerButton::Middle => Some(MouseButton::Middle),
        PointerButton::Extra1 | PointerButton::Extra2 => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 字母数字与功能键映射正确() {
        assert_eq!(map_key(Key::A), Some(KeyCode::A));
        assert_eq!(map_key(Key::Z), Some(KeyCode::Z));
        assert_eq!(map_key(Key::Num0), Some(KeyCode::Digit0));
        assert_eq!(map_key(Key::Num9), Some(KeyCode::Digit9));
        assert_eq!(map_key(Key::F1), Some(KeyCode::F1));
        assert_eq!(map_key(Key::F12), Some(KeyCode::F12));
        assert_eq!(map_key(Key::Enter), Some(KeyCode::Enter));
        assert_eq!(map_key(Key::Escape), Some(KeyCode::Escape));
        assert_eq!(map_key(Key::Space), Some(KeyCode::Space));
        assert_eq!(map_key(Key::Backspace), Some(KeyCode::Backspace));
        assert_eq!(map_key(Key::Tab), Some(KeyCode::Tab));
        assert_eq!(map_key(Key::ArrowUp), Some(KeyCode::ArrowUp));
        assert_eq!(map_key(Key::PageDown), Some(KeyCode::PageDown));
        assert_eq!(map_key(Key::SuperLeft), Some(KeyCode::MetaLeft));
        assert_eq!(map_key(Key::SuperRight), Some(KeyCode::MetaRight));
    }

    #[test]
    fn 文本直传按键判定覆盖字母数字符号但不含导航与功能键() {
        use crate::ui::session_view::is_text_input_key;
        for k in [
            Key::A,
            Key::Z,
            Key::Num0,
            Key::Space,
            Key::Comma,
            Key::Period,
            Key::Slash,
            Key::Minus,
        ] {
            assert!(is_text_input_key(k), "{k:?} 应走文本直传");
        }
        for k in [
            Key::Enter,
            Key::Tab,
            Key::Escape,
            Key::Backspace,
            Key::Delete,
            Key::ArrowLeft,
            Key::F1,
            Key::F11,
        ] {
            assert!(!is_text_input_key(k), "{k:?} 应走按键事件");
        }
    }

    #[test]
    fn 带_shift_的符号键映射到基础键位() {
        assert_eq!(map_key(Key::Plus), Some(KeyCode::Equal));
        assert_eq!(map_key(Key::Equals), Some(KeyCode::Equal));
        assert_eq!(map_key(Key::Questionmark), Some(KeyCode::Slash));
        assert_eq!(map_key(Key::Slash), Some(KeyCode::Slash));
        assert_eq!(map_key(Key::Exclamationmark), Some(KeyCode::Digit1));
        assert_eq!(map_key(Key::Colon), Some(KeyCode::Semicolon));
        assert_eq!(map_key(Key::OpenCurlyBracket), Some(KeyCode::BracketLeft));
        assert_eq!(map_key(Key::CloseCurlyBracket), Some(KeyCode::BracketRight));
        assert_eq!(map_key(Key::Pipe), Some(KeyCode::Backslash));
        assert_eq!(map_key(Key::Quote), Some(KeyCode::Quote));
        assert_eq!(map_key(Key::Backtick), Some(KeyCode::Backquote));
    }

    #[test]
    fn 虚拟键与高端功能键不映射() {
        assert_eq!(map_key(Key::Copy), None);
        assert_eq!(map_key(Key::Cut), None);
        assert_eq!(map_key(Key::Paste), None);
        assert_eq!(map_key(Key::F13), None);
        assert_eq!(map_key(Key::F35), None);
    }

    #[test]
    fn 字母映射覆盖全部且互不重复() {
        let letters = [
            Key::A,
            Key::B,
            Key::C,
            Key::D,
            Key::E,
            Key::F,
            Key::G,
            Key::H,
            Key::I,
            Key::J,
            Key::K,
            Key::L,
            Key::M,
            Key::N,
            Key::O,
            Key::P,
            Key::Q,
            Key::R,
            Key::S,
            Key::T,
            Key::U,
            Key::V,
            Key::W,
            Key::X,
            Key::Y,
            Key::Z,
        ];
        let mut seen = std::collections::HashSet::new();
        for k in letters {
            let code = map_key(k).unwrap_or_else(|| panic!("{k:?} 未映射"));
            assert!(seen.insert(code), "{k:?} 映射重复");
        }
        assert_eq!(seen.len(), 26);
    }

    #[test]
    fn 鼠标按键映射正确() {
        assert_eq!(
            map_pointer_button(PointerButton::Primary),
            Some(MouseButton::Left)
        );
        assert_eq!(
            map_pointer_button(PointerButton::Secondary),
            Some(MouseButton::Right)
        );
        assert_eq!(
            map_pointer_button(PointerButton::Middle),
            Some(MouseButton::Middle)
        );
        assert_eq!(map_pointer_button(PointerButton::Extra1), None);
        assert_eq!(map_pointer_button(PointerButton::Extra2), None);
    }
}
