//! Per-user SSHFS services. The transient systemd service owns sshfs, not the
//! short-lived LANHub worker. Mounts are never restored automatically.
#[path = "mount_linux/table.rs"]
mod table;
#[cfg(test)]
#[path = "mount_linux/tests.rs"]
mod tests;
#[path = "mount_linux/user_group.rs"]
mod user_group;

use crate::{config, records, sftp};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use table::{Mount, Table};

const PREFIX: &str = "lanhub-sshfs-";
const STATE: &str = "sshfs-mounts";
const SSHFS: &str = "/usr/bin/sshfs";
const FUSERMOUNT: &str = "/usr/bin/fusermount3";
const RUN: &str = "/usr/bin/systemd-run";
const CTL: &str = "/usr/bin/systemctl";
const SSH: &str = "/usr/bin/ssh";

fn uid() -> u32 {
    // SAFETY: geteuid has no arguments or preconditions.
    unsafe { libc::geteuid() }
}

fn available() -> Result<()> {
    ensure!(uid() != 0, "请在普通用户的桌面会话中挂载");
    ensure!(
        [SSHFS, FUSERMOUNT, SSH]
            .iter()
            .all(|p| Path::new(p).is_file()),
        "需要安装 SSHFS、FUSE 3 和 OpenSSH 客户端"
    );
    ensure!(
        fs::metadata("/dev/fuse").is_ok_and(|m| m.file_type().is_char_device()),
        "当前环境没有可用的 FUSE 设备"
    );
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| format!("/run/user/{}", uid()).into());
    ensure!(
        [RUN, CTL].iter().all(|p| Path::new(p).is_file())
            && runtime
                .join("systemd/private")
                .metadata()
                .is_ok_and(|m| m.file_type().is_socket() && m.uid() == uid()),
        "需要当前用户的 systemd 服务会话"
    );
    Ok(())
}

fn private_dir(path: &Path, create: bool) -> Result<()> {
    if create
        && let Err(err) = fs::DirBuilder::new().mode(0o700).create(path)
        && err.kind() != ErrorKind::AlreadyExists
    {
        return Err(err.into());
    }
    let meta = path.symlink_metadata().context("请先创建本地空目录")?;
    ensure!(
        meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o722 == 0o700,
        "目录须由当前用户所有并可读写，且不能允许其他用户写入"
    );
    Ok(())
}

fn lock() -> Result<File> {
    private_dir(Path::new(STATE), true)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(Path::new(STATE).join("lock"))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == uid() && meta.nlink() == 1,
        "挂载锁无效"
    );
    file.try_lock().context("正在处理其他挂载，请稍后重试")?;
    Ok(file)
}

fn record_path(tag: &str) -> PathBuf {
    Path::new(STATE).join(format!("{tag}.json"))
}

fn ownership(table: &Table, m: &Mount) -> Option<Value> {
    let tag = m.marker()?;
    private_dir(Path::new(STATE), false).ok()?;
    let record = records::document(&record_path(tag), 32 * 1024).ok()?;
    table.owned(m, &record)?;
    Some(record)
}

pub fn status() -> Result<Value> {
    let table = Table::read()?;
    let mut rows = Vec::new();
    for m in table.mounts.iter().filter(|m| m.sshfs) {
        let mut row = json!({"source":m.source,"target":m.target,"owned":false});
        if let Some(record) = ownership(&table, m) {
            row["owned"] = json!(true);
            row["source"] = record["source"].clone();
            row["service"] = json!(format!("{}.service", m.source));
            row["instance"] = json!(m.source);
            row["endpointDigest"] = record["endpointDigest"].clone();
        }
        rows.push(row);
    }
    let ready = available();
    let message = match &ready {
        Ok(()) => "SSHFS 可用，挂载仅供当前用户访问".into(),
        Err(e) => e.to_string(),
    };
    let home = config::home()?;
    Ok(
        json!({"available":ready.is_ok(),"message":message,"mounts":rows,"drives":[],"home":home,"windows":false}),
    )
}

