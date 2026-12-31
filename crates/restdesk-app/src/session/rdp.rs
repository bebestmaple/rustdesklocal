//! RDP 转发启动（参照 RustDesk `src/port_forward.rs` 的 `run_rdp`）。
//!
//! 经由端口转发隧道把本机回环临时端口映射到被控端 RDP 端口，再用系统 `mstsc`
//! 连接该本机端口；配置了凭据时先用 `cmdkey` 写入 `localhost` 的 Windows 凭据。

use std::process::Command;

/// 构造 `cmdkey` 写入凭据的参数；用户名与密码都为空时返回空列表（不写入凭据）。
pub fn cmdkey_add_args(username: &str, password: &str) -> Vec<String> {
    if username.is_empty() && password.is_empty() {
        return Vec::new();
    }
    let mut args = vec!["/generic:localhost".to_string()];
    if !username.is_empty() {
        args.push(format!("/user:{username}"));
    }
    if !password.is_empty() {
        args.push(format!("/pass:{password}"));
    }
    args
}

/// 清理用于展示的远端正机名（去掉控制字符并限制长度）。
pub fn sanitize_display_name(name: &str) -> String {
    name.chars().filter(|c| !c.is_control()).take(120).collect()
}

/// 生成 RDP 窗口标题：设备码（或别名）与其主机名，主机名缺失或相同则只显示身份。
pub fn rdp_display_name(identity: &str, hostname: &str) -> String {
    let identity = identity.trim();
    let hostname = hostname.trim();
    if hostname.is_empty() || hostname == identity {
        identity.to_owned()
    } else {
        format!("{identity} ({hostname})")
    }
}

/// 启动本机 `mstsc` 连接 `localhost:<port>`；若提供凭据则先写入 `localhost` 凭据。
pub fn launch_rdp_client(
    port: u16,
    display_name: &str,
    username: &str,
    password: &str,
) -> Result<(), String> {
    let display_name = sanitize_display_name(display_name);
    #[cfg(windows)]
    {
        // 参照 RustDesk：先清掉旧的 localhost 凭据，再按需写入本次凭据
        let _ = Command::new("cmdkey").arg("/delete:localhost").output();
        let args = cmdkey_add_args(username, password);
        if !args.is_empty() {
            let _ = Command::new("cmdkey").args(&args).output();
        }
        // 使用 /v 而不是生成 .rdp 文件：保留用户 Default.rdp 设置，也避免未签名文件警告或策略拦截
        match Command::new("mstsc")
            .arg(format!("/v:localhost:{port}"))
            .spawn()
        {
            Ok(child) => {
                // mstsc 会在连接/重连时把标题恢复成 localhost，后台线程持续追加重设直到进程退出
                set_rdp_window_title(child, display_name);
                Ok(())
            }
            Err(err) => {
                log::warn!("启动 mstsc 失败: {err}");
                Err(format!("启动 mstsc 失败：{err}"))
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (port, username, password);
        Err("仅 Windows 支持 RDP 转发".to_string())
    }
}

/// 持续把本次启动的 mstsc 窗口标题改成被控端名称（照搬 RustDesk `set_rdp_window_title`）。
#[cfg(windows)]
fn set_rdp_window_title(mut child: std::process::Child, name: String) {
    if name.is_empty() {
        return;
    }
    let process_id = child.id();
    // 只跟随自己启动的进程，并直到其退出，避免并发 RDP 会话互相改标题
    if let Err(err) = std::thread::Builder::new()
        .name("rdp-window-title".to_owned())
        .spawn(move || {
            let mut warned = false;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Err(err) => {
                        log::warn!("查询 mstsc 进程失败: {err}");
                        break;
                    }
                    Ok(None) => match set_process_rdp_window_title(process_id, &name) {
                        Ok(()) => warned = false,
                        Err(err) if !warned => {
                            log::warn!("设置 RDP 窗口标题失败: {err}");
                            warned = true;
                        }
                        Err(_) => {}
                    },
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        })
    {
        log::warn!("启动 RDP 窗口标题线程失败: {err}");
    }
}

#[cfg(windows)]
fn set_process_rdp_window_title(process_id: u32, name: &str) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
        IsWindowVisible, SetWindowTextW,
    };

    struct Context {
        process_id: u32,
        title: Vec<u16>,
        error: Option<std::io::Error>,
    }

    unsafe extern "system" fn enum_window(hwnd: HWND, lparam: LPARAM) -> i32 {
        unsafe {
            let context = &mut *(lparam as *mut Context);
            let mut window_process_id = 0;
            GetWindowThreadProcessId(hwnd, &mut window_process_id);
            if window_process_id != context.process_id || IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return 1;
            }
            let mut title = vec![0u16; len as usize + 1];
            let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
            if len > 0 && String::from_utf16_lossy(&title[..len as usize]).contains("localhost") {
                if SetWindowTextW(hwnd, context.title.as_ptr()) == 0 {
                    context.error = Some(std::io::Error::last_os_error());
                    return 0;
                }
            }
            1
        }
    }

    let mut context = Context {
        process_id,
        title: name.encode_utf16().chain(std::iter::once(0)).collect(),
        error: None,
    };
    let enumerated =
        unsafe { EnumWindows(Some(enum_window), &mut context as *mut Context as LPARAM) };
    if let Some(err) = context.error {
        return Err(err);
    }
    if enumerated == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmdkey参数按需写入用户名与密码() {
        assert!(cmdkey_add_args("", "").is_empty());
        assert_eq!(
            cmdkey_add_args("administrator", ""),
            vec!["/generic:localhost", "/user:administrator"]
        );
        assert_eq!(
            cmdkey_add_args("", "secret"),
            vec!["/generic:localhost", "/pass:secret"]
        );
        assert_eq!(
            cmdkey_add_args("user", "pwd"),
            vec!["/generic:localhost", "/user:user", "/pass:pwd"]
        );
    }

    #[test]
    fn rdp窗口标题名称过滤控制字符并截断() {
        let raw = format!("远控\n\t{}", "x".repeat(200));
        let name = sanitize_display_name(&raw);
        assert!(!name.contains('\n'));
        assert!(!name.contains('\t'));
        assert_eq!(name.chars().count(), 120);
    }

    #[test]
    fn rdp显示名使用设备码并附带主机名() {
        assert_eq!(
            rdp_display_name("123456789", "office-pc"),
            "123456789 (office-pc)"
        );
        assert_eq!(rdp_display_name("office-pc", "office-pc"), "office-pc");
        assert_eq!(rdp_display_name("123456789", "  "), "123456789");
        assert_eq!(rdp_display_name(" 123 ", " pc "), "123 (pc)");
    }
}
