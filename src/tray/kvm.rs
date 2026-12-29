//! The tray owns the lifetime of the input session. Closing the dashboard or
//! changing the clipboard peer never implicitly grants or revokes input access.
use crate::records;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

#[path = "input_grant.rs"]
mod input_grant;
use input_grant::{GRANT, Grant};
#[path = "input_monitor.rs"]
mod input_monitor;
pub(crate) use input_monitor::InputMonitor;

const SUPPORTED: bool = cfg!(any(windows, target_os = "macos"));
const PERMISSION_CHANGED: &str = "键鼠授权或配对信息已变化，请重新确认共享设备。";

const STATE: &str = "input-share.state";

fn transient(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|e| {
        matches!(
            e.kind(),
            io::ErrorKind::Interrupted
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::PermissionDenied
        ) || (cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 33)))
    })
}

/// Only retry a failed read, never a mismatching identity. A concurrent
/// atomic save normally completes before the second open.
fn checked_grant(root: &Path) -> Result<Grant> {
    match Grant::load(root) {
        Err(e) if transient(&e) => Grant::load(root),
        other => other,
    }
}

fn publish(root: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut salt = [0; 16];
    getrandom::getrandom(&mut salt).map_err(|_| anyhow::anyhow!("无法创建键鼠授权记录"))?;
    let tmp = root.join(format!(
        ".input-share-{:032x}.tmp",
        u128::from_le_bytes(salt)
    ));
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.create_new(true).write(true).open(&tmp)?;
    let result = file.write_all(bytes).and_then(|_| {
        if name == GRANT {
            file.sync_all()
        } else {
            Ok(())
        }
    });
    drop(file);
    if let Err(err) = result.and_then(|_| fs::rename(&tmp, root.join(name))) {
        let _ = fs::remove_file(tmp);
        return Err(err.into());
    }
    Ok(())
}

impl Grant {
    fn save(&self, root: &Path) -> Result<()> {
        publish(root, GRANT, &serde_json::to_vec(self)?)
    }
}

fn helper() -> Option<PathBuf> {
    if !SUPPORTED {
        return None;
    }
    let path = std::env::current_exe()
        .ok()?
        .with_file_name(if cfg!(windows) {
            "lanhub-kvm.exe"
        } else {
            "lanhub-kvm"
        });
    let meta = path.symlink_metadata().ok()?;
    (meta.is_file() && records::plain(&meta)).then_some(path)
}

pub(crate) fn follows_display(root: &Path) -> bool {
    let path = root.join("input-follow-lg");
    let expected = if cfg!(windows) { "windows" } else { "mac" };
    SUPPORTED
        && path
            .symlink_metadata()
            .is_ok_and(|m| records::plain(&m) && m.is_file() && m.len() <= 16)
        && fs::read_to_string(path).is_ok_and(|text| text.trim() == expected)
}

// Keep helper output independent of the GUI IPC. Only status lines pass through.
enum Status {
    Live(&'static str),
    Permission(String),
    Ping(u16, IpAddr),
    Stopped,
    Error(String),
}

impl Status {
    fn read(reader: &mut impl BufRead) -> Option<Self> {
        let mut line = String::new();
        reader.take(513).read_line(&mut line).ok()?;
        if line.len() > 512 {
            return None;
        }
        let line = line.strip_suffix('\n')?;
        Some(match line.strip_suffix('\r').unwrap_or(line) {
            "waiting" => Self::Live("waiting"),
            "ready" => Self::Live("ready"),
            "peer-permissions" => Self::Live("peer-permissions"),
            "display-check" => Self::Live("display-check"),
            text if text.starts_with("permissions ") => {
                let msg = text.strip_prefix("permissions ")?;
                if msg.is_empty() || !records::printable(msg) {
                    return None;
                }
                Self::Permission(msg.into())
            }
            "sending" => Self::Live("sending"),
            "receiving" => Self::Live("receiving"),
            "stopped" => Self::Stopped,
            text if text.starts_with("ping ") => {
                let (ms, ip) = text.strip_prefix("ping ")?.split_once(' ')?;
                Self::Ping(ms.parse().ok()?, ip.parse().ok()?)
            }
            text => {
                let message = text.strip_prefix("error ")?;
                if message.is_empty() || !records::printable(message) {
                    return None;
                }
                Self::Error(message.into())
            }
        })
    }
}

struct Session {
    child: Child,
    events: Receiver<Status>,
}

impl Session {
    fn launch(exe: &Path, root: &Path, id: &str) -> Result<Self> {
        let mut cmd = Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let mut child = cmd
            .current_dir(root)
            .arg(id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("无法启动键鼠共享组件")?;
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let (tx, events) = mpsc::sync_channel(16);
        thread::spawn(move || {
            while let Some(event) = Status::read(&mut reader) {
                let done = matches!(event, Status::Stopped | Status::Error(_));
                if tx.send(event).is_err() || done {
                    break;
                }
            }
        });
        Ok(Self { child, events })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // EOF lets the helper release held keys and buttons. Never signal a PID
        // read from disk or wait indefinitely on an unresponsive helper.
        drop(self.child.stdin.take());
        let deadline = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default)]
pub(crate) struct InputShare {
    grant: Option<Grant>,
    session: Option<Session>,
    live: Option<&'static str>,
    error: Option<String>,
    permission: Option<String>,
    ping: Option<(u16, IpAddr)>,
    published: Option<Vec<u8>>,
    verified_devices: Vec<u8>,
}

impl InputShare {
    pub fn enabled(&self) -> bool {
        self.grant.is_some()
    }

