//! Interactive, single-host enrollment. Only OpenSSH talks to the terminal.
//! Credentials never enter the GPUI bridge or LANHub configuration.
use crate::{config, records, sftp, ssh_config};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const LINUX: &str = include_str!("ssh_setup/authorize.sh");
const WINDOWS: &str = include_str!("ssh_setup/authorize.ps1");
const MAX_WAIT: Duration = Duration::from_secs(165);
#[cfg(test)]
#[path = "ssh_setup/tests.rs"]
mod tests;

fn alias(req: &Value) -> Result<&str> {
    req["alias"]
        .as_str()
        .filter(|a| !a.is_empty())
        .context("请选择 SSH 主机")
}

fn login(name: &str) -> Result<()> {
    let device = json!({"host":name});
    let mut client = sftp::Sftp::connect(&device)?;
    client.home()?;
    Ok(())
}

pub fn check(req: &Value) -> Result<String> {
    let name = alias(req)?;
    ensure!(
        sftp::aliases()?.iter().any(|s| s == name),
        "SSH 主机已移除，请刷新"
    );
    login(name).context("无法免密登录，请检查网络、主机指纹、密钥和 SFTP 服务")?;
    Ok("已通过免密登录和 SFTP 验证".into())
}

fn confirmed(req: &Value) -> Result<Value> {
    ensure!(
        req["confirm"] == true
            && matches!(
                req["platform"].as_str(),
                Some("linux" | "windows" | "macos")
            ),
        "请先确认目标系统和免密授权"
    );
    let device = ssh_config::managed(alias(req)?)?;
    ensure!(
        ["host", "user", "port"]
            .into_iter()
            .all(|k| req[k] == device[k]),
        "SSH 主机已变化，请刷新并核对目标"
    );
    Ok(device)
}

fn private_dir(path: &Path) -> Result<()> {
    let dir = fs::DirBuilder::new();
    #[cfg(unix)]
    let dir = {
        use std::os::unix::fs::DirBuilderExt;
        let mut dir = dir;
        dir.mode(0o700);
        dir
    };
    if let Err(e) = dir.create(path)
        && e.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_dir() && records::plain(&meta), "SSH 密钥目录不可用");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid takes no pointers.
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
            "SSH 专用密钥目录应仅限当前用户访问"
        );
    }
    Ok(())
}

fn keygen(dir: &Path) -> Command {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new(sftp::executable().with_file_name("ssh-keygen.exe"));
        cmd.creation_flags(0x0800_0000);
        cmd
    };
    #[cfg(unix)]
    let mut cmd = Command::new("/usr/bin/ssh-keygen");
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::null());
    cmd
}

/// Only a canonical Ed25519 public blob can be interpolated into a remote
/// setup command. Paths, account names and user-supplied comments are excluded.
fn public_blob(bytes: &[u8]) -> Result<String> {
    let mut parts = std::str::from_utf8(bytes)?.split_ascii_whitespace();
    ensure!(parts.next() == Some("ssh-ed25519"), "专用密钥类型不符");
    let key = parts.next().context("找不到公钥")?;
    let decoded = STANDARD.decode(key)?;
    ensure!(
        decoded.len() == 51
            && decoded.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20")
            && STANDARD.encode(decoded) == key,
        "无效的 Ed25519 公钥"
    );
    Ok(key.to_owned())
}

/// Treat dangling links and unexpected I/O errors as unsafe, never as empty slots.
fn has_file(path: &Path) -> Result<bool> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_file() && records::plain(&meta),
        "SSH 专用密钥目录包含链接或异常文件"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid reads the current effective user ID.
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.nlink() == 1,
            "SSH 专用密钥文件属主或链接异常"
        );
    }
    Ok(true)
}

/// Open locks and ticket leases without following substituted links or
/// blocking the worker on a named pipe.
fn lease_file(path: &Path, create: bool) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || !records::plain(&meta) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "SSH 请求锁无效"));
    }
    Ok(file)
}

