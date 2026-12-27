//! Windows 文件/文件夹选择对话框（`GetOpenFileNameW`、`SHBrowseForFolderW` 等）与选择结果解析。
//!
//! 解析逻辑抽成纯函数 [`parse_open_file_buffer`]，便于在无窗口环境下单元测试；
//! 非 Windows 平台返回空结果（远程会话中的“发送文件”等入口仅在 Windows 上可用）。

use std::path::{Path, PathBuf};

/// 解析 `GetOpenFileNameW` 多选缓冲按 NUL 切分后的结果：
/// - 空列表：用户取消或没有选择；
/// - 仅 1 项：单选，该项即完整路径；
/// - 多项：首项是所在目录，后续各项是文件名，需拼接为完整路径。
pub fn parse_open_file_buffer(items: &[String]) -> Vec<PathBuf> {
    match items.len() {
        0 => Vec::new(),
        1 => {
            if items[0].is_empty() {
                Vec::new()
            } else {
                vec![PathBuf::from(&items[0])]
            }
        }
        _ => {
            let dir = PathBuf::from(&items[0]);
            items[1..]
                .iter()
                .filter(|name| !name.is_empty())
                .map(|name| dir.join(name))
                .collect()
        }
    }
}

/// 弹出系统“打开文件”对话框让用户选择一个或多个文件；取消时返回空列表。
#[cfg(windows)]
pub fn pick_files() -> Vec<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY,
        OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    // 32K 个宽字符的路径缓冲，足够一次选择大量文件
    const BUF_LEN: usize = 32 * 1024;

    let mut buf = vec![0u16; BUF_LEN];
    // 过滤器与标题都需要以双 NUL 结尾
    let filter: Vec<u16> = "所有文件\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "选择要发送的文件\0".encode_utf16().collect();

    // SAFETY: OPENFILENAMEW 为纯 C 结构体，全零初始化后按官方字段填充；
    // 缓冲、过滤器与标题在调用期间均保持有效。
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrTitle = title.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = BUF_LEN as u32;
    ofn.Flags = OFN_ALLOWMULTISELECT
        | OFN_EXPLORER
        | OFN_FILEMUSTEXIST
        | OFN_PATHMUSTEXIST
        | OFN_NOCHANGEDIR
        | OFN_HIDEREADONLY;

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return Vec::new();
    }

    // 缓冲以双 NUL 结尾：按 NUL 切分成字符串列表后交给纯函数解析
    let mut items: Vec<String> = Vec::new();
    let mut start = 0usize;
    while start < buf.len() {
        let Some(rel_end) = buf[start..].iter().position(|&c| c == 0) else {
            break;
        };
        if rel_end == 0 {
            break;
        }
        let end = start + rel_end;
        items.push(String::from_utf16_lossy(&buf[start..end]));
        start = end + 1;
    }
    parse_open_file_buffer(&items)
}

