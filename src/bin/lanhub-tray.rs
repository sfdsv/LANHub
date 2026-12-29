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

/// Consume only local SendTo requests. The worker rechecks destination grants.
fn shell_requests() {
    // Shell requests are atomically renamed into place. Keep a bounded
    // fallback for filesystems with coarse directory timestamps.
    let Ok(version) = fs::symlink_metadata("shell-outbox").and_then(|m| {
        if m.is_dir() && records::plain(&m) {
            m.modified()
        } else {
            Err(std::io::ErrorKind::InvalidData.into())
        }
    }) else {
        return;
    };
    let unchanged = RUNTIME.with_borrow(|r| {
        r.shell_version
            .is_some_and(|(v, t)| v == version && t.elapsed() < Duration::from_secs(5))
    });
    if unchanged {
        return;
    }
    let Ok(entries) = fs::read_dir("shell-outbox") else {
        return;
    };
    let mut count = 0;
    for item in entries.flatten() {
        let path = item.path();
        if path.extension().is_none_or(|ext| ext != "json")
            || !item.file_type().is_ok_and(|kind| kind.is_file())
        {
            continue;
        }
        count += 1;
        if count > 64 {
            return;
        }
        let claimed = path.with_extension("processing");
        if fs::rename(&path, &claimed).is_err() {
            continue;
        }
        if fs::metadata(&claimed).is_ok_and(|meta| {
            meta.len() < 1024 * 1024
                && meta
                    .modified()
                    .is_ok_and(|time| time.elapsed().unwrap_or_default().as_secs() < 120)
        }) && let Ok(data) = fs::read(&claimed)
            && let Ok(args) = serde_json::from_slice::<Vec<String>>(&data)
            && args.len() >= 2
        {
            let accepted = RUNTIME.with_borrow(|runtime| {
                runtime
                    .bridge
                    .as_ref()
                    .is_some_and(|bridge| bridge.send_files(&args[0], &args[1..]))
            });
            if !accepted {
                // A busy worker queue must not silently swallow "Send to".
                if fs::rename(&claimed, &path).is_err() {
                    let _ = fs::write("tray.message", "文件发送请求未提交，请重新选择发送");
                }
                return;
            }
        }
        let _ = fs::remove_file(claimed);
    }
    RUNTIME.with_borrow_mut(|r| r.shell_version = Some((version, Instant::now())));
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
            due && Path::new("inbox.pending").exists() && !Path::new("tray.lock").exists(),
        )
    });
    shell_requests();
    if let Some(action) = take("tray.action") {
        dispatch(action.trim());
    }
    if retry {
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
    let owner = RUNTIME.with_borrow(|runtime| runtime.agent.pid());
    #[cfg(any(windows, target_os = "macos"))]
    let running = enabled && owner.is_some();
    #[cfg(target_os = "linux")]
    let running = enabled;
    let connection = if running {
        fs::read_to_string("connection").unwrap_or_default()
    } else {
        String::new()
    };
    let mut record = connection.split_whitespace();
    let pid = record.next().and_then(|text| text.parse::<u32>().ok());
    #[cfg(any(windows, target_os = "macos"))]
    let live = pid.is_some() && pid == owner;
    #[cfg(target_os = "linux")]
    let live = pid.is_some_and(|pid| Path::new(&format!("/proc/{pid}")).exists());
    let mut state = if !running {
        "stopped"
    } else if !live {
        "waiting"
    } else {
        record.next().unwrap_or("waiting")
    };
    let label = match state {
        "connected" => "已连接",
        "waiting" => "等待连接",
        "disconnected" => "连接中断",
        _ => {
            state = "stopped";
            "已停止"
        }
    };
    let title = format!("剪贴板 · {label}  |  {peer}");
    let notification = take("tray.message")
        .or_else(|| received.then(|| String::from("已收到文件，请在传输任务中查看")));
    Snapshot {
        state: if jobs > 0 { "busy" } else { state }.into(),
        title,
        enabled,
        auto,
        quit: take("tray.exit").is_some(),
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
        if !running {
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
        fs::rename(&temp, temp.with_extension("json"))?;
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
