//! JPEG 编码公共函数（被控端推流、自检与集成测试共用）。

use std::fmt;

use jpeg_encoder::{ColorType, Encoder};

/// 编码错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodeError {
    /// JPEG 编码器返回的错误
    Jpeg(String),
    /// RGB 缓冲长度与宽高不匹配
    DimensionMismatch { expected: usize, actual: usize },
    /// 宽或高为 0
    ZeroDimension,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Jpeg(msg) => write!(f, "JPEG 编码失败: {msg}"),
            Self::DimensionMismatch { expected, actual } => {
                write!(
                    f,
                    "RGB 缓冲长度不匹配: 期望 {expected} 字节，实际 {actual} 字节"
                )
            }
            Self::ZeroDimension => write!(f, "图像宽高不能为 0"),
        }
    }
}

impl std::error::Error for EncodeError {}

/// 将 RGB24 图像按百分比缩小（25..=100，最近邻采样），用于低带宽下的画质/带宽自适应。
///
/// 返回 `(缩放后 RGB 数据, 宽, 高)`；`scale_percent >= 100` 时直接复制原图并保持尺寸。
pub fn downscale_rgb(
    rgb: &[u8],
    width: u32,
    height: u32,
    scale_percent: u8,
) -> Result<(Vec<u8>, u16, u16), EncodeError> {
    if width == 0 || height == 0 {
        return Err(EncodeError::ZeroDimension);
    }
    let expected = (width as usize) * (height as usize) * 3;
    if rgb.len() != expected {
        return Err(EncodeError::DimensionMismatch {
            expected,
            actual: rgb.len(),
        });
    }
    let scale = scale_percent.clamp(25, 100);
    if scale == 100 {
        return Ok((rgb.to_vec(), width as u16, height as u16));
    }
    let dw = (((width as u64) * scale as u64 + 50) / 100).max(1) as u32;
    let dh = (((height as u64) * scale as u64 + 50) / 100).max(1) as u32;
    let mut out = Vec::with_capacity((dw as usize) * (dh as usize) * 3);
    let sw = width as usize;
    for dy in 0..dh {
        let sy = ((dy as u64) * height as u64 / dh as u64) as usize;
        for dx in 0..dw {
            let sx = ((dx as u64) * width as u64 / dw as u64) as usize;
            let idx = (sy * sw + sx) * 3;
            out.extend_from_slice(&rgb[idx..idx + 3]);
        }
    }
    Ok((out, dw as u16, dh as u16))
}

/// 将 RGB24 图像编码为 JPEG 写入 `out`（会先清空 `out`，可复用其内存）。
///
/// `quality` 取值范围 1..=100，越界会被夹紧。
pub fn encode_jpeg(
    rgb: &[u8],
    width: u16,
    height: u16,
    quality: u8,
    out: &mut Vec<u8>,
) -> Result<(), EncodeError> {
    if width == 0 || height == 0 {
        return Err(EncodeError::ZeroDimension);
    }
    let expected = (width as usize) * (height as usize) * 3;
    if rgb.len() != expected {
        return Err(EncodeError::DimensionMismatch {
            expected,
            actual: rgb.len(),
        });
    }
    out.clear();
    let quality = quality.clamp(1, 100);
    let encoder = Encoder::new(&mut *out, quality);
    encoder
        .encode(rgb, width, height, ColorType::Rgb)
        .map_err(|e| EncodeError::Jpeg(e.to_string()))
}

#[cfg(test)]
mod tests {
    use restdesk_platform::{ScreenFrame, ScreenSource, SyntheticScreenSource};

    use super::*;

    fn gradient_rgb(w: u32, h: u32) -> Vec<u8> {
        let mut src = SyntheticScreenSource::new(w, h);
        let mut frame = ScreenFrame::default();
        src.capture(&mut frame).unwrap();
        frame.rgb
    }

    #[test]
    fn 编码结果带标准_jpeg_头尾() {
        let rgb = gradient_rgb(64, 48);
        let mut out = Vec::new();
        encode_jpeg(&rgb, 64, 48, 80, &mut out).unwrap();
        assert!(out.len() > 100);
        assert_eq!(&out[..2], &[0xFF, 0xD8], "缺少 SOI 标记");
        assert_eq!(&out[out.len() - 2..], &[0xFF, 0xD9], "缺少 EOI 标记");
    }

