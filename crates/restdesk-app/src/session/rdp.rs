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

/// 启动本机 `mstsc` 连接 `localhost:<port>`；若提供凭据则先写入 `localhost` 凭据。
pub fn launch_rdp_client(
    port: u16,
    display_name: &str,
    username: &str,
    password: &str,
) -> Result<(), String> {
    let _display_name = sanitize_display_name(display_name);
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
            Ok(_child) => Ok(()),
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
}
