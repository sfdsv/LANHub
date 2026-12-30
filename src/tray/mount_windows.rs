//! Per-session WinFsp mounts. The foreground SSHFS child owns its own hidden
//! console and outlives the transient worker. No Windows service is created.
#[path = "mount_windows/api.rs"]
mod api;
#[path = "mount_windows/plan.rs"]
mod plan;
use crate::{config, records};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use plan::{arguments, record_path};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    io::Read,
    os::windows::{fs::OpenOptionsExt, io::OwnedHandle, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const HIDDEN: u32 = 0x0800_0000; // CREATE_NO_WINDOW

/// Locate both programs together to keep SSHFS and its Cygwin runtime compatible.
fn binaries() -> Option<PathBuf> {
    ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(env::var_os)
        .map(|dir| PathBuf::from(dir).join(r"SSHFS-Win\bin"))
        .find(|dir| {
            dir.is_absolute() && dir.join("sshfs.exe").is_file() && dir.join("ssh.exe").is_file()
        })
}

/// Serialize updates across all workers in this private LANHub installation.
fn lock() -> Result<File> {
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(0x0020_0000)
        .open("sshfs.lock")?;
    ensure!(records::plain(&f.metadata()?), "挂载锁无效");
    f.try_lock().context("正在处理其他挂载，请稍后重试")?;
    Ok(f)
}

/// Capture only the relevant WMI rows and existing network drive mappings.
/// No drive is opened, so offline servers cannot stall enumeration.
fn inventory() -> Result<Value> {
    let ps = api::powershell()?;
    let script = STANDARD.encode(
        include_str!("mount_windows/inventory.ps1")
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    let mut child = Command::new(&ps)
        .current_dir(ps.parent().unwrap())
        .creation_flags(HIDDEN)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            &script,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let out = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut data = Vec::new();
        out.take(2 * 1024 * 1024).read_to_end(&mut data)?;
        Ok::<_, std::io::Error>(data)
    });
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "读取 SSHFS 服务状态失败");
            let data = reader
                .join()
                .map_err(|_| anyhow::anyhow!("读取挂载信息失败"))??;
            return serde_json::from_slice(&data).context("无法解析挂载信息");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("读取 SSHFS 服务状态超时");
        }
        thread::sleep(Duration::from_millis(40));
    }
}

/// A validated handle pins the process identity until the control event is sent.
struct Owner {
    handle: OwnedHandle,
    pid: u32,
    record: Value,
}

/// Match the immutable process identity, command, mount nonce and volume before
/// granting control. A reused PID, remapped drive or stale JSON never suffices.
fn owner(snapshot: &Value, target: &str, bin: &Path) -> Result<Owner> {
    let record = records::document(&record_path(target)?, 32 * 1024)?;
    let pid = u32::try_from(record["pid"].as_u64().context("缺少进程标识")?)?;
    let handle = api::process_handle(pid, &bin.join("sshfs.exe"))?;
    let proc = snapshot["processes"]
        .as_array()
        .context("缺少进程清单")?
        .iter()
        .find(|p| p["ProcessId"] == pid && p["SessionId"] == snapshot["session"])
        .context("挂载进程已变化")?;
    let args = proc["CommandLine"]
        .as_str()
        .and_then(api::arguments)
        .context("无法核对挂载命令")?;
    let expected = arguments(
        record["source"].as_str().unwrap_or_default(),
        target,
        record["token"].as_str().unwrap_or_default(),
    )?;
    ensure!(
        record["target"] == target
            && args == expected
            && record["created"] == api::created(&handle)?
            && api::device(target).is_some_and(|v| record["volume"] == v),
        "挂载身份不匹配"
    );
    Ok(Owner {
        handle,
        pid,
        record,
    })
}