    #[test]
    fn 复用输出缓冲并清空旧数据() {
        let rgb = gradient_rgb(32, 32);
        let mut out = vec![1, 2, 3, 4, 5];
        encode_jpeg(&rgb, 32, 32, 80, &mut out).unwrap();
        assert_eq!(&out[..2], &[0xFF, 0xD8]);
        assert_eq!(&out[out.len() - 2..], &[0xFF, 0xD9]);
    }

    #[test]
    fn 质量越高体积越大() {
        let rgb = gradient_rgb(160, 120);
        let mut low = Vec::new();
        let mut mid = Vec::new();
        let mut high = Vec::new();
        encode_jpeg(&rgb, 160, 120, 20, &mut low).unwrap();
        encode_jpeg(&rgb, 160, 120, 60, &mut mid).unwrap();
        encode_jpeg(&rgb, 160, 120, 95, &mut high).unwrap();
        assert!(low.len() < mid.len(), "{} < {}", low.len(), mid.len());
        assert!(mid.len() < high.len(), "{} < {}", mid.len(), high.len());
    }

    #[test]
    fn 质量越界被夹紧而不报错() {
        let rgb = gradient_rgb(16, 16);
        let mut a = Vec::new();
        let mut b = Vec::new();
        encode_jpeg(&rgb, 16, 16, 0, &mut a).unwrap();
        encode_jpeg(&rgb, 16, 16, 1, &mut b).unwrap();
        assert_eq!(a, b);
        let mut c = Vec::new();
        let mut d = Vec::new();
        encode_jpeg(&rgb, 16, 16, 255, &mut c).unwrap();
        encode_jpeg(&rgb, 16, 16, 100, &mut d).unwrap();
        assert_eq!(c, d);
    }

    #[test]
    fn 尺寸不匹配与零尺寸被拒绝() {
        let rgb = vec![0u8; 10];
        let err = encode_jpeg(&rgb, 4, 4, 80, &mut Vec::new()).unwrap_err();
        assert_eq!(
            err,
            EncodeError::DimensionMismatch {
                expected: 48,
                actual: 10
            }
        );
        assert!(!err.to_string().is_empty());
        assert_eq!(
            encode_jpeg(&[], 0, 10, 80, &mut Vec::new()).unwrap_err(),
            EncodeError::ZeroDimension
        );
        assert_eq!(
            encode_jpeg(&[], 10, 0, 80, &mut Vec::new()).unwrap_err(),
            EncodeError::ZeroDimension
        );
        let e = EncodeError::Jpeg("x".into());
        assert!(e.to_string().contains("JPEG"));
        let _: &dyn std::error::Error = &e;
    }

    #[test]
    fn 缩小图像尺寸与采样正确() {
        // 4x4 图像：左上红、右上绿、左下蓝、右下白
        let mut rgb = Vec::with_capacity(4 * 4 * 3);
        for y in 0..4 {
            for x in 0..4 {
                let px: [u8; 3] = match (x < 2, y < 2) {
                    (true, true) => [255, 0, 0],
                    (false, true) => [0, 255, 0],
                    (true, false) => [0, 0, 255],
                    (false, false) => [255, 255, 255],
                };
                rgb.extend_from_slice(&px);
            }
        }
        let (half, w, h) = downscale_rgb(&rgb, 4, 4, 50).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(half.len(), 2 * 2 * 3);
        // 最近邻采样取每个象限左上角像素
        assert_eq!(&half[0..3], &[255, 0, 0]);
        assert_eq!(&half[3..6], &[0, 255, 0]);
        assert_eq!(&half[6..9], &[0, 0, 255]);
        assert_eq!(&half[9..12], &[255, 255, 255]);

        // 100% 与越界值夹紧：输出与原图一致
        let (full, w, h) = downscale_rgb(&rgb, 4, 4, 100).unwrap();
        assert_eq!((w, h), (4, 4));
        assert_eq!(full, rgb);
        let (clamped, w, h) = downscale_rgb(&rgb, 4, 4, 5).unwrap();
        assert_eq!((w, h), (1, 1)); // 25% 时 4*0.25=1
        assert_eq!(&clamped[..], &[255, 0, 0]);

        // 非方形尺寸按比例取整
        let src = vec![0u8; 320 * 240 * 3];
        let (_, w, h) = downscale_rgb(&src, 320, 240, 75).unwrap();
        assert_eq!((w, h), (240, 180));

        // 参数错误
        assert_eq!(
            downscale_rgb(&[], 0, 10, 50).unwrap_err(),
            EncodeError::ZeroDimension
        );
        assert!(matches!(
            downscale_rgb(&[0u8; 5], 2, 2, 50).unwrap_err(),
            EncodeError::DimensionMismatch { .. }
        ));
    }
}