fn validate(alias: &str, remote: &str) -> Result<()> {
    ensure!(
        (1..=255).contains(&alias.len())
            && !matches!(alias, "." | "..")
            && !alias.starts_with('-')
            && alias
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)),
        "无效的 SSH 主机别名"
    );
    ensure!(
        remote.len() <= 4096
            && records::printable(remote)
            && !remote.contains([',', '\\'])
            && (remote == "~"
                || (remote.starts_with('/')
                    && !remote.split('/').any(|p| matches!(p, "." | "..")))),
        "远端目录须为 ~ 或绝对路径，不能包含逗号、反斜杠或相对路径"
    );
    Ok(())
}

/// Inspect every component before creating either of the two default
/// directories. Custom targets must exist and are never chmod'ed or emptied.
fn prepare(home: &Path, alias: &str, target: &str, table: &Table) -> Result<PathBuf> {
    let default = home.join("LANHub-Mounts").join(alias);
    let path = if target.is_empty() {
        default.clone()
    } else {
        PathBuf::from(target)
    };
    let text = path.to_str().context("本地目录名称无效")?;
    ensure!(
        path.is_absolute()
            && path.parent().is_some()
            && path != home
            && records::printable(text)
            && text.len() <= 4096
            && !text.split('/').any(|s| matches!(s, "." | "..")),
        "请选择本地绝对目录"
    );
    table.ensure_free(&path)?;
    let mut checked = None;
    for dir in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if dir == path || (path == default && Some(dir) == path.parent()) {
            if let Err(error) = private_dir(dir, path == default) {
                if path == default || !path.starts_with(home) {
                    return Err(error);
                }
                // Ubuntu's ordinary mkdir can produce 0775 in a user-private
                // group. Never chmod a pre-existing mount point.
                checked = Some(user_group::check(&path).context(error)?);
            }
        } else {
            let meta = dir
                .symlink_metadata()
                .context("挂载路径不存在，请先创建空目录")?;
            ensure!(meta.is_dir(), "挂载路径不能包含符号链接或非目录项");
        }
    }
    if let Some((device, inode)) = checked {
        let meta = path.symlink_metadata()?;
        ensure!((meta.dev(), meta.ino()) == (device, inode), "挂载点已改变");
    }
    ensure!(
        fs::read_dir(&path)?.next().is_none(),
        "请选择空目录，避免遮挡现有文件"
    );
    let canonical = path.canonicalize()?;
    ensure!(canonical == path, "挂载路径已发生变化");
    Ok(canonical)
}

fn launch(alias: &str, remote: &str, target: &str, marker: &str) -> Command {
    let source = format!("{alias}:{}", if remote == "~" { "" } else { remote });
    let mut cmd = Command::new(RUN);
    cmd.args([
        "--user",
        "--quiet",
        "--collect",
        "--no-ask-password",
        "--service-type=exec",
        "--expand-environment=no",
        "--property=UMask=0077",
        "--setenv=SSH_ASKPASS_REQUIRE=never",
    ])
    .arg(format!("--unit={marker}.service"))
    .args([
        "--",
        SSHFS,
        "-f",
        "-o",
        "nosuid,nodev,noexec,idmap=user,umask=0077",
        "-o",
        "ssh_command=/usr/bin/ssh,BatchMode=yes,StrictHostKeyChecking=yes,ControlPath=none",
        "-o",
        "VerifyHostKeyDNS=no,NoHostAuthenticationForLocalhost=no,UpdateHostKeys=no",
        "-o",
        "PasswordAuthentication=no,KbdInteractiveAuthentication=no,PermitLocalCommand=no",
        "-o",
        "ConnectTimeout=10,ConnectionAttempts=1,ServerAliveInterval=15,ServerAliveCountMax=3",
        "-o",
    ])
    .arg(format!("fsname={marker}"))
    .args([&source, target]);
    cmd
}

fn run(cmd: &mut Command, seconds: u64) -> Result<bool> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("SSHFS 服务操作超时，请刷新挂载列表");
        }
        thread::sleep(Duration::from_millis(30));
    }
}