/// Serialize key creation per alias and pin it to the exact destination.
/// The public sidecar is not trusted as proof of the private key's identity.
fn prepare_key(ssh: &Path, device: &Value) -> Result<String> {
    let root = ssh.symlink_metadata()?;
    ensure!(root.is_dir() && records::plain(&root), "SSH 目录不可用");
    let name = alias(device)?;
    ensure!(
        Path::new(name).file_name() == Some(name.as_ref()) && !records::reserved(name),
        "SSH 别名无效"
    );
    let directory = ssh.join("lanhub");
    private_dir(&directory)?;
    let dir = directory.join(name);
    private_dir(&dir)?;
    let lock = dir.join(".keygen.lock");
    has_file(&lock)?;
    let guard = lease_file(&lock, true)?;
    guard
        .try_lock()
        .context("正在为该设备准备专用密钥，请稍后重试")?;
    let identity = dir.join("id_ed25519");
    let private = has_file(&identity)?;
    let public = has_file(&dir.join("id_ed25519.pub"))?;
    let marker = dir.join("target.json");
    let binding = json!({"host":device["host"],"port":device["port"],"user":device["user"]});
    if has_file(&marker)? {
        ensure!(
            records::document(&marker, 4096)? == binding,
            "该别名已有其他目标的密钥，请为新目标选择另一别名"
        );
    } else {
        ensure!(
            !private && !public,
            "发现非 LANHub 密钥，已保留，请换用其他别名"
        );
        config::put(&marker, binding.to_string())?;
    }
    if !private {
        ensure!(!public, "已有同名密钥文件，未覆盖");
        let status = keygen(&dir)
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                "LANHub",
                "-f",
                "id_ed25519",
            ])
            .status()
            .context("无法启动 ssh-keygen")?;
        ensure!(
            status.success(),
            "生成 SSH 专用密钥失败，已有文件不会被覆盖"
        );
    }
    ensure!(has_file(&identity)?, "密钥文件无效");
    // Derive the public key from the private file in OpenSSH, never trust
    // an unrelated or manually replaced .pub sidecar.
    let output = keygen(&dir)
        .args(["-y", "-P", "", "-f", "id_ed25519"])
        .stdout(Stdio::piped())
        .output()?;
    ensure!(output.status.success(), "无法读取专用公钥，请检查私钥权限");
    // A concurrent fork can inherit an open file description until exec.
    // Release our lease explicitly before a subsequent check of the same key.
    #[cfg(unix)]
    guard.unlock()?;
    public_blob(&output.stdout)
}

fn remote_command(blob: &str, windows: bool, shared: bool) -> String {
    if windows {
        // The Windows SSH server can launch cmd.exe with an 8191-character
        // command limit. Drop standalone comments and normalize CRLF first.
        let script = WINDOWS
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n");
        let text = script
            .replace("@KEY@", blob)
            .replace("@SHARED@", if shared { "$true" } else { "$false" });
        let data: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        format!(
            "powershell.exe -NoProfile -NonInteractive -EncodedCommand {}",
            STANDARD.encode(data)
        )
    } else {
        // Quoting the fixed script also works when the account login shell
        // differs from the POSIX shell used to execute it.
        let script = LINUX.replace("@KEY@", blob).replace('\'', "'\\''");
        format!("sh -c '{script}'")
    }
}

fn interactive(req: &Value, blob: &str) -> Result<i32> {
    let d = confirmed(req)?;
    let command = remote_command(
        blob,
        req["platform"] == "windows",
        req["allowSharedAdmin"] == true,
    );
    ensure!(command.len() <= 7900, "远端 SSH 授权命令过长，未执行");
    let mut cmd = Command::new(sftp::executable());
    cmd.args([
        "-F",
        "none",
        "-T",
        "-o",
        "StrictHostKeyChecking=ask",
        "-o",
        "NumberOfPasswordPrompts=1",
        "-o",
        "ConnectTimeout=15",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ForwardAgent=no",
        "-o",
        "PreferredAuthentications=keyboard-interactive,password",
        "-o",
        "ControlPath=none",
        "-p",
        &d["port"].to_string(),
        "-l",
        d["user"].as_str().context("缺少 SSH 用户名")?,
        d["host"].as_str().context("缺少目标地址")?,
    ])
    .arg(command)
    .env_remove("SSH_ASKPASS")
    .env("SSH_ASKPASS_REQUIRE", "never");
    #[cfg(windows)]
    {
        let input = fs::File::open("CONIN$")?;
        let output = fs::OpenOptions::new().write(true).open("CONOUT$")?;
        cmd.stdin(input).stdout(output.try_clone()?).stderr(output);
    }
    let mut child = cmd.spawn().context("无法启动 OpenSSH")?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(-1));
        }
        if start.elapsed() >= Duration::from_secs(140) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("SSH 登录超时")
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// The parent owns ticket cleanup. The interactive helper holds an exclusive
/// lock from claiming the request through publishing its result.
struct Ticket(PathBuf);
impl Ticket {
    fn new(id: &str) -> Result<Self> {
        ensure!(records::identifier(id), "无效的 SSH 请求编号");
        Ok(Self(PathBuf::from(format!("ssh-enroll-{id}.pending"))))
    }
    fn result(&self) -> PathBuf {
        self.0.with_extension("result")
    }
    fn running(&self) -> PathBuf {
        self.0.with_extension("running")
    }