    pub fn restore(&mut self, root: &Path) {
        if !SUPPORTED {
            return;
        }
        let _ = fs::remove_file(root.join(STATE));
        if matches!(root.join(GRANT).try_exists(), Ok(false)) {
            return;
        }
        match checked_grant(root) {
            Ok(grant) => self.begin(root, grant),
            Err(e) => self.invalid(root, e),
        }
    }

    pub fn start(&mut self, root: &Path, id: &str, retry: bool) -> Result<()> {
        ensure!(helper().is_some(), "未找到键鼠共享组件");
        ensure!(
            self.session.is_none() || (retry && self.live == Some("permissions")),
            "请先停止当前的键鼠共享"
        );
        let grant = if retry {
            // A retry is not permission to pin a replacement certificate.
            let current = checked_grant(root).context(PERMISSION_CHANGED)?;
            ensure!(
                current.device_id == id && self.grant.as_ref() == Some(&current),
                PERMISSION_CHANGED
            );
            self.release();
            current
        } else {
            ensure!(!self.enabled(), "请先关闭当前的键鼠共享");
            let requested = Grant::paired(root, id)?;
            requested.save(root).context("无法保存键鼠授权")?;
            requested
        };
        self.begin(root, grant);
        Ok(())
    }

    fn begin(&mut self, root: &Path, grant: Grant) {
        self.error = None;
        let result = helper()
            .context("未找到键鼠共享组件")
            .and_then(|path| Session::launch(&path, root, &grant.device_id));
        self.verified_devices = Vec::new();
        self.grant = Some(grant);
        match result {
            Ok(session) => {
                self.session = Some(session);
                self.live = Some("waiting");
            }
            Err(e) => self.error = Some(e.to_string()),
        }
        self.report(root);
    }

    // No commands or credentials in the record. Avoid regular disk writes while idle.
    fn report(&mut self, root: &Path) {
        let mut model = self.snapshot(root, false);
        model["trayPid"] = std::process::id().into();
        let bytes = model.to_string().into_bytes();
        if self.published.as_ref() != Some(&bytes) {
            if publish(root, STATE, &bytes).is_ok() {
                self.published = Some(bytes);
            } else {
                // A stale success report is worse than an unavailable one.
                self.clear_report(root);
            }
        }
    }

    fn clear_report(&mut self, root: &Path) {
        self.published = None;
        let _ = fs::remove_file(root.join(STATE));
    }

    pub fn shutdown(&mut self, root: &Path) {
        self.release();
        if SUPPORTED {
            self.clear_report(root);
        }
    }

    fn release(&mut self) {
        self.session = None;
        self.live = None;
        self.permission = None;
        self.ping = None;
    }

    pub fn disable(&mut self, root: &Path) -> Result<()> {
        self.shutdown(root);
        if SUPPORTED
            && let Err(e) = fs::remove_file(root.join(GRANT))
            && e.kind() != io::ErrorKind::NotFound
        {
            self.error = Some("共享已停止，但无法删除授权，请检查目录权限。".into());
            return Err(e).context("无法删除键鼠授权");
        }
        self.grant = None;
        self.verified_devices = Vec::new();
        self.error = None;
        Ok(())
    }

    fn revoke(&mut self, root: &Path) {
        if self.disable(root).is_ok() {
            self.error = Some(PERMISSION_CHANGED.into());
        }
    }

