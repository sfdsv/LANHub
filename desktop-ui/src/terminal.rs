//! Interactive sessions live in the user's terminal, independently of the tray.
//! Only validated OpenSSH arguments cross the process boundary. Authentication
//! stays in the terminal, including the first-use host key prompt.
use std::{
    env,
    net::Ipv6Addr,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Client {
    Ssh,
    Sftp,
}

impl Client {
    fn executable(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::Sftp => "sftp",
        }
    }
}

fn plain_name(value: &str) -> bool {
    value
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn arguments(
    client: Client,
    host: &str,
    user: &str,
    port: u64,
) -> Result<Vec<String>, &'static str> {
    let ipv6 = if let Some((addr, zone)) = host.split_once('%') {
        addr.parse::<Ipv6Addr>().is_ok() && plain_name(zone)
    } else {
        host.parse::<Ipv6Addr>().is_ok()
    };
    if !(ipv6 || plain_name(host)) || host.len() > 255 {
        return Err("请检查 SSH 主机名或别名。");
    }
    if !user.is_empty() && (!plain_name(user) || user.len() > 128) {
        return Err("请检查 SSH 用户名。");
    }
    if port > u16::MAX as u64 {
        return Err("请检查 SSH 端口。");
    }
    let mut args = vec![
        "-oStrictHostKeyChecking=ask".into(),
        "-oBatchMode=no".into(),
        "-oControlPath=none".into(),
        "-oConnectTimeout=15".into(),
    ];
    if !user.is_empty() {
        args.push(format!("-oUser={user}"));
    }
    if port != 0 {
        args.push(format!("-oPort={port}"));
    }
    args.push("--".into());
    // A bare colon starts SFTP's optional remote path, even without a user.
    args.push(if ipv6 && client == Client::Sftp {
        format!("[{host}]")
    } else {
        host.into()
    });
    Ok(args)
}

#[cfg(target_os = "linux")]
fn terminal(client: Client, home: &Path) -> Result<Command, &'static str> {
    let program = Path::new("/usr/bin").join(client.executable());
    if !program.is_file() {
        return Err("请先安装 OpenSSH 客户端。");
    }
    let default = Path::new("/usr/bin/x-terminal-emulator");
    let exe = default.canonicalize().map_err(|_| "找不到系统终端。")?;
    let mut cmd = if exe.ends_with("ptyxis") {
        // Ptyxis accepts a command vector after --. Its -x parses a string.
        let mut cmd = Command::new(exe);
        cmd.args(["--new-window", "--working-directory"])
            .arg(home)
            .arg("--");
        cmd
    } else {
        let mut cmd = Command::new(default);
        cmd.arg("-e");
        cmd
    };
    cmd.arg(program);
    Ok(cmd)
}

#[cfg(windows)]
fn terminal(client: Client, home: &Path) -> Result<Command, &'static str> {
    let system = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("找不到 Windows 系统目录。")?
        .join("System32");
    let name = format!("{}.exe", client.executable());
    let mut program = system.join("OpenSSH").join(&name);
    if !program.is_file() {
        program = env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .map(|p| p.join("Git/usr/bin").join(name))
            .filter(|p| p.is_file())
            .ok_or("请先安装 Windows OpenSSH 客户端。")?;
    }
    let wt = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("Microsoft/WindowsApps/wt.exe"))
        .filter(|p| p.is_file());
    let mut cmd = if let Some(wt) = wt {
        let mut cmd = Command::new(wt);
        cmd.args(["-w", "new", "new-tab", "-d"]).arg(home);
        cmd
    } else {
        Command::new(system.join("conhost.exe"))
    };
    cmd.arg(program);
    Ok(cmd)
}

pub(super) fn launch(client: Client, host: &str, user: &str, port: u64) -> Result<(), String> {
    let args = arguments(client, host, user, port)?;
    let home = env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("找不到本机用户目录。")?;
    let mut cmd = terminal(client, &home)?;
    // Do not pass the tray capability or make the profile directory SFTP's
    // local working directory.
    for key in [
        "LANHUB_TOKEN",
        "LANHUB_PORT",
        "LANHUB_HOME",
        "LANHUB_PAGE",
        "LANHUB_STANDALONE",
    ] {
        cmd.env_remove(key);
    }
    let status = cmd
        .current_dir(home)
        .args(args)
        .status()
        .map_err(|e| format!("无法启动系统终端 · {e}"))?;
    if !status.success() {
        return Err(format!("终端已退出，请检查 SSH 配置和网络连接 · {status}"));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn terminal(client: Client, _: &Path) -> Result<Command, &'static str> {
    let mut cmd = Command::new("/usr/bin/osascript");
    cmd.args(["-e", include_str!("../../src/tray/terminal.applescript")])
        .arg(Path::new("/usr/bin").join(client.executable()));
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::{Client::*, arguments};

    #[test]
    fn aliases_use_openssh_credentials_and_verify_host_keys() {
        for client in [Ssh, Sftp] {
            let args = arguments(client, "lab-nas", "", 0).unwrap();
            assert!(args.iter().any(|s| s == "-oStrictHostKeyChecking=ask"));
            assert!(args.iter().any(|s| s == "-oBatchMode=no"));
            assert!(
                !args
                    .iter()
                    .any(|s| s.starts_with("-oPort") || s.starts_with("-oUser"))
            );
            assert_eq!(&args[args.len() - 2..], ["--", "lab-nas"]);
        }
    }

    #[test]
    fn preserve_device_overrides_and_disambiguate_ipv6() {
        let args = arguments(Sftp, "fe80::1%eth0", "test", 2222).unwrap();
        assert_eq!(
            &args[args.len() - 4..],
            ["-oUser=test", "-oPort=2222", "--", "[fe80::1%eth0]"]
        );
        assert_eq!(arguments(Ssh, "::1", "", 0).unwrap().last().unwrap(), "::1");
    }

    #[test]
    fn reject_paths_options_and_command_fragments() {
        for invalid in [
            "",
            "-oProxyCommand=x",
            "a:b",
            "host:/",
            "one two",
            "a@b",
            "a;b",
            "a&b",
            "%TEMP%",
            "x\n",
            "[::1]",
            "::1%en0;id",
            "host/dir",
        ] {
            assert!(arguments(Sftp, invalid, "", 0).is_err(), "{invalid}");
        }
        assert!(arguments(Ssh, "example", "user;cmd", 0).is_err());
        assert!(arguments(Ssh, "example", "test", 65536).is_err());
    }
}
