//! 主窗口是否打开检测（参照 RustDesk `allow-only-conn-window-open` / `check_process`）。
//!
//! RustDesk 在后台服务模式检查同一用户会话中是否存在另一个主界面进程；
//! 本实现枚举当前桌面顶层窗口，匹配与当前可执行文件同名的其它进程（同会话 GUI 进程）。

#[cfg(windows)]
mod imp {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId};

    struct Search {
        self_pid: u32,
        exe_name: Vec<u16>,
        found: bool,
    }

    fn exe_basename(path: &str) -> Vec<u16> {
        let name = path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(path)
            .to_lowercase();
        name.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> i32 {
        let search = unsafe { &mut *(lparam as *mut Search) };
        if search.found {
            return 0;
        }
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid == 0 || pid == search.self_pid {
            return 1;
        }
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return 1;
        }
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size) };
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            return 1;
        }
        let path = OsString::from_wide(&buf[..size as usize])
            .to_string_lossy()
            .into_owned();
        if exe_basename(&path) == search.exe_name {
            search.found = true;
            return 0;
        }
        1
    }

    pub fn main_window_open() -> bool {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Some(name) = exe.file_name().map(|n| n.to_string_lossy().to_string()) else {
            return false;
        };
        let mut search = Search {
            self_pid: std::process::id(),
            exe_name: name.to_lowercase().encode_utf16().chain([0]).collect(),
            found: false,
        };
        unsafe {
            EnumWindows(Some(enum_proc), &mut search as *mut Search as LPARAM);
        }
        search.found
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn main_window_open() -> bool {
        false
    }
}

/// 同一桌面会话中是否存在另一个当前程序进程打开的顶层窗口。
pub fn is_main_window_open() -> bool {
    imp::main_window_open()
}