    fn invalid(&mut self, root: &Path, error: anyhow::Error) {
        if transient(&error) {
            // Fail closed. A transient I/O problem must not erase a grant,
            // resume control automatically, or permit retry with a new pin.
            self.release();
            self.error = Some("暂时无法读取键鼠授权，共享已停止。请检查目录权限后重试。".into());
            if self.enabled() {
                self.report(root);
            }
        } else {
            self.revoke(root);
        }
    }

    // Reopen both regular files at every deadline. Never infer ongoing
    // authority from timestamps or lengths. Reuse the parsed result only
    // when all bytes match a previously verified config for this grant.
    fn verify(&mut self, root: &Path) -> Result<()> {
        let grant = self.grant.as_ref().context(PERMISSION_CHANGED)?;
        ensure!(&Grant::read(root)? == grant);
        let bytes = records::document_bytes(&root.join("devices.json"), 16 << 20)?;
        if bytes != self.verified_devices {
            let cfg = serde_json::from_slice(&bytes)?;
            ensure!(&Grant::from_config(&cfg, &grant.device_id)? == grant);
            // Don't permanently retain a multi-megabyte config for an edge case.
            self.verified_devices = if bytes.len() <= 1 << 20 {
                bytes
            } else {
                Vec::new()
            };
        }
        Ok(())
    }

    pub fn poll(&mut self, root: &Path) {
        if !self.enabled() {
            return;
        }
        let validated = self.verify(root).or_else(|e| {
            if transient(&e) {
                self.verify(root)
            } else {
                Err(e)
            }
        });
        if let Err(e) = validated {
            self.invalid(root, e);
            return;
        }
        if self.drain_events() || self.published.is_none() {
            self.report(root);
        }
    }

    fn drain_events(&mut self) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        let mut changed = false;
        for _ in 0..16 {
            match session.events.try_recv() {
                Ok(Status::Permission(msg)) => {
                    changed |=
                        self.live != Some("permissions") || self.permission.as_ref() != Some(&msg);
                    self.live = Some("permissions");
                    self.permission = Some(msg);
                    self.ping = None;
                }
                Ok(Status::Live(state)) => {
                    self.permission = None;
                    changed |= self.live != Some(state);
                    if matches!(state, "waiting" | "peer-permissions" | "display-check") {
                        self.ping = None;
                    }
                    self.live = Some(state);
                }
                Ok(Status::Ping(ms, ip)) => {
                    if matches!(self.live, Some("ready" | "sending" | "receiving")) {
                        changed |= self.ping != Some((ms, ip));
                        self.ping = Some((ms, ip));
                    }
                }
                Err(TryRecvError::Empty) => break,
                Ok(Status::Stopped) => {
                    self.release();
                    return true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.release();
                    self.error = Some("键鼠共享组件意外退出，请重试。".into());
                    return true;
                }
                Ok(Status::Error(message)) => {
                    self.release();
                    self.error = Some(message);
                    return true;
                }
            }
        }
        changed
    }