fn control(action: &str, marker: &str) -> Result<bool> {
    run(
        Command::new(CTL)
            .args(["--user", "--quiet", "--no-ask-password", action])
            .arg(format!("{marker}.service")),
        5,
    )
}

fn detach(target: &str) -> Result<()> {
    ensure!(
        run(Command::new(FUSERMOUNT).args(["-u", "--", target]), 8)?,
        "卸载失败，请关闭正在使用此目录的文件和终端后重试"
    );
    Ok(())
}

fn wait_for_mount(
    marker: &str,
    source: &str,
    target: &str,
    nonce: &str,
    digest: &str,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(22);
    let mut next_check = Instant::now() + Duration::from_millis(400);
    loop {
        let table = Table::read()?;
        if let Some(m) = table.unique(target) {
            let tag = m
                .marker()
                .filter(|_| m.source == marker)
                .context("挂载点已被占用，未接管该挂载")?;
            let mut record = m.record(&table.boot, source, nonce);
            record["endpointDigest"] = json!(digest);
            if let Err(e) = config::put(record_path(tag), serde_json::to_vec(&record)?) {
                // No persistent ownership record: roll back only this exact
                // freshly created mount, using the normal non-lazy unmount.
                let current = Table::read()?;
                if current
                    .unique(target)
                    .and_then(|item| current.owned(item, &record))
                    .is_some()
                {
                    detach(target)?;
                }
                return Err(e.context("无法保存挂载记录"));
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            // Only cancel a still-pending service. Never stop a mounted daemon.
            if !table.mounts.iter().any(|m| m.source == marker) {
                let _ = control("stop", marker);
            }
            bail!("等待 SSHFS 挂载超时，请检查网络或代理设置");
        }
        if Instant::now() >= next_check {
            ensure!(
                control("is-active", marker)?,
                "SSHFS 未能挂载，请检查主机指纹、免密登录和远程目录"
            );
            next_check = Instant::now() + Duration::from_secs(1);
        }
        thread::sleep(Duration::from_millis(90));
    }
}

pub fn mount(alias: &str, remote: &str, target: &str, digest: &str) -> Result<()> {
    validate(alias, remote)?;
    available()?;
    ensure!(
        sftp::aliases()?.iter().any(|a| a == alias),
        "请先在 SSH 配置中添加此主机"
    );
    let _guard = lock()?;
    let nonce = config::random_id()?;
    let path = prepare(&config::home()?, alias, target, &Table::read()?)?;
    let target = path.to_str().context("本地目录无效")?;
    let source = format!("{alias}:{remote}");
    let marker = format!("{PREFIX}{}", table::label(&nonce, &source, target));
    ensure!(
        run(&mut launch(alias, remote, target, &marker), 8)?,
        "无法启动当前用户的 SSHFS 服务"
    );
    wait_for_mount(&marker, &source, target, &nonce, digest)
}

pub fn unmount(source: &str, target: &str) -> Result<()> {
    let _guard = lock()?;
    let table = Table::read()?;
    let m = table.unique(target).context("挂载已变化，请刷新列表")?;
    let record = ownership(&table, m).context("仅支持卸载 LANHub 创建且身份相符的挂载")?;
    ensure!(record["source"] == source, "挂载目标已改变，请刷新列表");
    let tag = m.marker().context("挂载标记不匹配")?;
    // A file manager can briefly hold a new mount open. Only retry a
    // normal unmount, after rechecking the exact kernel mount identity.
    let deadline = Instant::now() + Duration::from_millis(1200);
    loop {
        let current = Table::read()?;
        ensure!(
            current
                .unique(target)
                .and_then(|item| current.owned(item, &record))
                .is_some(),
            "挂载已被替换，已取消卸载"
        );
        match detach(target) {
            Ok(()) => break,
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => thread::sleep(Duration::from_millis(200)),
        }
    }
    let _ = fs::remove_file(record_path(tag));
    Ok(())
}
