//! 虚拟显示驱动（Amyuni USB Mobile Monitor Virtual Display，`usbmmidd_v2`）管理。
//!
//! 参照 RustDesk `src/virtual_display_manager.rs` 的 Amyuni IDD 方案：
//! - 驱动包固定放在可执行文件同目录的 `usbmmidd_v2/`（由发布包附带，不编入仓库源码）；
//! - 首次通过 `deviceinstaller64.exe install usbmmidd.inf usbmmidd` 异步安装驱动；
//! - 通过设备接口 GUID `{b5ffd75f-da40-4353-8ff8-b6daf6f1d8ca}` 发送
//!   `DeviceIoControl(ioctl = 2307084)` 实现插入/拔出虚拟显示器；
//! - 记录本进程期望启用的虚拟显示器数量，系统显示拓扑重置或驱动重启后可自动恢复。

use std::path::{Path, PathBuf};

use crate::PlatformError;

/// 虚拟显示驱动目录名（与 RustDesk 保持一致）。
pub const DRIVER_DIR_NAME: &str = "usbmmidd_v2";
/// 驱动安装器文件名。
pub const INSTALLER_EXE_NAME: &str = "deviceinstaller64.exe";
/// 驱动 INF 文件名（注意文件实际大小写为 `usbmmIdd.inf`）。
pub const DRIVER_INF_NAME: &str = "usbmmIdd.inf";
/// Amyuni 虚拟显示器设备字符串。
pub const AMYUNI_DEVICE_STRING: &str = "USB Mobile Monitor Virtual Display";
/// 设备安装类（驱动包使用 `usbmmidd` 作为硬件 ID）。
pub const HARDWARE_ID: &str = "usbmmidd";
/// Amyuni 虚拟显示设备接口 GUID。
pub const AMYUNI_INTERFACE_GUID: windows_sys::core::GUID = windows_sys::core::GUID {
    data1: 0xb5ffd75f,
    data2: 0xda40,
    data3: 0x4353,
    data4: [0x8f, 0xf8, 0xb6, 0xda, 0xf6, 0xf1, 0xd8, 0xca],
};
/// 插拔虚拟显示器的 IOCTL 控制码。
pub const PLUG_MONITOR_IOCTL: u32 = 2307084;
/// 最多同时插入的虚拟显示器数量（与 RustDesk 一致）。
pub const MAX_VIRTUAL_DISPLAYS: usize = 4;

/// 虚拟显示驱动状态快照（用于诊断与自检）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualDisplayStatus {
    /// 可执行文件旁是否存在完整驱动包
    pub bundle_present: bool,
    /// 驱动包目录（存在时）
    pub bundle_dir: Option<PathBuf>,
    /// 系统当前是否已安装虚拟显示驱动（存在该设备实例）
    pub driver_installed: bool,
    /// 当前处于活动状态的虚拟显示器数量
    pub active_monitors: usize,
    /// 本进程期望维持的虚拟显示器数量
    pub expected_monitors: usize,
}

/// 自动恢复结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualDisplayRecovery {
    /// 本次是否执行了恢复动作
    pub recovered: bool,
    /// 恢复前检测到的虚拟显示器数量
    pub before: usize,
    /// 恢复后检测到的虚拟显示器数量
    pub after: usize,
}

/// 在给定可执行文件目录下查找完整驱动包目录。
///
/// 纯路径判断，便于单元测试。
pub fn find_driver_bundle_in(exe_dir: &Path) -> Option<PathBuf> {
    let dir = exe_dir.join(DRIVER_DIR_NAME);
    let installer = dir.join(INSTALLER_EXE_NAME);
    let inf = dir.join(DRIVER_INF_NAME);
    // Windows 文件系统大小写不敏感；测试环境在非 Windows 时按实际文件名判断
    let inf_alt = dir.join("usbmmidd.inf");
    if installer.is_file() && (inf.is_file() || inf_alt.is_file()) {
        Some(dir)
    } else {
        None
    }
}

/// 查找当前可执行文件同目录的虚拟显示驱动包。
pub fn find_driver_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    find_driver_bundle_in(exe.parent()?)
}

