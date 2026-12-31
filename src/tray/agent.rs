//! Native clipboard lifetime belongs to the tray, independent of the settings UI.
use std::{
    fs, io,
    net::SocketAddr,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// Publish a complete ASCII record in the private installation directory.
fn publish(name: &str, content: &str) -> io::Result<()> {
    let temp = format!("{name}.tmp");
    fs::write(&temp, content)?;
    fs::rename(temp, name)
}

/// Keep the lifetime pipe in Child. No payload is sent, and the OS also
/// closes its write end if this tray exits without running destructors.
fn spawn_clipboard(cmd: &mut Command, mode: &str, address: &str) -> io::Result<Child> {
    cmd.args([mode, address])
        .env("LANHUB_TRAY_CLIPBOARD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

// Leave enough time to reply within the worker's 8s budget even with
// Windows' 1.5s timer. Never block the tray while the child initializes.
const START_TIMEOUT: Duration = Duration::from_secs(4);

fn ready(pid: Option<u32>, record: &str, elapsed: Duration) -> io::Result<bool> {
    let pid = pid.ok_or(io::ErrorKind::BrokenPipe)?;
    let mut fields = record.split_ascii_whitespace();
    // The network loop publishes only after taking the lock, loading both
    // identities and binding the listener. An offline connecting peer may
    // already be retrying by the time we poll; it needn't be online.
    let started = fields.next().and_then(|s| s.parse().ok()) == Some(pid)
        && matches!(
            fields.next(),
            Some("waiting" | "connected" | "disconnected")
        )
        && fields.next().is_none();
    // A native menu can defer tray ticks past the deadline even when
    // the child published its state promptly.
    if !started && elapsed >= START_TIMEOUT {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(started)
}

/// Own only handles created by this tray. PID files are observations, never kill targets.
#[derive(Default)]
pub struct Agent {
    child: Option<Child>,
    starting: Option<(String, Instant)>,
    reply: Option<String>,
}

impl Agent {
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    /// Reclaim the published PID only if it still identifies our own worker.
    fn forget(&mut self) {
        if let Some(child) = self.child.take()
            && fs::read_to_string("agent.pid").is_ok_and(|pid| pid.trim() == child.id().to_string())
        {
            let _ = fs::remove_file("agent.pid");
        }
    }

    /// Wait for the clipboard lock to be released before accepting another start.
    fn stop(&mut self) -> io::Result<()> {
        if let Some(child) = &mut self.child {
            if child.try_wait()?.is_none() {
                // A natural exit between try_wait and kill also counts as stopped.
                if let Err(error) = child.kill()
                    && child.try_wait()?.is_none()
                {
                    return Err(error);
                }
                child.wait()?;
            }
            self.forget();
        }
        Ok(())
    }

    /// Replace our child using the current profile, never a command-supplied path.
    fn start(&mut self) -> io::Result<()> {
        let profile = fs::read_to_string("profile")?;
        let mut fields = profile.split_ascii_whitespace();
        let mode = fields.next().unwrap_or_default();
        let address = fields.next().unwrap_or_default();
        if !matches!(mode, "listen" | "connect") || address.parse::<SocketAddr>().is_err() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.stop()?;
        // A PID can be reused. Require a newly published connection record.
        if let Err(e) = fs::remove_file("connection")
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e);
        }
        #[cfg(windows)]
        let mut cmd = {
            use std::os::windows::process::CommandExt;
            let mut c = Command::new(std::env::current_dir()?.join("lanhub-agent.exe"));
            c.creation_flags(0x0800_0000);
            c
        };
        #[cfg(target_os = "macos")]
        let mut cmd = {
            let mut c = Command::new(std::env::current_exe()?.with_file_name("lanhub"));
            c.env("LANHUB_MAC_CLIPBOARD", "1");
            c
        };
        let mut child = spawn_clipboard(&mut cmd, mode, address)?;
        if child.try_wait()?.is_some() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        let pid = child.id().to_string();
        self.child = Some(child);
        if let Err(error) = publish("agent.pid", &pid) {
            let _ = self.stop();
            return Err(error);
        }
        Ok(())
    }

    /// Validate a single request and retain its response for transient sharing violations.
    fn handle(&mut self, request: &str) {
        let mut fields = request.split_ascii_whitespace();
        let id = fields.next().unwrap_or_default();
        if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return;
        }
        let result = match (fields.next(), fields.next()) {
            (Some("start"), None) => {
                let result = self.start();
                if result.is_ok() {
                    self.starting = Some((id.into(), Instant::now()));
                    return;
                }
                result
            }
            (Some("stop"), None) => self.stop(),
            _ => Err(io::ErrorKind::InvalidInput.into()),
        };
        let status = if result.is_ok() { "ok" } else { "error" };
        self.reply = Some(format!("{id} {status}"));
    }

    /// Reap exited workers and process at most one atomic request per tray tick.
    /// Call on the tray thread with the installation directory as the working directory.
    /// A reply publication failure is retried without repeating the operation.
    pub fn poll(&mut self) {
        if let Some(child) = &mut self.child
            && matches!(child.try_wait(), Ok(Some(_)))
        {
            self.forget();
        }
        if let Some((id, since)) = &self.starting {
            let record = fs::read_to_string("connection").unwrap_or_default();
            let result = ready(self.child.as_ref().map(Child::id), &record, since.elapsed());
            if matches!(result, Ok(false)) {
                return;
            }
            let status = if result.is_ok() { "ok" } else { "error" };
            self.reply = Some(format!("{id} {status}"));
            self.starting = None;
            if result.is_err() {
                let _ = self.stop();
            }
        }
        // Claim the exact request before reading so a later command cannot be deleted.
        if self.reply.is_none() && fs::rename("agent.cmd", "agent.processing").is_ok() {
            if let Ok(request) = fs::read_to_string("agent.processing") {
                self.handle(&request);
            }
            let _ = fs::remove_file("agent.processing");
        }
        if let Some(reply) = &self.reply
            && publish("agent.reply", reply).is_ok()
        {
            self.reply = None;
        }
    }
}

impl Drop for Agent {
    /// Never intentionally leave a clipboard listener behind when the tray exits.
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn clipboard_child_observes_owner_eof() {
    use std::time::{Duration, Instant};
    // A stand-in for a native agent. Never open the system clipboard.
    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        r#"test "$LANHUB_TRAY_CLIPBOARD" = 1 || exit 2
        if read -r unused; then exit 3; else exit 0; fi"#,
    ]);
    let mut child = spawn_clipboard(&mut cmd, "listen", "127.0.0.1:47521").unwrap();
    let owner = child.stdin.take().expect("missing ownership pipe");
    assert!(child.try_wait().unwrap().is_none());
    drop(owner);
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("child survived the owner pipe closing");
}

#[test]
fn late_poll_accepts_only_the_live_childs_ready_state() {
    let elapsed = START_TIMEOUT + Duration::from_secs(1);
    for status in ["waiting", "connected", "disconnected"] {
        assert!(ready(Some(71), &format!("71 {status}"), elapsed).unwrap());
    }
    for record in ["72 connected", "71 invalid", "71 waiting extra"] {
        assert_eq!(
            ready(Some(71), record, elapsed).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}

#[test]
fn clipboard_start_requires_the_live_childs_own_state() {
    for status in ["waiting", "connected", "disconnected"] {
        assert!(ready(Some(71), &format!("71 {status}"), Duration::ZERO).unwrap());
    }
    for record in ["", "72 waiting", "71 invalid", "71 waiting extra"] {
        assert!(!ready(Some(71), record, Duration::ZERO).unwrap());
    }
    assert_eq!(
        ready(None, "71 connected", Duration::ZERO)
            .unwrap_err()
            .kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(
        ready(Some(71), "", START_TIMEOUT).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
}