/// 文件夹选择回调：对话框初始化完成后定位到调用方指定的初始目录。
#[cfg(windows)]
unsafe extern "system" fn init_folder_selection(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    _lparam: windows_sys::Win32::Foundation::LPARAM,
    lpdata: windows_sys::Win32::Foundation::LPARAM,
) -> i32 {
    use windows_sys::Win32::UI::Shell::{BFFM_INITIALIZED, BFFM_SETSELECTIONW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;

    if msg == BFFM_INITIALIZED && lpdata != 0 {
        // wParam = TRUE 表示 lpdata 是目录路径字符串；lpdata 生命周期覆盖整个模态对话框调用
        unsafe {
            SendMessageW(hwnd, BFFM_SETSELECTIONW, 1, lpdata);
        }
    }
    0
}

/// 弹出系统文件夹选择对话框，支持自定义标题与初始目录；取消时返回 `None`。
#[cfg(windows)]
pub fn pick_directory(title: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{
        BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS, BROWSEINFOW, SHBrowseForFolderW,
        SHGetPathFromIDListW,
    };

    // 显示名缓冲：max_path * 4 个宽字符足够长路径显示
    let mut display_name = vec![0u16; 1024];
    let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let initial_wide: Vec<u16> = initial_dir
        .filter(|p| p.is_dir())
        .map(|p| {
            p.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        })
        .unwrap_or_default();
    // SAFETY: BROWSEINFOW 为纯 C 结构体，全零初始化后填充字段；title、初始目录与显示名缓冲在调用期间有效。
    let mut bi: BROWSEINFOW = unsafe { std::mem::zeroed() };
    bi.pszDisplayName = display_name.as_mut_ptr();
    bi.lpszTitle = title.as_ptr();
    bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;
    if !initial_wide.is_empty() {
        bi.lpfn = Some(init_folder_selection);
        bi.lParam = initial_wide.as_ptr() as isize;
    }

    let pidl = unsafe { SHBrowseForFolderW(&bi) };
    if pidl.is_null() {
        return None;
    }
    let mut path_buf = vec![0u16; 32 * 1024];
    let ok = unsafe { SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) };
    // PIDL 由 Shell 分配，必须用 CoTaskMemFree 释放
    unsafe { CoTaskMemFree(pidl as *const core::ffi::c_void) };
    if ok == 0 {
        return None;
    }
    let len = path_buf.iter().position(|&c| c == 0).unwrap_or(0);
    if len == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&path_buf[..len]);
    Some(PathBuf::from(path))
}

/// 非 Windows 平台没有系统文件夹对话框，直接返回 `None`。
#[cfg(not(windows))]
pub fn pick_directory(_title: &str, _initial_dir: Option<&Path>) -> Option<PathBuf> {
    None
}

/// 弹出系统“选择文件夹”对话框让用户选择要发送的目录；取消时返回空列表。
pub fn pick_folder() -> Vec<PathBuf> {
    pick_directory("选择要发送的文件夹", None)
        .into_iter()
        .collect()
}

/// 统一把截图保存路径的扩展名规范为 `.png`（用户填写其它扩展名或无扩展名时自动替换）。
pub fn ensure_png_extension(path: PathBuf) -> PathBuf {
    ensure_extension(path, "png")
}

/// 统一把诊断包保存路径的扩展名规范为 `.zip`。
pub fn ensure_zip_extension(path: PathBuf) -> PathBuf {
    ensure_extension(path, "zip")
}

fn ensure_extension(path: PathBuf, ext: &str) -> PathBuf {
    let is_ext = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(ext));
    if is_ext {
        path
    } else {
        path.with_extension(ext)
    }
}

/// 弹出系统“另存为”对话框的公共实现。
#[cfg(windows)]
fn pick_save_file(
    default_name: &str,
    title_text: &str,
    filter_text: &str,
    ext: &str,
) -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    const BUF_LEN: usize = 32 * 1024;
    let mut buf = vec![0u16; BUF_LEN];
    let default_wide: Vec<u16> = default_name.encode_utf16().collect();
    if default_wide.len() < BUF_LEN {
        buf[..default_wide.len()].copy_from_slice(&default_wide);
    }
    let filter: Vec<u16> = filter_text.encode_utf16().collect();
    let title: Vec<u16> = title_text
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let ext: Vec<u16> = ext.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: OPENFILENAMEW 全零初始化后按官方字段填充；缓冲、过滤器、标题与扩展名在调用期间保持有效。
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrTitle = title.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = BUF_LEN as u32;
    ofn.lpstrDefExt = ext.as_ptr();
    ofn.nFilterIndex = 1;
    ofn.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY;

    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

/// 弹出系统“另存为”对话框让用户选择截图保存位置；取消时返回 `None`。
#[cfg(windows)]
pub fn pick_save_png(default_name: &str) -> Option<PathBuf> {
    pick_save_file(
        default_name,
        "保存远程截图",
        "PNG 图片\0*.png\0所有文件\0*.*\0\0",
        "png",
    )
    .map(ensure_png_extension)
}