/// 本进程期望维持的虚拟显示器数量。
static EXPECTED_MONITORS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 当前期望虚拟显示器数量。
pub fn expected_monitor_count() -> usize {
    EXPECTED_MONITORS.load(std::sync::atomic::Ordering::SeqCst)
}

/// 查询虚拟显示驱动与显示器状态。
pub fn virtual_display_status() -> VirtualDisplayStatus {
    let bundle_dir = find_driver_bundle();
    #[cfg(windows)]
    let (driver_installed, active_monitors) = win::detect();
    #[cfg(not(windows))]
    let (driver_installed, active_monitors) = (false, 0);
    VirtualDisplayStatus {
        bundle_present: bundle_dir.is_some(),
        bundle_dir,
        driver_installed,
        active_monitors,
        expected_monitors: expected_monitor_count(),
    }
}

/// 确保系统已安装虚拟显示驱动（仅在可执行文件附带驱动包时可用）。
pub fn ensure_driver_installed() -> Result<(), PlatformError> {
    #[cfg(windows)]
    {
        win::ensure_driver_installed()
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported("虚拟显示驱动"))
    }
}

/// 插入一块虚拟显示器，并计入本进程期望数量。
pub fn plug_in_virtual_display() -> Result<usize, PlatformError> {
    #[cfg(windows)]
    {
        if expected_monitor_count() >= MAX_VIRTUAL_DISPLAYS {
            return Err(PlatformError::Api(format!(
                "最多只能同时插入 {MAX_VIRTUAL_DISPLAYS} 块虚拟显示器"
            )));
        }
        win::ensure_driver_installed()?;
        win::plug_monitor(true)?;
        let expected = EXPECTED_MONITORS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        Ok(expected)
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported("虚拟显示驱动"))
    }
}

/// 拔出本进程最近插入的一块虚拟显示器。
pub fn plug_out_virtual_display() -> Result<usize, PlatformError> {
    #[cfg(windows)]
    {
        if expected_monitor_count() == 0 {
            return Err(PlatformError::Api(
                "当前没有由本程序管理的虚拟显示器".to_string(),
            ));
        }
        win::plug_monitor(false)?;
        let expected = EXPECTED_MONITORS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) - 1;
        Ok(expected)
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported("虚拟显示驱动"))
    }
}

