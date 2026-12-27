//! Windows 鼠标光标采集：`GetCursorInfo` 获取位置/可见性，`GetIconInfo` + `GetDIBits`
//! 读取光标位图并转换为 RGBA 形状（支持彩色透明光标与单色光标，参照 RustDesk 附 1px 描边）。

use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, HDC, HGDIOBJ, ReleaseDC,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetIconInfo, HICON, ICONINFO,
};

use crate::PlatformError;
use crate::cursor::{CursorShape, CursorSnapshot, MAX_CURSOR_DIMENSION};

struct OwnedIconInfo {
    inner: ICONINFO,
}

impl Drop for OwnedIconInfo {
    fn drop(&mut self) {
        unsafe {
            if !self.inner.hbmMask.is_null() {
                DeleteObject(self.inner.hbmMask as HGDIOBJ);
            }
            if !self.inner.hbmColor.is_null() {
                DeleteObject(self.inner.hbmColor as HGDIOBJ);
            }
        }
    }
}

/// 采集当前光标位置、可见性与形状。
pub fn capture_cursor() -> Result<Option<CursorSnapshot>, PlatformError> {
    unsafe {
        let mut ci: CURSORINFO = zeroed();
        ci.cbSize = size_of::<CURSORINFO>() as u32;
        if GetCursorInfo(&mut ci) == 0 {
            return Err(PlatformError::Api("GetCursorInfo 失败".into()));
        }
        let pos = ci.ptScreenPos;
        let visible = (ci.flags & CURSOR_SHOWING) != 0;
        if !visible || ci.hCursor.is_null() {
            return Ok(Some(CursorSnapshot {
                x: pos.x,
                y: pos.y,
                visible: false,
                shape: None,
            }));
        }
        // 光标形状采集失败不影响位置同步，主控端保留上一次缓存形状
        let shape = read_cursor_shape(ci.hCursor).ok();
        Ok(Some(CursorSnapshot {
            x: pos.x,
            y: pos.y,
            visible: true,
            shape,
        }))
    }
}

unsafe fn read_cursor_shape(hcursor: HICON) -> Result<CursorShape, PlatformError> {
    let mut ii: ICONINFO = unsafe { zeroed() };
    if unsafe { GetIconInfo(hcursor, &mut ii) } == 0 {
        return Err(PlatformError::Api("GetIconInfo 失败".into()));
    }
    let ii = OwnedIconInfo { inner: ii };
    if ii.inner.hbmMask.is_null() {
        return Err(PlatformError::Api("光标缺少 mask 位图".into()));
    }
    let mask_bm = read_bitmap_info(ii.inner.hbmMask)?;
    let width = mask_bm.bmWidth.max(0) as u32;
    let mask_height = mask_bm.bmHeight.abs().max(0) as u32;
    let is_color = !ii.inner.hbmColor.is_null();
    let height = if is_color {
        mask_height
    } else {
        mask_height / 2
    };
    if width == 0 || height == 0 || width > MAX_CURSOR_DIMENSION || height > MAX_CURSOR_DIMENSION {
        return Err(PlatformError::Api(format!(
            "光标尺寸异常: {width}x{height}"
        )));
    }
    let dc = unsafe { GetDC(ptr::null_mut::<c_void>() as HWND) };
    if dc.is_null() {
        return Err(PlatformError::Api("GetDC 失败".into()));
    }
    let result = unsafe {
        let mask = read_dib_32(dc, ii.inner.hbmMask, width, mask_height, false)?;
        let rgba = if is_color {
            let color = read_dib_32(dc, ii.inner.hbmColor, width, height, true)?;
            color_to_rgba(&color, &mask, width, height)
        } else {
            mono_to_rgba(&mask, width, height)
        };
        build_shape(rgba, width, height, ii.inner.xHotspot, ii.inner.yHotspot)
    };
    unsafe { ReleaseDC(ptr::null_mut::<c_void>() as HWND, dc) };
    result
}