    pub fn snapshot(&self, root: &Path, standalone: bool) -> Value {
        let available = !standalone && helper().is_some();
        let state = if self.error.is_some() {
            "error"
        } else {
            self.live.unwrap_or("stopped")
        };
        json!({
            "available":available, "enabled":self.enabled(), "running":self.session.is_some() && state!="permissions",
            "deviceId":self.grant.as_ref().map(|g| g.device_id.as_str()).unwrap_or(""),
            "state":state, "message":self.error.as_deref().or(self.permission.as_deref()).unwrap_or(""),
            "latencyMs":self.ping.map(|(ms, _)| ms),
            "peerIp":self.ping.map(|(_, ip)| ip.to_string()).unwrap_or_default(),
            "followDisplay":available && follows_display(root)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "00112233445566778899aabbccddeeff";
    const CERT: &str = "cGVlci1jZXJ0";

    struct Profile(PathBuf);
    impl Profile {
        fn new() -> Self {
            let mut id = [0; 16];
            getrandom::getrandom(&mut id).unwrap();
            let root =
                std::env::temp_dir().join(format!("lanhub-tray-{:x}", u128::from_le_bytes(id)));
            fs::create_dir(&root).unwrap();
            let d = json!({"id":ID,"cert":CERT,"role":"listen","endpoint":"192.0.2.5:47521"});
            fs::write(
                root.join("devices.json"),
                json!({"devices":[d]}).to_string(),
            )
            .unwrap();
            Self(root)
        }
    }
    impl Drop for Profile {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Run with cargo test --release --locked --bin lanhub-tray
    /// profile_authorization_checks -- --ignored --nocapture
    #[test]
    #[ignore = "timing comparison on isolated files"]
    fn profile_authorization_checks() -> Result<()> {
        let profile = Profile::new();
        let root = &profile.0;
        let grant = Grant::paired(root, ID)?;
        grant.save(root)?;
        let mut share = InputShare {
            grant: Some(grant),
            ..Default::default()
        };
        let path = root.join("devices.json");
        let mut cfg = records::document(&path, 1024)?;
        for count in [1, 128] {
            for i in 1..count {
                let mut item = cfg["devices"][0].clone();
                item["id"] = format!("{i:032x}").into();
                item["cert"] = "AAAA".repeat(160).into();
                cfg["devices"].as_array_mut().unwrap().push(item);
            }
            fs::write(&path, cfg.to_string())?;
            share.poll(root);
            // Reproduce the former poll path on the same profile and binary.
            let mut before = [Duration::ZERO; 5];
            let mut after = [Duration::ZERO; 5];
            for i in 0..5 {
                let start = Instant::now();
                for _ in 0..500 {
                    ensure!(share.grant.as_ref() == Some(&checked_grant(root)?));
                    share.drain_events();
                    share.report(root);
                }
                before[i] = start.elapsed();
                let start = Instant::now();
                for _ in 0..500 {
                    share.poll(root);
                    assert!(share.enabled());
                }
                after[i] = start.elapsed();
            }
            before.sort_unstable();
            after.sort_unstable();
            eprintln!(
                "devices={count}, bytes={}, median of 5x500 checks: before={:?}, after={:?}",
                path.metadata()?.len(),
                before[2],
                after[2]
            );
        }
        Ok(())
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn monitor_revokes_without_ui_even_if_size_and_timestamp_stay_the_same() -> Result<()> {
        let p = Profile::new();
        let root = &p.0;
        let grant = Grant::paired(root, ID)?;
        grant.save(root)?;
        let mut input = InputShare {
            grant: Some(grant),
            ..Default::default()
        };
        input.poll(root);
        let mut monitor = InputMonitor::default();
        monitor.watch(root, input);
        let file = root.join("devices.json");
        let original = fs::metadata(&file)?;
        let bytes = fs::read_to_string(&file)?.replace(CERT, "YWJjZGVmZ2hp");
        assert_eq!(bytes.len() as u64, original.len());
        fs::write(&file, bytes)?;
        fs::File::options()
            .write(true)
            .open(&file)?
            .set_modified(original.modified()?)?;
        // No monitor messages at all: revocation must not depend on the UI.
        let start = Instant::now();
        while root.join(GRANT).exists() {
            ensure!(
                start.elapsed() < Duration::from_secs(2),
                "revocation did not run"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!monitor.enabled() && !root.join(STATE).exists());
        monitor.shutdown();
        Ok(())
    }

    #[test]
    fn input_grant_pins_identity_independently_of_clipboard() -> Result<()> {
        let p = Profile::new();
        let root = &p.0;
        assert!(Grant::load(root).is_err());
        assert!(Grant::paired(root, "../x").is_err());
        Grant::paired(root, ID)?.save(root)?;
        let path = root.join("devices.json");
        let mut config = records::document(&path, 1024)?;
        config["active"] = json!("other");
        config["enabled"] = json!(false);
        fs::write(&path, config.to_string())?;
        let mut share = InputShare {
            grant: Some(Grant::load(root)?),
            ..Default::default()
        };
        share.poll(root);
        let snapshot = share.snapshot(root, false);
        assert!(snapshot["enabled"] == true && snapshot["deviceId"] == ID);
        assert!(!snapshot.to_string().contains(CERT));
        assert_eq!(share.snapshot(root, true)["available"], false);
        for (field, value) in [
            ("cert", "bmV3"),
            ("cert", ""),
            ("role", "connect"),
            ("endpoint", "192.0.2.1:47521"),
            ("id", "00112233445566778899aabbccddeef0"),
        ] {
            let mut changed = config.clone();
            changed["devices"][0][field] = json!(value);
            fs::write(&path, changed.to_string())?;
            assert!(Grant::load(root).is_err());
        }
        let d = &config["devices"][0];
        fs::write(&path, json!({"devices":[d, d]}).to_string())?;
        assert!(Grant::load(root).is_err());
        fs::write(&path, r#"{"devices":[]}"#)?;
        share.poll(root);
        assert!(!share.enabled() && share.snapshot(root, false)["state"] == "error");
        if SUPPORTED {
            assert!(!root.join(GRANT).exists());
        }
        share.disable(root)?;
        share.disable(root)?;
        assert_eq!(share.snapshot(root, false)["state"], "stopped");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_readable_by_others_and_linked_grants() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let p = Profile::new();
        let path = p.0.join(GRANT);
        Grant::paired(&p.0, ID)?.save(&p.0)?;
        assert_eq!(path.metadata()?.permissions().mode() & 0o077, 0);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(Grant::load(&p.0).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let other = p.0.join("other");
        fs::rename(&path, &other)?;
        symlink(&other, &path)?;
        assert!(Grant::load(&p.0).is_err());
        assert!(other.exists());
        Ok(())
    }

    #[test]
    fn accepts_bounded_status_only() {
        fn parse(s: &str) -> Option<Status> {
            Status::read(&mut s.as_bytes())
        }
        assert!(matches!(parse("ready\r\n"), Some(Status::Live("ready"))));
        assert!(matches!(parse("ping 5 ::1\n"), Some(Status::Ping(5,ip)) if ip.is_loopback()));
        assert!(matches!(
            parse("error 缺少辅助功能授权\n"),
            Some(Status::Error(_))
        ));
        assert!(matches!(
            parse("permissions 请开启输入监控\n"),
            Some(Status::Permission(_))
        ));
        assert!(matches!(
            parse("peer-permissions\n"),
            Some(Status::Live("peer-permissions"))
        ));
        assert!(matches!(
            parse("display-check\n"),
            Some(Status::Live("display-check"))
        ));
        for bad in [
            "permissions \n",
            "permissions x\ty\n",
            "ping 1 peer.invalid\n",
            "ping 65536 ::1\n",
            "execute\n",
            "error \n",
            "error a\tb\n",
            "stopped",
        ] {
            assert!(parse(bad).is_none());
        }
        assert!(parse(&format!("error {}\n", "x".repeat(600))).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn fake_helper_releases_on_exit_and_revocation() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let p = Profile::new();
        let root = &p.0;
        let exe = root.join("test-bin");
        fs::write(
            &exe,
            r#"#!/bin/sh
echo ready
echo 'ping 12 192.0.2.7'
echo receiving
cat >/dev/null
echo "$1" >released
"#,
        )?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700))?;
        let marker = root.join("input-follow-lg");
        fs::write(&marker, "windows")?;
        assert!(!follows_display(root));
        fs::write(&marker, "mac\n")?;
        assert!(follows_display(root));
        let grant = Grant::paired(root, ID)?;
        grant.save(root)?;
        let mut share = InputShare {
            grant: Some(grant),
            ..Default::default()
        };
        for outcome in ["shutdown", "conflict", "revocation"] {
            share.session = Some(Session::launch(&exe, root, ID)?);
            let deadline = Instant::now() + Duration::from_secs(3);
            while share.live != Some("receiving") {
                share.poll(root);
                ensure!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
            let status = share.snapshot(root, false);
            assert_eq!(status["peerIp"], "192.0.2.7");
            assert_eq!(status["latencyMs"], 12);
            let state_file = root.join(STATE);
            let mut persisted = records::document(&state_file, 4096)?;
            assert_eq!(
                persisted.as_object_mut().unwrap().remove("trayPid"),
                Some(json!(std::process::id()))
            );
            assert_eq!(persisted, status);
            assert_eq!(state_file.metadata()?.permissions().mode() & 0o077, 0);
            match outcome {
                "shutdown" => share.shutdown(root),
                "conflict" => {
                    let error = anyhow::Error::from(io::Error::from(io::ErrorKind::Interrupted))
                        .context("读取冲突");
                    share.invalid(root, error);
                    assert_eq!(records::document(&state_file, 4096)?["state"], "error");
                    share.poll(root);
                    assert!(share.enabled() && share.session.is_none());
                    assert!(Grant::load(root).is_ok());
                    share.error = None;
                }
                _ => {
                    fs::remove_file(root.join("devices.json"))?;
                    share.poll(root);
                }
            }
            assert!(share.session.is_none() && share.ping.is_none());
            assert_eq!(state_file.exists(), outcome == "conflict");
            assert_eq!(root.join(GRANT).exists(), outcome != "revocation");
            let released = root.join("released");
            assert_eq!(fs::read_to_string(&released)?.trim(), ID);
            fs::remove_file(released)?;
        }
        Ok(())
    }
}