/// 当前系统是否支持虚拟显示器（参照 RustDesk `is_virtual_display_supported`：
/// Windows 10 2004 及以上；驱动可由可执行文件附带驱动包按需安装）。
pub fn virtual_display_supported() -> bool {
    #[cfg(windows)]
    {
        win::is_win10_2004_or_newer()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 当前活动虚拟显示器数量（参照 RustDesk `amyuni_idd::get_monitor_count`）。
pub fn virtual_display_active_count() -> usize {
    #[cfg(windows)]
    {
        win::detect().1
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// 强制拔出全部虚拟显示器并清空期望状态（应用退出/会话结束时调用）。
///
/// 参照 RustDesk `amyuni_idd::reset_all()`：`plug_out_monitor(-1, true, false)` 会按
/// 当前活动/期望数量逐块拔出，而不是只发一次拔出请求。
pub fn remove_all_virtual_displays() -> Result<(), PlatformError> {
    #[cfg(windows)]
    {
        let active = win::detect().1;
        let expected = expected_monitor_count();
        let count = active.max(expected);
        for _ in 0..count {
            let _ = win::plug_monitor(false);
        }
        EXPECTED_MONITORS.store(0, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err(PlatformError::Unsupported("虚拟显示驱动"))
    }
}

/// 当前系统是否具备使用虚拟显示驱动作为隐私屏降级方案的条件：
/// Windows 10 2004 及以上（IDD 驱动支持要求），且驱动已安装或可执行文件旁提供驱动包。
pub fn virtual_display_privacy_supported() -> bool {
    #[cfg(windows)]
    {
        if !win::is_win10_2004_or_newer() {
            return false;
        }
        let status = virtual_display_status();
        status.driver_installed || status.bundle_present
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// 虚拟显示隐私屏会话：把桌面切到虚拟显示器并暂时停用所有物理显示器，
/// 关闭时恢复原有显示拓扑（含物理主屏与主屏标志），并由 Drop 兜底恢复。
pub struct VirtualDisplayPrivacySession {
    #[cfg(windows)]
    inner: win::PrivacyDisplays,
    #[cfg(not(windows))]
    _private: (),
}

impl VirtualDisplayPrivacySession {
    /// 开启虚拟显示隐私屏：必要时插入一块虚拟显示器，切为主屏并停用物理显示器。
    pub fn activate() -> Result<Self, PlatformError> {
        #[cfg(windows)]
        {
            Ok(Self {
                inner: win::PrivacyDisplays::activate()?,
            })
        }
        #[cfg(not(windows))]
        {
            Err(PlatformError::Unsupported("虚拟显示驱动"))
        }
    }

    /// 恢复进入虚拟显示隐私屏前的物理显示器布局并拔出本会话插入的虚拟显示器。
    pub fn restore(&mut self) {
        #[cfg(windows)]
        {
            self.inner.restore();
        }
        #[cfg(not(windows))]
        {
            let _ = &mut self._private;
        }
    }
}

impl Drop for VirtualDisplayPrivacySession {
    fn drop(&mut self) {
        self.restore();
    }
}

/// 自动恢复：当本进程期望的虚拟显示器丢失（系统显示拓扑重置、驱动重启、
/// 休眠唤醒后设备掉线）时重新安装驱动并补齐虚拟显示器。
pub fn recover_virtual_displays() -> Result<VirtualDisplayRecovery, PlatformError> {
    #[cfg(windows)]
    {
        let expected = expected_monitor_count();
        let before = win::detect().1;
        if expected == 0 || before >= expected {
            return Ok(VirtualDisplayRecovery {
                recovered: false,
                before,
                after: before,
            });
        }
        win::ensure_driver_installed()?;
        let mut after = before;
        for _ in before..expected {
            if let Err(e) = win::plug_monitor(true) {
                log::warn!("自动恢复虚拟显示器失败: {e}");
                break;
            }
            after += 1;
        }
        if after < expected {
            return Err(PlatformError::Api(format!(
                "虚拟显示器自动恢复不完整：期望 {expected} 块，实际 {after} 块"
            )));
        }
        log::info!("已自动恢复虚拟显示器（{before} -> {after}）");
        Ok(VirtualDisplayRecovery {
            recovered: true,
            before,
            after,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = EXPECTED_MONITORS;
        Err(PlatformError::Unsupported("虚拟显示驱动"))
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::process::CommandExt;
    use std::ptr::{null, null_mut};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, GENERIC_READ, GENERIC_WRITE, GetLastError,
        INVALID_HANDLE_VALUE, POINTL,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        CDS_NORESET, CDS_RESET, CDS_SET_PRIMARY, CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW,
        DEVMODEW, DISP_CHANGE_SUCCESSFUL, DISPLAY_DEVICE_ACTIVE, DISPLAY_DEVICE_MIRRORING_DRIVER,
        DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW, DM_PELSHEIGHT, DM_PELSWIDTH, DM_POSITION,
        ENUM_CURRENT_SETTINGS, ENUM_REGISTRY_SETTINGS, EnumDisplayDevicesW, EnumDisplaySettingsExW,
        EnumDisplaySettingsW,
    };
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

    use super::{
        AMYUNI_DEVICE_STRING, AMYUNI_INTERFACE_GUID, DRIVER_DIR_NAME, DRIVER_INF_NAME, HARDWARE_ID,
        INSTALLER_EXE_NAME, MAX_VIRTUAL_DISPLAYS, PLUG_MONITOR_IOCTL, find_driver_bundle,
        plug_in_virtual_display, plug_out_virtual_display,
    };
    use crate::PlatformError;

    /// 枚举显示设备，返回（驱动是否安装、活动虚拟显示器数量、活动显示器总数）。
    pub(super) fn detect() -> (bool, usize) {
        let mut installed = false;
        let mut active = 0usize;
        let mut index = 0u32;
        loop {
            let mut device: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
            device.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            // SAFETY: device 为合法可写结构体，索引递增直到返回 0。
            let ok = unsafe { EnumDisplayDevicesW(null(), index, &mut device, 0) };
            if ok == 0 {
                break;
            }
            let name: String = String::from_utf16_lossy(&device.DeviceString)
                .trim_end_matches('\0')
                .to_string();
            if name.contains(AMYUNI_DEVICE_STRING) {
                installed = true;
                if device.StateFlags & 0x1 != 0 {
                    // DISPLAY_DEVICE_ACTIVE = 0x1
                    active += 1;
                }
            }
            index += 1;
        }
        (installed, active)
    }

    fn run_installer(args: &[&str], work_dir: &std::path::Path) -> Result<(), PlatformError> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let exe = work_dir.join(INSTALLER_EXE_NAME);
        let output = std::process::Command::new(&exe)
            .args(args)
            .current_dir(work_dir)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| PlatformError::Api(format!("启动设备安装器失败: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(PlatformError::Api(format!(
                "设备安装器返回失败（{}）：{}{}",
                output.status,
                stdout.trim(),
                stderr.trim()
            )));
        }
        Ok(())
    }

    pub(super) fn ensure_driver_installed() -> Result<(), PlatformError> {
        let (installed, _) = detect();
        if installed {
            return Ok(());
        }
        let Some(dir) = find_driver_bundle() else {
            return Err(PlatformError::Api(format!(
                "未找到虚拟显示驱动包（应位于可执行文件旁的 {DRIVER_DIR_NAME}/，包含 {INSTALLER_EXE_NAME} 与 {DRIVER_INF_NAME}）"
            )));
        };
        log::info!("首次使用虚拟显示驱动，调用设备安装器安装 {HARDWARE_ID}");
        // deviceinstaller64.exe 在 64 位系统上异步安装驱动，需轮询等待设备出现
        let install_arg = format!("install {DRIVER_INF_NAME} {HARDWARE_ID}");
        let args: Vec<&str> = install_arg.split_whitespace().collect();
        run_installer(&args, &dir)?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if detect().0 {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Err(PlatformError::Api(
            "虚拟显示驱动安装超时，请确认以管理员身份运行并允许安装驱动".to_string(),
        ))
    }

    /// 打开 Amyuni 虚拟显示设备接口。
    fn open_interface() -> Result<windows_sys::Win32::Foundation::HANDLE, PlatformError> {
        // SAFETY: 以下均为标准 SetupAPI 设备接口枚举与打开流程。
        unsafe {
            let dev_info = SetupDiGetClassDevsW(
                &AMYUNI_INTERFACE_GUID,
                null(),
                null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            );
            if dev_info == 0 || dev_info == INVALID_HANDLE_VALUE as isize {
                return Err(PlatformError::Api(format!(
                    "枚举虚拟显示设备接口失败: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let mut interface_data: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
            interface_data.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
            let ok = SetupDiEnumDeviceInterfaces(
                dev_info,
                null_mut(),
                &AMYUNI_INTERFACE_GUID,
                0,
                &mut interface_data,
            );
            if ok == 0 {
                SetupDiDestroyDeviceInfoList(dev_info);
                return Err(PlatformError::Api(format!(
                    "未找到已安装的 Amyuni 虚拟显示设备接口: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let mut required = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &interface_data,
                null_mut(),
                0,
                &mut required,
                null_mut(),
            );
            if required == 0 {
                SetupDiDestroyDeviceInfoList(dev_info);
                return Err(PlatformError::Api(
                    "获取虚拟显示设备接口路径长度失败".to_string(),
                ));
            }
            let mut buf: Vec<u8> = vec![0u8; required as usize];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            let ok = SetupDiGetDeviceInterfaceDetailW(
                dev_info,
                &interface_data,
                detail,
                required,
                &mut required,
                null_mut(),
            );
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                SetupDiDestroyDeviceInfoList(dev_info);
                return Err(PlatformError::Api(format!(
                    "获取虚拟显示设备接口路径失败: {err}"
                )));
            }
            let path_ptr = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let handle = CreateFileW(
                path_ptr,
                GENERIC_READ | GENERIC_WRITE,
                0,
                null_mut(),
                OPEN_EXISTING,
                0,
                null_mut(),
            );
            SetupDiDestroyDeviceInfoList(dev_info);
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                return Err(PlatformError::Api(format!(
                    "打开虚拟显示设备失败: {}",
                    std::io::Error::last_os_error()
                )));
            }
            Ok(handle)
        }
    }

    /// 向驱动发送插入（`add=true`）或拔出虚拟显示器的控制命令。
    pub(super) fn plug_monitor(add: bool) -> Result<(), PlatformError> {
        let handle = open_interface()?;
        let mut input = [0u8; 4];
        if add {
            input[0] = 0x10;
        }
        let mut returned = 0u32;
        // SAFETY: handle 为有效设备句柄，input 为 4 字节驱动约定缓冲区。
        let ok = unsafe {
            DeviceIoControl(
                handle,
                PLUG_MONITOR_IOCTL,
                input.as_ptr() as *const _,
                input.len() as u32,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        let err = if ok == 0 {
            Some(std::io::Error::last_os_error())
        } else {
            None
        };
        // SAFETY: 关闭已打开的设备句柄。
        unsafe {
            CloseHandle(handle);
        }
        match err {
            Some(e) => Err(PlatformError::Api(format!(
                "发送虚拟显示器{}命令失败（错误码 {}）",
                if add { "插入" } else { "拔出" },
                e.raw_os_error().unwrap_or(0)
            ))),
            None => {
                // 等待显示器数量变化（最多 3 秒），但命令成功即视为成功
                let before = detect().1;
                let deadline = Instant::now() + Duration::from_secs(3);
                while Instant::now() < deadline {
                    let after = detect().1;
                    if after != before {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(())
            }
        }
    }

    /// 当前系统是否为 Windows 10 2004（build 19041）及以上。
    pub(super) fn is_win10_2004_or_newer() -> bool {
        #[repr(C)]
        struct OsVersionInfoW {
            size: u32,
            major: u32,
            minor: u32,
            build: u32,
            platform_id: u32,
            csd_version: [u16; 128],
        }
        unsafe {
            let ntdll_name = "ntdll.dll".encode_utf16().chain([0]).collect::<Vec<u16>>();
            let ntdll = GetModuleHandleW(ntdll_name.as_ptr());
            if ntdll.is_null() {
                return false;
            }
            let Some(proc) = GetProcAddress(ntdll, c"RtlGetVersion".as_ptr() as *const u8) else {
                return false;
            };
            let rtl_get_version: unsafe extern "system" fn(*mut OsVersionInfoW) -> i32 =
                std::mem::transmute(proc);
            let mut info = OsVersionInfoW {
                size: std::mem::size_of::<OsVersionInfoW>() as u32,
                major: 0,
                minor: 0,
                build: 0,
                platform_id: 0,
                csd_version: [0; 128],
            };
            if rtl_get_version(&mut info) != 0 {
                return false;
            }
            info.major > 10 || (info.major == 10 && info.build >= 19041)
        }
    }

    /// 把固定长度的设备名转为以 0 结尾的 UTF-16 名称。
    fn wide_name(name: &[u16; 32]) -> Vec<u16> {
        let mut out: Vec<u16> = name.iter().copied().take_while(|c| *c != 0).collect();
        out.push(0);
        out
    }

    fn decode_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    /// 枚举当前活动的显示输出及其模式；过滤镜像驱动与未激活设备。
    fn active_displays() -> Vec<SavedDisplay> {
        let mut displays = Vec::new();
        let mut index = 0u32;
        loop {
            let mut dd: DISPLAY_DEVICEW = unsafe { std::mem::zeroed() };
            dd.cb = std::mem::size_of::<DISPLAY_DEVICEW>() as u32;
            // SAFETY: dd 为合法可写结构体，索引递增直到 API 返回 0。
            let ok = unsafe { EnumDisplayDevicesW(null(), index, &mut dd, 0) };
            if ok == 0 {
                break;
            }
            index += 1;
            if dd.StateFlags & DISPLAY_DEVICE_ACTIVE == 0
                || dd.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER != 0
            {
                continue;
            }
            let name = wide_name(&dd.DeviceName);
            let mut dm = DEVMODEW::default();
            dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            dm.dmDriverExtra = 0;
            // SAFETY: name、dm 为合法缓冲区。
            let current =
                unsafe { EnumDisplaySettingsExW(name.as_ptr(), ENUM_CURRENT_SETTINGS, &mut dm, 0) };
            if current == 0 {
                dm = DEVMODEW::default();
                dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
                dm.dmDriverExtra = 0;
                // SAFETY: 同上，回退到注册表中的显示模式。
                let reg = unsafe {
                    EnumDisplaySettingsExW(name.as_ptr(), ENUM_REGISTRY_SETTINGS, &mut dm, 0)
                };
                if reg == 0 {
                    continue;
                }
            }
            let device_string = decode_wide(&dd.DeviceString);
            displays.push(SavedDisplay {
                name: dd.DeviceName,
                dm,
                primary: dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE != 0,
                virtual_display: device_string.contains(AMYUNI_DEVICE_STRING),
            });
        }
        displays
    }

    /// 在候选分辨率中挑选与目标最接近且不低于 1920x1080 的模式。
    pub(super) fn closest_mode_choice(
        modes: &[(u32, u32)],
        target: (u32, u32),
    ) -> Option<(u32, u32)> {
        let target_area = target.0 as u64 * target.1 as u64;
        modes
            .iter()
            .copied()
            .filter(|&(w, h)| w >= 1920 && h >= 1080)
            .min_by_key(|&(w, h)| {
                (
                    (w as u64 * h as u64).abs_diff(target_area),
                    w.abs_diff(target.0) + h.abs_diff(target.1),
                )
            })
    }

    /// 为虚拟显示器查找最接近目标分辨率的完整模式。
    fn find_virtual_mode(name: &[u16; 32], target: (u32, u32)) -> Option<DEVMODEW> {
        let wide = wide_name(name);
        let mut candidates: Vec<(u32, u32, DEVMODEW)> = Vec::new();
        let mut index = 0u32;
        loop {
            let mut dm = DEVMODEW::default();
            dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            dm.dmDriverExtra = 0;
            // SAFETY: wide 与 dm 合法，索引递增直到枚举结束。
            let ok = unsafe { EnumDisplaySettingsW(wide.as_ptr(), index, &mut dm) };
            if ok == 0 {
                break;
            }
            index += 1;
            if dm.dmPelsWidth >= 1920 && dm.dmPelsHeight >= 1080 {
                let exists = candidates
                    .iter()
                    .any(|(w, h, _)| *w == dm.dmPelsWidth && *h == dm.dmPelsHeight);
                if !exists {
                    candidates.push((dm.dmPelsWidth, dm.dmPelsHeight, dm));
                }
            }
        }
        let sizes: Vec<(u32, u32)> = candidates.iter().map(|(w, h, _)| (*w, *h)).collect();
        let chosen = closest_mode_choice(&sizes, target)?;
        candidates
            .into_iter()
            .find(|(w, h, _)| (*w, *h) == chosen)
            .map(|(_, _, dm)| dm)
    }

    fn apply_display(name: &[u16; 32], dm: &DEVMODEW, flags: u32) -> Result<(), PlatformError> {
        let wide = wide_name(name);
        // SAFETY: wide、dm 与 flags 均符合 ChangeDisplaySettingsExW 约定。
        let rc = unsafe {
            ChangeDisplaySettingsExW(wide.as_ptr(), dm as *const _, null_mut(), flags, null())
        };
        if rc == DISP_CHANGE_SUCCESSFUL {
            Ok(())
        } else {
            Err(PlatformError::Api(format!(
                "切换显示器显示设置失败（错误码 {rc}）"
            )))
        }
    }

    fn commit_display(flags: u32) -> Result<(), PlatformError> {
        // SAFETY: 传入空设备名与空模式表示应用之前登记的显示拓扑变更。
        let rc = unsafe { ChangeDisplaySettingsExW(null(), null(), null_mut(), flags, null()) };
        if rc == DISP_CHANGE_SUCCESSFUL {
            Ok(())
        } else {
            Err(PlatformError::Api(format!(
                "提交显示拓扑变更失败（错误码 {rc}）"
            )))
        }
    }

    #[derive(Clone)]
    pub(super) struct SavedDisplay {
        name: [u16; 32],
        dm: DEVMODEW,
        primary: bool,
        virtual_display: bool,
    }

    /// 虚拟显示隐私屏期间保存的显示拓扑快照。
    pub(super) struct PrivacyDisplays {
        physical: Vec<SavedDisplay>,
        virtual_displays: Vec<SavedDisplay>,
        added_by_us: bool,
        active: bool,
    }

    impl PrivacyDisplays {
        pub(super) fn activate() -> Result<Self, PlatformError> {
            let mut displays = active_displays();
            let mut added_by_us = false;
            if !displays.iter().any(|d| d.virtual_display) {
                plug_in_virtual_display()?;
                added_by_us = true;
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    displays = active_displays();
                    if displays.iter().any(|d| d.virtual_display) {
                        break;
                    }
                    if Instant::now() >= deadline {
                        let _ = plug_out_virtual_display();
                        return Err(PlatformError::Api(
                            "虚拟显示器插入后未在 5 秒内出现在系统中".to_string(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
            let physical: Vec<SavedDisplay> = displays
                .iter()
                .filter(|d| !d.virtual_display)
                .cloned()
                .collect();
            let virtual_displays: Vec<SavedDisplay> = displays
                .iter()
                .filter(|d| d.virtual_display)
                .cloned()
                .collect();
            if physical.is_empty() {
                if added_by_us {
                    let _ = plug_out_virtual_display();
                }
                return Err(PlatformError::Api(
                    "未检测到物理显示器，无需启用虚拟显示隐私屏".to_string(),
                ));
            }
            if virtual_displays.is_empty() {
                if added_by_us {
                    let _ = plug_out_virtual_display();
                }
                return Err(PlatformError::Api("未检测到可用的虚拟显示器".to_string()));
            }
            let mut session = Self {
                physical,
                virtual_displays,
                added_by_us,
                active: true,
            };
            if let Err(e) = session.switch_to_virtual() {
                session.restore();
                return Err(e);
            }
            Ok(session)
        }

        fn switch_to_virtual(&mut self) -> Result<(), PlatformError> {
            let target = self
                .physical
                .iter()
                .find(|d| d.primary)
                .map(|d| (d.dm.dmPelsWidth, d.dm.dmPelsHeight))
                .filter(|&(w, h)| w >= 1920 && h >= 1080)
                .unwrap_or((1920, 1080));
            let first = &self.virtual_displays[0];
            let mut primary_dm = find_virtual_mode(&first.name, target).unwrap_or(first.dm);
            // 记录虚拟屏原位置，并按 RustDesk 的做法把其余显示输出的坐标平移到以虚拟屏为原点
            let offx = unsafe { primary_dm.Anonymous1.Anonymous2.dmPosition.x };
            let offy = unsafe { primary_dm.Anonymous1.Anonymous2.dmPosition.y };
            primary_dm.Anonymous1.Anonymous2.dmPosition = POINTL { x: 0, y: 0 };
            primary_dm.dmFields |= DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT;
            apply_display(
                &first.name,
                &primary_dm,
                CDS_UPDATEREGISTRY | CDS_NORESET | CDS_SET_PRIMARY,
            )?;
            for display in self.virtual_displays.iter().skip(1) {
                let mut dm = display.dm;
                // SAFETY: 修改 DEVMODEW 的联合体位置字段。
                unsafe {
                    dm.Anonymous1.Anonymous2.dmPosition.x -= offx;
                    dm.Anonymous1.Anonymous2.dmPosition.y -= offy;
                }
                dm.dmFields |= DM_POSITION;
                apply_display(&display.name, &dm, CDS_UPDATEREGISTRY | CDS_NORESET)?;
            }
            for display in &self.physical {
                let mut dm = display.dm;
                dm.Anonymous1.Anonymous2.dmPosition = POINTL { x: 10000, y: 10000 };
                dm.dmPelsWidth = 0;
                dm.dmPelsHeight = 0;
                dm.dmFields |= DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT;
                apply_display(&display.name, &dm, CDS_UPDATEREGISTRY | CDS_NORESET)?;
            }
            commit_display(CDS_RESET)
        }

        pub(super) fn restore(&mut self) {
            if !self.active {
                return;
            }
            self.active = false;
            restore_saved_displays(&self.physical);
            restore_saved_displays(&self.virtual_displays);
            if let Err(e) = commit_display(0) {
                log::warn!("恢复显示拓扑失败，尝试强制重置: {e}");
                if let Err(e2) = commit_display(CDS_RESET) {
                    log::warn!("强制重置显示拓扑也失败: {e2}");
                }
            }
            if self.added_by_us {
                if let Err(e) = plug_out_virtual_display() {
                    log::warn!("拔出隐私屏虚拟显示器失败: {e}");
                }
            }
            self.physical.clear();
            self.virtual_displays.clear();
        }
    }

    impl Drop for PrivacyDisplays {
        fn drop(&mut self) {
            self.restore();
        }
    }

    fn restore_saved_displays(displays: &[SavedDisplay]) {
        for display in displays {
            let flags = if display.primary {
                CDS_UPDATEREGISTRY | CDS_NORESET | CDS_SET_PRIMARY
            } else {
                CDS_UPDATEREGISTRY | CDS_NORESET
            };
            if let Err(e) = apply_display(&display.name, &display.dm, flags) {
                log::warn!("恢复显示器显示模式失败: {e}");
            }
        }
    }

    #[allow(dead_code)]
    fn _assert_max() {
        let _ = MAX_VIRTUAL_DISPLAYS;
    }

    // 保留未使用导入的编译断言（错误码常量在部分 windows-sys 版本中未导出时便于排查）
    #[allow(dead_code)]
    fn _error_consts() -> u32 {
        const _: i32 = ERROR_INSUFFICIENT_BUFFER as i32;
        let _ = GetLastError;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn 虚拟屏模式选择不低于1080p且最接近目标的分辨率() {
        let modes = [(1024, 768), (1920, 1080), (2560, 1440), (3840, 2160)];
        assert_eq!(
            win::closest_mode_choice(&modes, (1920, 1080)),
            Some((1920, 1080))
        );
        assert_eq!(
            win::closest_mode_choice(&modes, (2560, 1600)),
            Some((2560, 1440))
        );
        assert_eq!(
            win::closest_mode_choice(&[(1280, 720), (1600, 900)], (1920, 1080)),
            None
        );
    }

    #[test]
    fn 驱动包路径判断要求安装器与_inf_同时存在() {
        let tmp = std::env::temp_dir().join(format!(
            "restdesk-vdisp-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = tmp.join(DRIVER_DIR_NAME);
        assert_eq!(find_driver_bundle_in(&tmp), None);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            find_driver_bundle_in(&tmp),
            None,
            "只有驱动目录不算完整驱动包"
        );
        std::fs::write(dir.join(INSTALLER_EXE_NAME), b"").unwrap();
        assert_eq!(
            find_driver_bundle_in(&tmp),
            None,
            "缺少 INF 文件不算完整驱动包"
        );
        std::fs::write(dir.join(DRIVER_INF_NAME), b"").unwrap();
        assert_eq!(find_driver_bundle_in(&tmp), Some(dir));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn 驱动状态快照在测试环境可安全查询() {
        let status = virtual_display_status();
        if status.bundle_dir.is_none() {
            assert!(!status.bundle_present);
        }
        #[cfg(not(windows))]
        {
            assert!(!status.driver_installed);
            assert_eq!(status.active_monitors, 0);
            assert!(matches!(
                plug_in_virtual_display(),
                Err(PlatformError::Unsupported(_))
            ));
            assert!(matches!(
                ensure_driver_installed(),
                Err(PlatformError::Unsupported(_))
            ));
            assert!(!virtual_display_supported());
            assert_eq!(virtual_display_active_count(), 0);
            assert!(matches!(
                remove_all_virtual_displays(),
                Err(PlatformError::Unsupported(_))
            ));
        }
    }

    #[test]
    fn 虚拟显示器能力与活动数量查询可安全调用() {
        let _ = virtual_display_supported();
        let _ = virtual_display_active_count();
    }

    #[test]
    fn 期望数量上限与默认状态一致() {
        assert_eq!(expected_monitor_count(), 0);
        assert!(MAX_VIRTUAL_DISPLAYS >= 1);
    }
}
