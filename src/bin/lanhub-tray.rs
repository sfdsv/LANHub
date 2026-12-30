//! A small native tray. Desktop runtimes are launched on demand and may exit independently.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[path = "../tray/bridge.rs"]
mod bridge;
#[path = "../tray/display.rs"]
#[allow(dead_code)]
mod display;
#[path = "../tray/kvm.rs"]
mod kvm;
#[path = "../tray/records.rs"]
mod records;
#[path = "../tray/jobs/recovery_format.rs"]
mod recovery_format;
#[path = "../tray/snapshot.rs"]
mod snapshot;

#[cfg(any(windows, target_os = "macos"))]
#[path = "../tray/agent.rs"]
mod agent;
#[cfg(target_os = "macos")]
#[path = "../tray/macos_home.rs"]
mod macos_home;
#[cfg(target_os = "macos")]
#[path = "../tray/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "../tray/linux.rs"]
mod platform;
#[cfg(windows)]
#[path = "../tray/windows.rs"]
mod platform;

use anyhow::{Context, Result};
use std::{
    cell::RefCell,
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

struct Snapshot {
    state: String,
    title: String,
    enabled: bool,
    auto: bool,
    quit: bool,
    notification: Option<String>,
}

#[derive(Default)]
struct Runtime {
    bridge: Option<bridge::Bridge>,
    shell_version: Option<(SystemTime, Instant)>,
    outbox_blocked: Option<Instant>,
    receipts: PathBuf,
    modified: Option<SystemTime>,
    seen: HashSet<String>,
    last_retry: Option<Instant>,
    #[cfg(any(windows, target_os = "macos"))]
    agent: agent::Agent,
}

thread_local! {
    static RUNTIME: RefCell<Runtime> = RefCell::new(Runtime::default());
}

/// Do not accept commands, shell fragments or executable names from status files.
fn dispatch(action: &str) {
    RUNTIME.with_borrow(|runtime| {
        if let Some(bridge) = &runtime.bridge {
            bridge.dispatch(action);
        }
    });
}

/// The native tray lock gives us exclusive consumption. A retry uses a
/// distinct suffix so Linux doesn't wake us again immediately on rename.
fn shell_requests(
    outbox: &Path,
    blocked: Duration,
    mut enqueue: impl FnMut(&str, &[String]) -> bool,
) -> Result<bool> {
    let entries = match fs::read_dir(outbox) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    for item in entries
        .flatten()
        .filter(|e| {
            matches!(
                e.path().extension().and_then(|v| v.to_str()),
                Some("json" | "retry")
            )
        })
        .take(64)
    {
        let path = item.path();
        if !item.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        // A full queue here must not count toward the stale request limit.
        // A restarted tray will still reject old requests.
        let age = item.metadata()?.modified()?.elapsed().unwrap_or_default();
        if age.saturating_sub(blocked) >= Duration::from_secs(120) {
            fs::remove_file(path)?;
            anyhow::bail!("右键发送请求已过期，请重新选择文件发送");
        }
        let request = records::document(&path, 1024 * 1024)
            .and_then(|value| Ok(serde_json::from_value::<Vec<String>>(value)?));
        let args = match request {
            Ok(args) if args.len() >= 2 => args,
            Err(e) if e.is::<std::io::Error>() => return Err(e),
            _ => {
                fs::remove_file(path)?;
                anyhow::bail!("无法读取右键发送请求，请重新选择文件发送");
            }
        };
        let claimed = path.with_extension("processing");
        fs::rename(&path, &claimed)?;
        if !enqueue(&args[0], &args[1..]) {
            fs::rename(&claimed, path.with_extension("retry"))?;
            return Ok(true);
        }
        let _ = fs::remove_file(claimed);
    }
    Ok(false)
}

/// Legacy trays leave the lock file on disk after releasing their lock.
fn legacy_tray_idle(path: &Path) -> bool {
    match fs::OpenOptions::new().write(true).open(path) {
        Ok(file) => file.try_lock().is_ok(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

impl Runtime {
    /// A signed folder hint or a temporary upload must not trigger a receipt alert.
    fn incoming(&mut self) -> bool {
        let modified = fs::metadata(&self.receipts)
            .and_then(|meta| meta.modified())
            .ok();
        if self.modified == modified {
            return false;
        }
        self.modified = modified;
        let Ok(items) = fs::read_dir(&self.receipts) else {
            return false;
        };
        let mut added = false;
        let mut next = HashSet::new();
        for file in items.flatten() {
            let Ok(name) = file.file_name().into_string() else {
                continue;
            };
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            if id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()) {
                added |= !self.seen.contains(&name);
                next.insert(name);
            }
        }
        self.seen = next;
        added
    }
}

/// Consume a single, atomically published control or notification record.
fn take(path: &str) -> Option<String> {
    // A second atomic publication between read and remove must survive.
    let claimed = format!("{path}.consumed");
    fs::rename(path, &claimed).ok()?;
    let body = records::document_bytes(Path::new(&claimed), 1 << 20).ok();
    let _ = fs::remove_file(claimed);
    String::from_utf8(body?).ok()
}

/// Refresh the platform icon and labels without keeping a UI or network client loaded.
fn tick() -> Snapshot {
    let (received, retry) = RUNTIME.with_borrow_mut(|runtime| {
        #[cfg(any(windows, target_os = "macos"))]
        runtime.agent.poll();
        let previous = runtime.modified;
        let received = runtime.incoming();
        if previous != runtime.modified
            && let Some(bridge) = &runtime.bridge
        {
            bridge.dispatch("refresh-meta");
        }
        let due = runtime
            .last_retry
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(60));
        if due {
            runtime.last_retry = Some(Instant::now());
        }
        (
            received,
            due && Path::new("inbox.pending").exists() && legacy_tray_idle(Path::new("tray.lock")),
        )
    });
    let quit = take("tray.exit").is_some();
    let outbox_notice = RUNTIME.with_borrow_mut(|runtime| {
        if quit || bridge::closing() {
            return None;
        }
        let bridge = runtime.bridge.as_ref()?;
        let outbox = Path::new("shell-outbox");
        // The directory changes on atomic publication. A blocked queue or
        // a partial batch must be revisited even on coarse timestamps.
        let version = match fs::symlink_metadata(outbox) {
            Ok(meta) if meta.is_dir() && records::plain(&meta) => meta.modified().ok(),
            _ => {
                runtime.shell_version = None;
                runtime.outbox_blocked = None;
                return None;
            }
        };
        if runtime.outbox_blocked.is_none()
            && runtime
                .shell_version
                .is_some_and(|(v, t)| Some(v) == version && t.elapsed() < Duration::from_secs(5))
        {
            return None;
        }
        runtime.shell_version = None;
        let mut empty = true;
        let blocked = runtime
            .outbox_blocked
            .map_or(Duration::ZERO, |t| t.elapsed());
        match shell_requests(outbox, blocked, |id, files| {
            empty = false;
            bridge.send_files(id, files)
        }) {
            Ok(true) if runtime.outbox_blocked.is_none() => {
                runtime.outbox_blocked = Some(Instant::now());
                Some("发送队列繁忙，右键发送请求已保留，将自动重试".to_owned())
            }
            Ok(true) => None,
            Ok(false) => {
                if empty {
                    runtime.shell_version = version.map(|v| (v, Instant::now()));
                }
                runtime.outbox_blocked = None;
                None
            }
            Err(e) => Some(format!("右键发送失败：{e}")),
        }
    });
    if !quit && let Some(action) = take("tray.action") {
        dispatch(action.trim());
    }
    if !quit && retry {
        dispatch("retry-sync");
    }
    let config = fs::read_to_string("tray.state").unwrap_or_default();
    let mut fields = config.lines();
    let enabled = fields.next() == Some("1");
    let auto = fields.next() == Some("1");
    let jobs = fields
        .next()
        .and_then(|field| field.parse::<u32>().ok())
        .unwrap_or_default();
    let peer = fields
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("未选择设备");
    #[cfg(any(windows, target_os = "macos"))]
    let connection = enabled
        .then(|| RUNTIME.with_borrow(|r| r.agent.pid()))
        .flatten()
        .and_then(|owner| {
            // The tray owns this live child. Ignore stale records without polling its PID file.
            let data = fs::read_to_string("connection").ok()?;
            let mut fields = data.split_whitespace();
            match (
                fields.next()?.parse::<u32>().ok()?,
                fields.next()?,
                fields.next(),
            ) {
                (pid, state @ ("connected" | "waiting" | "disconnected"), None) if pid == owner => {
                    Some(state.to_owned())
                }
                _ => None,
            }
        });
    #[cfg(target_os = "linux")]
    let connection = enabled.then(|| records::status(Path::new("."))).flatten();
    let state = connection.as_deref().unwrap_or("stopped");
    let label = match state {
        "connected" => "已连接",
        "waiting" => "等待连接",
        "disconnected" => "连接中断",
        _ => "已停止",
    };
    let title = format!("剪贴板 · {label}  |  {peer}");
    let notification = outbox_notice
        .or_else(|| take("tray.message"))
        .or_else(|| received.then(|| String::from("已收到文件，请在传输任务中查看")));
    Snapshot {
        state: if jobs > 0 { "busy" } else { state }.into(),
        title,
        enabled,
        auto,
        quit,
        notification,
    }
}

/// Portable archives contain no machine identity. Only the process holding
/// the tray lock may initialize one. An incomplete pair needs recovery.
fn portable_identity(root: &Path) -> Result<()> {
    use std::process::{Command, Stdio};
    let key = Path::new("device.key");
    let cert = Path::new("device.der");
    if !key.try_exists()? && !cert.try_exists()? {
        let mut cmd = Command::new(root.join(if cfg!(windows) {
            "lanhub-agent.exe"
        } else {
            "lanhub"
        }));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let status = cmd
            .arg("init")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        anyhow::ensure!(
            status.success(),
            "无法生成便携版设备身份，请检查解压目录权限"
        );
    }
    for path in [key, cert] {
        let meta = path
            .symlink_metadata()
            .context("便携版设备身份不完整，请从备份恢复")?;
        anyhow::ensure!(
            meta.is_file() && records::plain(&meta) && meta.len() > 0,
            "设备身份文件异常"
        );
    }
    Ok(())
}

fn main() -> Result<()> {
    let exe = env::current_exe()?;
    let bin = exe.parent().context("missing application folder")?;
    #[cfg(target_os = "macos")]
    let profile = macos_home::profile()?;
    #[cfg(target_os = "macos")]
    let root = profile.as_path();
    #[cfg(not(target_os = "macos"))]
    let root = bin;
    let home = PathBuf::from(
        env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).context("missing home")?,
    );
    let mut args: Vec<String> = env::args().skip(1).collect();
    let send = args.len() >= 3 && args[0] == "send-id";
    if send {
        for arg in &mut args[2..] {
            *arg = std::path::absolute(&*arg)?
                .to_str()
                .context("文件名无效")?
                .to_owned();
        }
    }
    env::set_current_dir(root)?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open("native.lock")?;
    let portable = root.join("portable.flag").is_file();
    let requested = env::args()
        .nth(1)
        .or_else(|| (portable || cfg!(target_os = "macos")).then(|| "settings".to_string()))
        .filter(|op| matches!(op.as_str(), "settings" | "tasks"));
    let running = match lock.try_lock() {
        Ok(()) => false,
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    };
    if send {
        if !running || bridge::closing() {
            drop(lock);
            return bridge::standalone(root.to_owned(), home, &args[1], &args[2..]);
        }
        let body = serde_json::to_vec(&args[1..])?;
        anyhow::ensure!(body.len() < 1024 * 1024, "选择的文件过多");
        fs::create_dir_all("shell-outbox")?;
        let outbox = fs::symlink_metadata("shell-outbox")?;
        anyhow::ensure!(
            outbox.is_dir() && records::plain(&outbox),
            "无效的右键发送队列目录"
        );
        let temp = PathBuf::from(format!(
            "shell-outbox/{}-{}.tmp",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::write(&temp, body)?;
        let request = temp.with_extension("json");
        fs::rename(&temp, &request)?;
        // Quit may have started between the first check and publication.
        // Only the process that reclaims this exact request may send it.
        if bridge::closing() && fs::remove_file(request).is_ok() {
            drop(lock);
            return bridge::standalone(root.to_owned(), home, &args[1], &args[2..]);
        }
        #[cfg(windows)]
        platform::wake();
        return Ok(());
    }
    if running {
        if let Some(op) = requested {
            let temp = format!("open-{}.tmp", std::process::id());
            fs::write(&temp, op)?;
            fs::rename(temp, "tray.action")?;
            #[cfg(windows)]
            platform::wake();
        }
        return Ok(());
    }
    if portable || cfg!(target_os = "macos") {
        portable_identity(bin)?;
    }
    for stale in [
        "tray.exit",
        "tray.closing",
        "tray.action",
        "tray.message",
        "agent.cmd",
        "agent.pid",
        "agent.reply",
    ] {
        let _ = fs::remove_file(stale);
    }
    RUNTIME.with_borrow_mut(|runtime| {
        runtime.receipts = home.join("LANHub/.receipts");
        runtime.incoming();
        runtime.bridge = Some(bridge::Bridge::start(root.to_owned(), home));
        runtime.last_retry = Some(Instant::now());
    });
    fs::write("native.pid", std::process::id().to_string())?;
    fs::write("native.ui", std::process::id().to_string())?;
    dispatch("bootstrap");
    if let Some(op) = requested {
        dispatch(&op);
    }
    let result = platform::run();
    // Let a running input helper release control before the tray disappears.
    RUNTIME.with_borrow_mut(|runtime| runtime.bridge.take());
    let _ = fs::remove_file("native.ui");
    let _ = fs::remove_file("native.pid");
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_legacy_lock_does_not_block_folder_retries() -> Result<()> {
        let path = env::temp_dir().join(format!("lanhub-tray-test-{}.lock", std::process::id()));
        let file = fs::File::create_new(&path)?;
        file.try_lock()?;
        assert!(!legacy_tray_idle(&path));
        drop(file);
        assert!(legacy_tray_idle(&path));
        fs::remove_file(&path)?;
        assert!(legacy_tray_idle(&path));
        Ok(())
    }

    #[test]
    fn full_queue_retains_one_send_request_until_accepted() -> Result<()> {
        let outbox = env::temp_dir().join(format!("lanhub-outbox-{}", std::process::id()));
        fs::create_dir(&outbox)?;
        fs::write(outbox.join("request.json"), r#"["test","数据 1","folder"]"#)?;
        for _ in 0..2 {
            assert!(shell_requests(&outbox, Duration::ZERO, |_, _| false)?);
            assert!(outbox.join("request.retry").is_file());
        }
        let delay = Duration::from_secs(180);
        fs::OpenOptions::new()
            .write(true)
            .open(outbox.join("request.retry"))?
            .set_modified(SystemTime::now() - delay)?;
        let mut queued = 0;
        for _ in 0..2 {
            assert!(!shell_requests(&outbox, delay, |id, paths| {
                assert_eq!(id, "test");
                assert_eq!(paths, ["数据 1", "folder"]);
                queued += 1;
                true
            })?);
        }
        assert_eq!(queued, 1);
        fs::remove_dir(outbox)?;
        Ok(())
    }
}
