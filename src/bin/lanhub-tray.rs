//! A small native tray. Desktop runtimes are launched on demand and may exit independently.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[path = "../tray/bridge.rs"]
mod bridge;
#[path = "../tray/records.rs"]
mod records;
#[path = "../tray/jobs/recovery_format.rs"]
mod recovery_format;
#[path = "../tray/snapshot.rs"]
mod snapshot;

#[cfg(windows)]
#[path = "../tray/agent.rs"]
mod agent;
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
    outbox_blocked: Option<Instant>,
    inbox_version: Option<SystemTime>,
    receipts: PathBuf,
    modified: Option<SystemTime>,
    seen: HashSet<String>,
    last_retry: Option<Instant>,
    #[cfg(windows)]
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
    let text = fs::read_to_string(path).ok()?;
    fs::remove_file(path).ok()?;
    Some(text)
}

/// Refresh the platform icon and labels without keeping a UI or network client loaded.
fn tick() -> Snapshot {
    let (received, retry) = RUNTIME.with_borrow_mut(|runtime| {
        #[cfg(windows)]
        runtime.agent.poll();
        let modified = fs::metadata(&runtime.receipts)
            .and_then(|m| m.modified())
            .ok();
        if runtime.inbox_version != modified {
            runtime.inbox_version = modified;
            if let Some(bridge) = &runtime.bridge {
                bridge.dispatch("refresh-meta");
            }
        }
        let retry = Path::new("inbox.pending").exists()
            && runtime
                .last_retry
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
            && legacy_tray_idle(Path::new("tray.lock"));
        if retry {
            runtime.last_retry = Some(Instant::now());
        }
        (runtime.incoming(), retry)
    });
    let quit = take("tray.exit").is_some();
    let outbox_notice = RUNTIME.with_borrow_mut(|runtime| {
        if quit || bridge::closing() {
            return None;
        }
        let bridge = runtime.bridge.as_ref()?;
        let blocked = runtime
            .outbox_blocked
            .map_or(Duration::ZERO, |t| t.elapsed());
        match shell_requests(Path::new("shell-outbox"), blocked, |id, files| {
            bridge.send_files(id, files)
        }) {
            Ok(true) if runtime.outbox_blocked.is_none() => {
                runtime.outbox_blocked = Some(Instant::now());
                Some("发送队列繁忙，右键发送请求已保留，将自动重试".to_owned())
            }
            Ok(true) => None,
            Ok(false) => {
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
    let key = root.join("device.key");
    let cert = root.join("device.der");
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
            .current_dir(root)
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
    let root = exe.parent().context("missing application folder")?;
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
        .or_else(|| portable.then(|| "settings".to_string()))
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
    if portable {
        portable_identity(root)?;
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
        runtime.inbox_version = runtime.modified;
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