/// 弹出系统“另存为”对话框让用户选择诊断包保存位置；取消时返回 `None`。
#[cfg(windows)]
pub fn pick_save_zip(default_name: &str) -> Option<PathBuf> {
    pick_save_file(
        default_name,
        "保存脱敏诊断包",
        "ZIP 压缩包\0*.zip\0所有文件\0*.*\0\0",
        "zip",
    )
    .map(ensure_zip_extension)
}

/// 非 Windows 平台没有系统另存为对话框，直接返回 `None`。
#[cfg(not(windows))]
pub fn pick_save_png(_default_name: &str) -> Option<PathBuf> {
    None
}

/// 非 Windows 平台没有系统另存为对话框，直接返回 `None`。
#[cfg(not(windows))]
pub fn pick_save_zip(_default_name: &str) -> Option<PathBuf> {
    None
}

/// 非 Windows 平台没有系统文件对话框，直接返回空列表。
#[cfg(not(windows))]
pub fn pick_files() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 单选时返回完整路径() {
        let got = parse_open_file_buffer(&strs(&[r"C:\Users\me\报告.pdf"]));
        assert_eq!(got, vec![PathBuf::from(r"C:\Users\me\报告.pdf")]);
    }

    #[test]
    fn 多选时首项为目录其余为文件名() {
        let got = parse_open_file_buffer(&strs(&[
            r"C:\Users\me\Desktop",
            "a.txt",
            "中文 文件.docx",
            "c.bin",
        ]));
        assert_eq!(
            got,
            vec![
                PathBuf::from(r"C:\Users\me\Desktop\a.txt"),
                PathBuf::from(r"C:\Users\me\Desktop\中文 文件.docx"),
                PathBuf::from(r"C:\Users\me\Desktop\c.bin"),
            ]
        );
    }

    #[test]
    fn 空结果或空名称被忽略() {
        assert!(parse_open_file_buffer(&[]).is_empty());
        assert!(parse_open_file_buffer(&strs(&[""]).to_vec()).is_empty());
        // 多选场景下空文件名跳过
        let got = parse_open_file_buffer(&strs(&[r"D:\data", "", "x.txt"]));
        assert_eq!(got, vec![PathBuf::from(r"D:\data\x.txt")]);
    }

    #[test]
    fn 截图路径自动规范为png扩展名() {
        assert_eq!(
            ensure_png_extension(PathBuf::from(r"C:\tmp\shot.png")),
            PathBuf::from(r"C:\tmp\shot.png")
        );
        assert_eq!(
            ensure_png_extension(PathBuf::from(r"C:\tmp\shot.PNG")),
            PathBuf::from(r"C:\tmp\shot.PNG")
        );
        assert_eq!(
            ensure_png_extension(PathBuf::from(r"C:\tmp\shot")),
            PathBuf::from(r"C:\tmp\shot.png")
        );
        assert_eq!(
            ensure_png_extension(PathBuf::from(r"C:\tmp\shot.jpg")),
            PathBuf::from(r"C:\tmp\shot.png")
        );
    }

    #[test]
    fn 诊断包路径自动规范为zip扩展名() {
        assert_eq!(
            ensure_zip_extension(PathBuf::from(r"C:\tmp\diag.zip")),
            PathBuf::from(r"C:\tmp\diag.zip")
        );
        assert_eq!(
            ensure_zip_extension(PathBuf::from(r"C:\tmp\diag.ZIP")),
            PathBuf::from(r"C:\tmp\diag.ZIP")
        );
        assert_eq!(
            ensure_zip_extension(PathBuf::from(r"C:\tmp\diag")),
            PathBuf::from(r"C:\tmp\diag.zip")
        );
    }
}
