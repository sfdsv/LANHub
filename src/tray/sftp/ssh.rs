//! Keep system OpenSSH responsible for configuration, known hosts and keys.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc::channel,
    thread,
    time::{Duration, Instant},
};

pub(super) fn safe_host(host: &str) -> bool {
    host.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':'))
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_:.-%".contains(&b))
}

fn safe_user(user: &str) -> bool {
    user.as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

pub fn validate_target(device: &Value) -> Result<()> {
    ensure!(device["host"].as_str().is_some_and(safe_host), "主机名无效");
    let user = &device["user"];
    ensure!(
        user.is_null() || user.as_str().is_some_and(|u| u.is_empty() || safe_user(u)),
        "用户名无效"
    );
    let port = &device["port"];
    ensure!(
        port.is_null() || port.as_u64().is_some_and(|n| n <= 65535),
        "端口无效"
    );
    Ok(())
}

pub(crate) fn executable() -> PathBuf {
    #[cfg(windows)]
    {
        // Git for Windows OpenSSH handles redirected binary pipes, including SFTP.
        for (base, rel) in [
            ("ProgramFiles", "Git/usr/bin/ssh.exe"),
            ("SystemRoot", "System32/OpenSSH/ssh.exe"),
        ] {
            if let Some(dir) = std::env::var_os(base) {
                let path = PathBuf::from(dir).join(rel);
                if path.is_absolute() && path.is_file() {
                    return path;
                }
            }
        }
    }
    PathBuf::from("ssh")
}

fn background() -> Command {
    let cmd = Command::new(executable());
    #[cfg(windows)]
    let cmd = {
        use std::os::windows::process::CommandExt;
        let mut hidden = cmd;
        hidden.creation_flags(0x08000000);
        hidden
    };
    cmd
}

fn overrides(cmd: &mut Command, device: &Value) -> Result<()> {
    validate_target(device)?;
    if let Some(user) = device["user"].as_str().filter(|s| !s.is_empty()) {
        cmd.args(["-l", user]);
    }
    if let Some(port) = device["port"].as_u64().filter(|p| *p != 0) {
        cmd.arg("-p").arg(port.to_string());
    }
    Ok(())
}

pub(super) fn sftp_command(device: &Value) -> Result<Command> {
    let mut cmd = background();
    cmd.args([
        "-T",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=15",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ControlPath=none",
    ]);
    overrides(&mut cmd, device)?;
    cmd.args(["-s", device["host"].as_str().unwrap(), "sftp"]);
    Ok(cmd)
}

/// Drain the complete bounded output concurrently with waiting for the child.
/// A slow local Match/ProxyCommand must not block the desktop event loop.
pub fn resolve(device: &Value) -> Result<String> {
    resolve_with_config(device, None)
}

/// The editor validates its staged file with the same OpenSSH executable and
/// bounded process lifetime as normal resolution, before atomic publication.
pub(crate) fn resolve_with_config(
    device: &Value,
    config: Option<&std::path::Path>,
) -> Result<String> {
    let mut cmd = background();
    cmd.arg("-G");
    if let Some(path) = config {
        // Git for Windows accepts drive paths with forward slashes.
        #[cfg(windows)]
        let path = path
            .to_str()
            .context("SSH 配置路径不是 UTF-8")?
            .replace('\\', "/");
        cmd.arg("-F").arg(path);
    }
    overrides(&mut cmd, device)?;
    let mut child = cmd
        .arg(device["host"].as_str().unwrap())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("无法启动系统 ssh 命令")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let (tx, rx) = channel();
    let stdout = child.stdout.take().context("缺少 SSH 输出管道")?;
    let read = (|| -> Result<Vec<u8>> {
        thread::Builder::new()
            .name("ssh-config".into())
            .spawn(move || {
                let mut output = Vec::new();
                let result = stdout.take(1024 * 1024 + 1).read_to_end(&mut output);
                let _ = tx.send(result.map(|_| output));
            })?;
        let output = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .context("解析 SSH 配置超时")??;
        ensure!(output.len() <= 1024 * 1024, "SSH 配置输出过长");
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "SSH 配置解析失败");
                break;
            }
            ensure!(Instant::now() < deadline, "解析 SSH 配置超时");
            thread::sleep(Duration::from_millis(10));
        }
        Ok(output)
    })();
    if read.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let bytes = read?;
    let document = String::from_utf8_lossy(&bytes);
    let field = |name: &str| {
        document
            .lines()
            .filter_map(|line| line.split_once(char::is_whitespace))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, val)| val.trim())
            .unwrap_or("")
    };
    let (host, user) = (field("hostname"), field("user"));
    let port = field("port").parse::<u16>().context("设备端口无效")?;
    validate_target(&json!({"host":host,"user":user,"port":port}))?;
    ensure!(port > 0 && !user.is_empty(), "SSH 配置解析失败");
    Ok(format!("{user}@{host}:{port}"))
}

/// The user confirms in GPUI first, then OpenSSH itself asks for the fingerprint.
pub fn trust(device: &Value) -> Result<()> {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new(executable());
        cmd.creation_flags(0x00000010);
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut cmd = Command::new("x-terminal-emulator");
        cmd.arg("-e").arg(executable());
        cmd
    };
    cmd.args([
        "-o",
        "StrictHostKeyChecking=ask",
        "-o",
        "NumberOfPasswordPrompts=0",
        "-o",
        "ControlPath=none",
        "-o",
        "ClearAllForwardings=yes",
    ]);
    overrides(&mut cmd, device)?;
    let mut child = cmd
        .args([device["host"].as_str().unwrap(), "exit"])
        .spawn()
        .context("无法打开 SSH 指纹核对终端")?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