fn read_bitmap_info(hbm: HBITMAP) -> Result<BITMAP, PlatformError> {
    let mut bm: BITMAP = unsafe { zeroed() };
    let got = unsafe {
        GetObjectW(
            hbm as HGDIOBJ,
            size_of::<BITMAP>() as i32,
            &mut bm as *mut BITMAP as *mut c_void,
        )
    };
    if got == 0 {
        return Err(PlatformError::Api("GetObjectW 读取光标位图失败".into()));
    }
    Ok(bm)
}

/// 用 `GetDIBits` 读取 32 位 top-down BGRA 像素。
unsafe fn read_dib_32(
    dc: HDC,
    hbm: HBITMAP,
    width: u32,
    height: u32,
    _is_color: bool,
) -> Result<Vec<u8>, PlatformError> {
    let len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| PlatformError::Api("光标位图尺寸溢出".into()))?;
    let mut pixels = vec![0u8; len];
    let mut bmi: BITMAPINFO = unsafe { zeroed() };
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = width as i32;
    // 负高度表示 top-down，与输出缓冲行序一致
    bmi.bmiHeader.biHeight = -(height as i32);
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;
    let lines = unsafe {
        GetDIBits(
            dc,
            hbm,
            0,
            height,
            pixels.as_mut_ptr() as *mut c_void,
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if lines == 0 || lines as u32 != height {
        return Err(PlatformError::Api(format!(
            "GetDIBits 读取光标位图失败（行数 {lines}）"
        )));
    }
    Ok(pixels)
}

/// 将彩色 BGRA 位图与 mask 位图合成为 RGBA。
///
/// 现代光标位图自带 alpha；若整张位图 alpha 全为 0（旧式图标），则回退用 mask
/// （mask 白色透明、黑色不透明）推导 alpha。
fn color_to_rgba(color_bgra: &[u8], mask_bgra: &[u8], width: u32, height: u32) -> Vec<u8> {
    let count = (width as usize) * (height as usize);
    let has_alpha = color_bgra.chunks_exact(4).any(|px| px[3] != 0);
    let mut out = vec![0u8; count * 4];
    for i in 0..count {
        let src = &color_bgra[i * 4..i * 4 + 4];
        let alpha = if has_alpha {
            src[3]
        } else {
            let mask = mask_bgra.get(i * 4..i * 4 + 4);
            // mask 位图经 32 位转换后：白（亮度高）为透明，黑为不透明
            match mask {
                Some(px) if (u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2])) > 0 => 0,
                Some(_) => 255,
                None => 255,
            }
        };
        out[i * 4] = if alpha == 0 { 0 } else { src[2] };
        out[i * 4 + 1] = src[1];
        out[i * 4 + 2] = if alpha == 0 { 0 } else { src[0] };
        out[i * 4 + 3] = alpha;
    }
    out
}

/// 单色光标：mask 位图高度为 `2 * height`，上半为 AND mask，下半为 XOR mask。
fn mono_to_rgba(mask_bgra: &[u8], width: u32, height: u32) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mask_h = h * 2;
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let and_idx = (y * w + x) * 4;
            let xor_idx = ((y + h) * w + x) * 4;
            let and_on = mask_bgra.get(and_idx).map(|v| *v != 0).unwrap_or(false);
            let xor_on = mask_bgra.get(xor_idx).map(|v| *v != 0).unwrap_or(false);
            let dst = &mut out[(y * w + x) * 4..(y * w + x) * 4 + 4];
            if and_on && !xor_on {
                // AND=1、XOR=0：透明
                dst.fill(0);
            } else if !and_on && !xor_on {
                dst.copy_from_slice(&[0, 0, 0, 255]);
            } else if !and_on && xor_on {
                dst.copy_from_slice(&[255, 255, 255, 255]);
            } else {
                // AND=1、XOR=1：反色像素，按黑色不透明近似（与 RustDesk 处理一致）
                dst.copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
    let _ = mask_h;
    out
}

