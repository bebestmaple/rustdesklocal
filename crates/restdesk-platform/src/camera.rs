//! 摄像头枚举与采集抽象（参照 RustDesk View Camera）。
//!
//! Windows 下使用 Media Foundation 枚举摄像头并输出 RGB 帧；
//! 非 Windows 平台返回空列表与“不支持”错误。

use crate::{PlatformError, ScreenSource};

/// 摄像头设备信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraInfo {
    /// 摄像头序号（按系统设备枚举顺序从 0 开始）
    pub index: u32,
    /// 设备名称
    pub name: String,
    /// 采集宽度（像素）
    pub width: u32,
    /// 采集高度（像素）
    pub height: u32,
}

/// 枚举本机全部可用摄像头。
pub fn list_cameras() -> Vec<CameraInfo> {
    #[cfg(windows)]
    {
        crate::windows_camera::list_cameras()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// 按序号创建摄像头采集源。
pub fn create_camera_source(index: u32) -> Result<Box<dyn ScreenSource>, PlatformError> {
    #[cfg(windows)]
    {
        crate::windows_camera::create_camera_source(index)
    }
    #[cfg(not(windows))]
    {
        let _ = index;
        Err(PlatformError::Unsupported("摄像头采集"))
    }
}
