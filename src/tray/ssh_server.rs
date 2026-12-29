//! On-demand local SSH checks and explicitly authorized Windows setup.
use anyhow::{Result, ensure};
use serde_json::Value;
#[cfg(unix)]
use serde_json::json;

#[cfg(test)]
#[path = "ssh_server/tests.rs"]
mod tests;
#[cfg(windows)]
#[path = "ssh_server/windows.rs"]
mod windows;

/// Reports the Windows server state or Unix client availability without elevation.
/// A Windows probe error is distinct from an absent service. The local public
/// key fingerprint is empty when unavailable.
pub fn status() -> Result<Value> {
    #[cfg(windows)]
    {
        windows::status()
    }
    #[cfg(unix)]
    {
        use std::{env, os::unix::fs::PermissionsExt};
        let installed = env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .chain([std::path::PathBuf::from("/usr/bin")])
            .any(|dir| {
                dir.is_absolute()
                    && dir
                        .join("ssh")
                        .metadata()
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            });
        Ok(json!({
            "windows":false, "installed":installed, "running":false, "automatic":false,
            "port":22, "fingerprint":"",
            "message":if installed { "已安装 OpenSSH 客户端" } else { "未检测到 OpenSSH 客户端" }
        }))
    }
}

/// Requires a literal boolean confirmation. Returns a fresh status after
/// successful setup or an error on refusal, timeout or failed verification.
/// Run off the UI thread. A timeout never terminates Windows servicing.
pub fn install(req: &Value) -> Result<Value> {
    ensure!(req["confirm"] == true, "请先确认启用本机 OpenSSH Server");
    #[cfg(windows)]
    {
        let before = status()?;
        if before["running"] == true {
            return Ok(before);
        }
        windows::elevate()?;
        let after = status()?;
        ensure!(
            after["running"] == true && after["automatic"] == true,
            "未能确认 OpenSSH Server 已启动并设置为自动启动，请刷新状态"
        );
        Ok(after)
    }
    #[cfg(not(windows))]
    anyhow::bail!("仅支持在 Windows 上安装 OpenSSH Server")
}

#[cfg(any(test, windows))]
const INSTALLER: &str = include_str!("ssh_server/install.ps1");

/// Map the fixed elevated program's exit codes without trusting stdout,
/// temporary files or shell arguments supplied by the requesting UI.
#[cfg(any(test, windows))]
fn setup_result(code: u32) -> Result<()> {
    let message = match code {
        0 => return Ok(()),
        11 => "发现已有 SSH 配置、防火墙规则或端口占用，未安装，请先核对系统设置",
        12 => "无法确认防火墙仅允许专用和域网络的本地子网，未启动服务",
        13 => "系统无法安装 OpenSSH Server，请检查 Windows 更新与可选功能",
        14 => "未找到系统自带的 sshd 服务或无法启动，请检查系统服务",
        15 => "Windows 要求重启才能完成安装，请重启后再次启用",
        16 => "安装保护规则仍在阻止端口 22，请联系管理员核对 LANHub-OpenSSH-Setup-Block",
        _ => "OpenSSH Server 设置失败，请检查管理员权限和系统服务",
    };
    anyhow::bail!("{message}（{code}）")
}