/// 按 RustDesk 习惯为光标添加 1px 黑色描边并调整热点，提升亮色背景下的可见性。
fn build_shape(
    rgba: Vec<u8>,
    width: u32,
    height: u32,
    hot_x: u32,
    hot_y: u32,
) -> Result<CursorShape, PlatformError> {
    if width + 2 > MAX_CURSOR_DIMENSION || height + 2 > MAX_CURSOR_DIMENSION {
        return Ok(CursorShape {
            width,
            height,
            hot_x: hot_x.min(width),
            hot_y: hot_y.min(height),
            rgba,
        });
    }
    let mut out = vec![0u8; ((width + 2) as usize) * ((height + 2) as usize) * 4];
    let ow = (width + 2) as i32;
    let oh = (height + 2) as i32;
    let src = |x: i32, y: i32| -> Option<[u8; 4]> {
        if x < 0 || y < 0 || x >= width as i32 || y >= height as i32 {
            return None;
        }
        let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
        Some([rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]])
    };
    let set = |buf: &mut [u8], x: i32, y: i32, px: [u8; 4]| {
        if x < 0 || y < 0 || x >= ow || y >= oh {
            return;
        }
        let idx = ((y as usize) * (ow as usize) + (x as usize)) * 4;
        buf[idx..idx + 4].copy_from_slice(&px);
    };
    // 先画描边：源像素周围 8 邻域（以及自身位置之外的透明背景）填黑色
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            if let Some(px) = src(x, y)
                && px[3] != 0
            {
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        set(&mut out, x + 1 + dx, y + 1 + dy, [0, 0, 0, 255]);
                    }
                }
            }
        }
    }
    // 再覆盖原始像素
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            if let Some(px) = src(x, y) {
                set(&mut out, x + 1, y + 1, px);
            }
        }
    }
    Ok(CursorShape {
        width: width + 2,
        height: height + 2,
        hot_x: (hot_x + 1).min(width + 2),
        hot_y: (hot_y + 1).min(height + 2),
        rgba: out,
    })
}

/// 测试观测：当前进程交互桌面若可读取光标，应得到合法形状与位置。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 光标位图转换函数输出合法_rgba() {
        // 2x1 彩色：左像素半透明红、右像素透明；mask 全黑不透明
        let color = vec![0, 0, 255, 128, 0, 0, 0, 0];
        let mask = vec![0, 0, 0, 255, 0, 0, 0, 255];
        let rgba = color_to_rgba(&color, &mask, 2, 1);
        assert_eq!(&rgba[0..4], &[255, 0, 0, 128]);
        assert_eq!(&rgba[4..8], &[0, 0, 0, 0]);

        // 无 alpha 的旧式彩色光标按 mask 推导透明度（mask 白=透明、黑=不透明）
        let color = vec![10, 20, 30, 0, 40, 50, 60, 0];
        let mask = vec![255, 255, 255, 0, 0, 0, 0, 0];
        let rgba = color_to_rgba(&color, &mask, 2, 1);
        assert_eq!(rgba[3], 0);
        assert_eq!(&rgba[4..8], &[60, 50, 40, 255]);

        // 1x1 单色：AND=0/XOR=1 为白色，AND=1/XOR=0 为透明
        let mask = vec![0, 0, 0, 0, 255, 255, 255, 0, 255, 255, 255, 0, 0, 0, 0, 0];
        let rgba = mono_to_rgba(&mask, 2, 1);
        assert_eq!(&rgba[0..4], &[255, 255, 255, 255]);
        assert_eq!(&rgba[4..8], &[0, 0, 0, 0]);
    }

    #[test]
    #[ignore]
    fn 真实采集当前光标形状与位置() {
        let snap = capture_cursor().expect("应能读取光标信息");
        let snap = snap.expect("应有光标快照");
        if snap.visible {
            let shape = snap.shape.expect("可见光标应采集到形状");
            assert!(shape.is_valid(), "形状应合法");
            eprintln!(
                "光标位置=({}, {}) 形状={}x{} 热点=({}, {}) id={:#x}",
                snap.x,
                snap.y,
                shape.width,
                shape.height,
                shape.hot_x,
                shape.hot_y,
                shape.content_id()
            );
        }
    }
}
