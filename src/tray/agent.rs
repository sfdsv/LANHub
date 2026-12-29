//! Native clipboard lifetime belongs to the tray, independent of the settings UI.
use std::{
    fs, io,
    net::SocketAddr,
    process::{Child, Command, Stdio},
};

/// Publish a complete ASCII record in the private installation directory.
fn publish(name: &str, content: &str) -> io::Result<()> {
    let temp = format!("{name}.tmp");
    fs::write(&temp, content)?;
    fs::rename(temp, name)
}

/// Own only handles created by this tray. PID files are observations, never kill targets.
#[derive(Default)]
pub struct Agent {
    child: Option<Child>,
    reply: Option<String>,
}

impl Agent {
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
        let mut child = cmd
            .args([mode, address])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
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
            (Some("start"), None) => self.start(),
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