/// Produce a non-invasive summary of private SSHFS instances, external services,
/// and network-provider mappings. Unverifiable instances remain read-only.
pub fn status() -> Result<Value> {
    let data = inventory()?;
    let mask = api::drives()?;
    let bin = binaries();
    let mut rows = BTreeMap::<String, Value>::new();
    let services = data["services"].as_array().context("服务清单无效")?;
    let launcher = services
        .iter()
        .any(|s| s["Name"] == "WinFsp.Launcher" && s["State"] == "Running");
    let mut reserved = Vec::new();
    for m in data["mappings"].as_array().into_iter().flatten() {
        let target = m["target"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_uppercase();
        let source = m["source"].as_str().unwrap_or_default();
        if target.len() != 2 || !target.ends_with(':') {
            continue;
        }
        reserved.push(target.clone());
        if source
            .to_ascii_lowercase()
            .strip_prefix(r"\\")
            .and_then(|s| s.split('\\').next())
            .is_some_and(|p| matches!(p, "sshfs" | "sshfs.r" | "sshfs.k" | "sshfs.kr"))
        {
            rows.insert(
                target.clone(),
                json!({"source":source,"target":target,"owned":false,"service":"WinFsp.Launcher"}),
            );
        }
    }
    for p in data["processes"].as_array().into_iter().flatten() {
        let Some((source, target)) = p["CommandLine"]
            .as_str()
            .and_then(api::arguments)
            .and_then(|args| plan::external(&args))
        else {
            continue;
        };
        if mask & (1 << (target.as_bytes()[0] - b'A')) == 0 {
            continue;
        }
        let mut row = json!({"source":source,"target":target,"owned":false});
        if let Some(service) = services.iter().find(|s| {
            s["State"] == "Running"
                && (s["ProcessId"] == p["ProcessId"] || s["ProcessId"] == p["ParentProcessId"])
        }) {
            row["service"] = service["Name"].clone();
        }
        rows.entry(target).or_insert(row);
    }
    let mut drives = Vec::new();
    for letter in (b'D'..=b'Z').rev() {
        let target = format!("{}:", letter as char);
        if mask & (1 << (letter - b'A')) == 0
            && !reserved.contains(&target)
            && api::device(&target).is_none()
        {
            drives.push(target);
        } else if let Some(bin) = &bin
            && let Ok(owner) = owner(&data, &target, bin)
        {
            rows.insert(
                target.clone(),
                json!({"source":owner.record["source"],"target":target,"owned":true,
                    "instance":format!("{}-{}",owner.record["pid"],owner.record["created"]),
                    "endpointDigest":owner.record["endpointDigest"]}),
            );
        }
    }
    // A foreground SSHFS process loads WinFsp directly. The launcher is
    // needed for Windows network-provider mappings, not private processes.
    let winfsp = services.iter().any(|s| s["Name"] == "WinFsp.Launcher")
        || ["ProgramFiles(x86)", "ProgramFiles"]
            .into_iter()
            .filter_map(env::var_os)
            .any(|p| {
                PathBuf::from(p)
                    .join(r"WinFsp\bin\winfsp-x64.dll")
                    .is_file()
            });
    let available = bin.is_some() && winfsp;
    let message = if bin.is_none() {
        "未找到 SSHFS-Win"
    } else if !winfsp {
        "未找到 WinFsp"
    } else if !launcher {
        "WinFsp.Launcher 未运行，可尝试当前用户会话挂载"
    } else {
        "SSHFS-Win 和 WinFsp 已就绪"
    };
    Ok(
        json!({"available":available,"message":message,"drives":drives,"mounts":rows.into_values().collect::<Vec<_>>()}),
    )
}

/// Start one user-session SSHFS process. All three standard streams are detached
/// from the worker. The SSHFS process keeps its mount until logout or release.
pub fn mount(alias: &str, remote: &str, target: &str, digest: &str) -> Result<()> {
    let path = record_path(target)?;
    ensure!(!alias.contains(':'), "SSH 别名无效");
    let source = format!("{alias}:{remote}");
    let token = config::random_id()?;
    let args = arguments(&source, target, &token)?;
    let _lock = lock()?;
    let bin = binaries().context("未找到 SSHFS-Win")?;
    let state = status()?;
    ensure!(
        state["available"] == true,
        "{}",
        state["message"].as_str().unwrap_or_default()
    );
    ensure!(
        state["drives"]
            .as_array()
            .is_some_and(|drives| drives.iter().any(|d| d == target)),
        "盘符已被占用"
    );
    let mut paths = vec![bin.clone()];
    paths.extend(
        env::split_paths(&env::var_os("PATH").unwrap_or_default()).filter(|p| p.is_absolute()),
    );
    let mut child = Command::new(bin.join("sshfs.exe"))
        .current_dir(&bin)
        .env("HOME", config::home()?)
        .env("PATH", env::join_paths(paths)?)
        .env("CYGFUSE", "WinFsp")
        .env("CYGWIN", "noglob")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .args(args)
        .creation_flags(HIDDEN)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("无法启动 SSHFS-Win")?;
    let result = (|| -> Result<()> {
        let created = api::created(&child)?;
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            ensure!(
                child.try_wait()?.is_none(),
                "SSHFS 挂载失败，请检查远程目录和 SSHFS-Win 内置 SSH 的密钥、主机指纹及配置兼容性"
            );
            if let Some(volume) = api::device(target) {
                ensure!(
                    volume.starts_with(r"\Device\Volume{"),
                    "盘符已被其他程序占用"
                );
                let state = json!({"pid":child.id(),"created":created,"volume":volume,"source":source,"target":target,"token":token,"endpointDigest":digest});
                config::put(path, serde_json::to_vec(&state)?)?;
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "等待 SSHFS 挂载超时");
            thread::sleep(Duration::from_millis(80));
        }
    })();
    if result.is_err() {
        // Roll back only this failed startup using the original child handle.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

/// Verify the displayed source before launching a short-lived private console
/// helper. The nonce binds that helper to this exact mount, even across races.
pub fn unmount(source: &str, target: &str) -> Result<()> {
    let _lock = lock()?;
    let bin = binaries().context("未找到 SSHFS-Win")?;
    let owned = owner(&inventory()?, target, &bin).context("无法核验此盘为 LANHub 挂载")?;
    ensure!(owned.record["source"] == source, "挂载来源已变化，请刷新");
    let key = format!("{target}{}", owned.record["token"].as_str().unwrap());
    let mut helper = Command::new(env::current_exe()?)
        .args(["mount-release", &key])
        .creation_flags(HIDDEN)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(result) = helper.try_wait()? {
            ensure!(
                result.success(),
                "未能安全卸载，请先关闭盘中打开的文件并刷新。未强制结束 SSHFS"
            );
            break;
        }
        ensure!(Instant::now() < deadline, "等待卸载超时，请稍后刷新");
        thread::sleep(Duration::from_millis(60));
    }
    ensure!(api::device(target).is_none(), "盘符尚未释放，请刷新");
    let _ = fs::remove_file(record_path(target)?);
    Ok(())
}

/// Entry point for the private helper. It accepts no process ID or executable.
/// AttachConsole is process-global, so it must never run in the IPC worker.
pub fn release(key: &str) -> Result<()> {
    let (target, token) = key.split_at_checked(2).context("无效挂载标识")?;
    ensure!(records::identifier(token), "无效挂载标识");
    let bin = binaries().context("未找到 SSHFS-Win")?;
    let owned = owner(&inventory()?, target, &bin)?;
    ensure!(owned.record["token"] == token, "挂载已变化");
    api::interrupt(owned.pid, &owned.handle, &bin.join("ssh.exe"))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while api::device(target).is_some() {
        ensure!(Instant::now() < deadline, "盘符尚未释放");
        thread::sleep(Duration::from_millis(60));
    }
    Ok(())
}
