//! 远端鼠标光标快照（位置、可见性与光标形状）。
//!
//! 参照 RustDesk 的 `CursorPosition` / `CursorData`：被控端定期采集本机光标位置与形状，
//! 主控端按形状内容 id 缓存纹理并叠加绘制；非 Windows 平台返回不支持。

use crate::PlatformError;

/// 光标形状 RGBA 最大边长（与协议层 `MAX_CURSOR_DIMENSION` 保持一致）。
pub const MAX_CURSOR_DIMENSION: u32 = 256;

/// 一次采集到的鼠标光标形状。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u32,
    pub height: u32,
    pub hot_x: u32,
    pub hot_y: u32,
    /// 紧凑 RGBA8888 像素，长度等于 `width * height * 4`
    pub rgba: Vec<u8>,
}

impl CursorShape {
    /// 基于尺寸、热点与像素内容生成稳定 id（FNV-1a 64），同一形状只发送一次。
    pub fn content_id(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        let mut feed = |bytes: &[u8]| {
            for b in bytes {
                hash ^= u64::from(*b);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        feed(&self.width.to_le_bytes());
        feed(&self.height.to_le_bytes());
        feed(&self.hot_x.to_le_bytes());
        feed(&self.hot_y.to_le_bytes());
        feed(&self.rgba);
        hash
    }

    /// 校验尺寸与像素长度合法性。
    pub fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.width <= MAX_CURSOR_DIMENSION
            && self.height <= MAX_CURSOR_DIMENSION
            && self.hot_x <= self.width
            && self.hot_y <= self.height
            && self.rgba.len() == (self.width as usize) * (self.height as usize) * 4
    }
}

/// 某一时刻的鼠标光标快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorSnapshot {
    /// 虚拟桌面绝对像素坐标
    pub x: i32,
    pub y: i32,
    /// 当前是否显示鼠标光标
    pub visible: bool,
    /// 当前形状；隐藏或采集失败时为 `None`
    pub shape: Option<CursorShape>,
}

/// 采集当前鼠标光标位置、可见性与形状。
#[cfg(windows)]
pub fn capture_cursor() -> Result<Option<CursorSnapshot>, PlatformError> {
    crate::windows_cursor::capture_cursor()
}

/// 非 Windows 平台不支持光标采集。
#[cfg(not(windows))]
pub fn capture_cursor() -> Result<Option<CursorSnapshot>, PlatformError> {
    Err(PlatformError::Unsupported("鼠标光标采集"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 光标形状内容标识随内容变化且校验尺寸() {
        let shape = CursorShape {
            width: 2,
            height: 1,
            hot_x: 0,
            hot_y: 0,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 255],
        };
        assert!(shape.is_valid());
        assert_ne!(shape.content_id(), 0);
        assert_eq!(shape.content_id(), shape.clone().content_id());
        let mut changed = shape.clone();
        changed.rgba[0] = 254;
        assert_ne!(shape.content_id(), changed.content_id());
        let mut bad = shape;
        bad.rgba.pop();
        assert!(!bad.is_valid());
    }
}