    /// Terminal emulators can detach and exit before the actual prompt opens.
    /// The kernel releases the helper's lock even if closing the terminal kills it.
    fn active(&self) -> Result<bool> {
        let file = match lease_file(&self.running(), false) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(false),
            Err(fs::TryLockError::WouldBlock) => Ok(true),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Allow a brief handoff between renaming the ticket and taking the lock.
    fn wait(&self, child: &mut std::process::Child) -> Result<i64> {
        let start = Instant::now();
        let mut inactive = None;
        loop {
            if self.result().try_exists()? {
                let answer = records::document(&self.result(), 8192)?;
                if let Some(err) = answer["error"].as_str() {
                    bail!("{err}")
                }
                return answer["code"].as_i64().context("无效的 SSH 返回状态");
            }
            let pending = self.0.try_exists()?;
            let exited = child.try_wait()?.is_some();
            if (!pending || exited) && !self.active()? {
                if inactive.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(2) {
                    bail!("SSH 确认窗口已关闭，请重试")
                }
            } else {
                inactive = None;
            }
            if start.elapsed() > MAX_WAIT || (pending && start.elapsed() > Duration::from_secs(20))
            {
                bail!("SSH 确认已取消或超时，请重试")
            }
            thread::sleep(Duration::from_millis(120));
        }
    }
}
impl Drop for Ticket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_file(self.running());
        let _ = fs::remove_file(self.result());
    }
}

/// A single-use private request lets the user's terminal own the entire
/// interactive SSH session, even when the terminal launcher exits early.
pub fn authorize(id: &str) -> Result<()> {
    ensure!(records::identifier(id), "无效的 SSH 请求编号");
    let path = PathBuf::from(format!("ssh-enroll-{id}.pending"));
    let owned = path.with_extension("running");
    fs::rename(&path, &owned).context("SSH 请求已失效")?;
    let request = (|| -> Result<Value> {
        ensure!(
            owned.symlink_metadata()?.modified()?.elapsed()? < Duration::from_secs(20),
            "SSH 确认已过期"
        );
        records::document(&owned, 8192)
    })();
    // Read before taking the lock because Windows enforces mandatory byte-range
    // locks. Do not drop this handle until after the atomic result publication.
    let lease = lease_file(&owned, false)?;
    lease.lock()?;
    let result = (|| -> Result<i32> {
        let req = request?;
        let d = confirmed(&req)?;
        let blob = prepare_key(&config::home()?.join(".ssh"), &d)?;
        interactive(&req, &blob)
    })();
    let answer = match result {
        Ok(code) => json!({"code":code}),
        Err(e) => json!({"error":format!("{e:#}")}),
    };
    config::put(path.with_extension("result"), answer.to_string())
}

fn launch(id: &str) -> Result<std::process::Child> {
    let exe = env::current_exe()?;
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("/usr/bin/osascript");
        c.args(["-e", include_str!("terminal.applescript")])
            .arg(exe);
        c
    };
    #[cfg(target_os = "linux")]
    let mut cmd = {
        let mut c = Command::new("/usr/bin/x-terminal-emulator");
        if fs::canonicalize("/usr/bin/x-terminal-emulator")?.ends_with("ptyxis") {
            c = Command::new("/usr/bin/ptyxis");
            c.args(["--standalone", "--"]);
        } else {
            c.arg("-e");
        }
        c.arg(exe);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new(exe);
        c.creation_flags(0x00000010);
        c
    };
    cmd.args(["ssh-authorize", id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("无法打开系统 SSH 确认窗口")
}

pub fn enroll(req: &Value) -> Result<String> {
    let device = confirmed(req)?;
    let name = alias(req)?;
    if login(name).is_ok() {
        return Ok("已有可用的免密登录，未新增密钥".into());
    }
    let id = config::random_id()?;
    let request = Ticket::new(&id)?;
    // Never persist bridge tokens or arbitrary fields from a UI request.
    let mut args = device;
    for key in ["confirm", "platform", "allowSharedAdmin"] {
        args[key] = req[key].clone();
    }
    config::put(&request.0, args.to_string())?;
    let mut child = launch(&id)?;
    let code = request.wait(&mut child);
    if child.try_wait()?.is_none() {
        thread::spawn(move || {
            let _ = child.wait();
        });
    }
    match code? {
        0 => (),
        41 => bail!("该账号属于管理员，未修改共享授权。请选择普通账号，或核对共享权限后重新确认"),
        42 => bail!("目标授权文件权限、类型或路径异常，未修改原授权"),
        _ => bail!("SSH 授权未完成。请核对主机指纹、登录凭据、所选系统及远端写入权限"),
    }
    confirmed(req)?;
    login(name).context(
        "公钥已提交，但免密登录未通过，请检查目标 sshd、授权文件及 SFTP 配置。不会重复追加同一公钥",
    )?;
    Ok("公钥已安装，免密登录和 SFTP 验证通过".into())
}
