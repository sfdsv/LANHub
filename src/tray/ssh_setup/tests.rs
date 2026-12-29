//! No network or real SSH configuration. Each case owns a disposable home.
use super::*;

/// A unique directory discarded with any ephemeral keys on test failure.
struct Home(PathBuf);
impl Home {
    fn new() -> Self {
        let root = env::temp_dir().join(format!("lanhub-setup-{}", config::random_id().unwrap()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn ssh(&self) -> PathBuf {
        self.0.join(".ssh")
    }

    fn prepare(&self, device: &Value) -> Result<String> {
        private_dir(&self.ssh())?;
        prepare_key(&self.ssh(), device)
    }
}
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The literal address is documentation-only and is never contacted.
fn device() -> Value {
    json!({"host":"192.0.2.75","user":"fixture","port":2202,"alias":"sandbox"})
}

/// A structurally valid synthetic SSH blob for testing command serialization.
fn synthetic() -> String {
    let mut raw = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
    raw.extend([7u8; 32]);
    STANDARD.encode(raw)
}

#[test]
fn public_material_is_canonical() {
    let blob = synthetic();
    assert_eq!(
        public_blob(format!("ssh-ed25519 {blob} ignored comment").as_bytes()).unwrap(),
        blob
    );
    for invalid in [
        format!("ssh-rsa {blob}"),
        format!("ssh-ed25519 {blob}';id"),
        "ssh-ed25519 AAAA".into(),
    ] {
        assert!(public_blob(invalid.as_bytes()).is_err());
    }
}

#[test]
fn key_reuse_and_exact_binding() {
    let home = Home::new();
    let dev = device();
    let blob = home.prepare(&dev).unwrap();
    let dir = home.ssh().join("lanhub/sandbox");
    let public = dir.join("id_ed25519.pub");
    assert_eq!(public_blob(&fs::read(&public).unwrap()).unwrap(), blob);
    fs::write(&public, format!("ssh-ed25519 {} unrelated", synthetic())).unwrap();
    assert_eq!(home.prepare(&dev).unwrap(), blob);
    for (field, changed) in [
        ("host", json!("other.test")),
        ("user", json!("other")),
        ("port", json!(22)),
    ] {
        let mut different = dev.clone();
        different[field] = changed;
        assert!(home.prepare(&different).is_err());
    }
    assert_eq!(home.prepare(&dev).unwrap(), blob);
    fs::remove_file(dir.join("target.json")).unwrap();
    assert!(home.prepare(&dev).is_err());
    assert!(!dir.join("target.json").exists());
}

#[cfg(unix)]
#[test]
fn reject_dangling_and_nested_links() {
    use std::os::unix::fs::symlink;
    for relative in [
        ".ssh",
        ".ssh/lanhub",
        ".ssh/lanhub/sandbox",
        ".ssh/lanhub/sandbox/id_ed25519",
        ".ssh/lanhub/sandbox/id_ed25519.pub",
        ".ssh/lanhub/sandbox/target.json",
        ".ssh/lanhub/sandbox/.keygen.lock",
    ] {
        let home = Home::new();
        let target = home.0.join("absent");
        let mut path = home.0.clone();
        for part in Path::new(relative).parent().unwrap().components() {
            path.push(part);
            private_dir(&path).unwrap();
        }
        let link = home.0.join(relative);
        symlink(&target, &link).unwrap();
        assert!(home.prepare(&device()).is_err(), "{relative}");
        assert_eq!(link.read_link().unwrap(), target);
        assert!(!target.exists());
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn local_script(home: &Home) -> i32 {
    Command::new("/bin/sh")
        .arg("-c")
        .arg(remote_command(&synthetic(), false, false))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home.0)
        .current_dir(&home.0)
        .stdin(Stdio::null())
        .status()
        .unwrap()
        .code()
        .unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn unix_remote_is_idempotent_and_preserves_options() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    assert_eq!(local_script(&home), 0);
    let path = home.ssh().join("authorized_keys");
    let first = fs::read_to_string(&path).unwrap();
    assert_eq!(first.trim(), format!("ssh-ed25519 {} LANHub", synthetic()));
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(local_script(&home), 0);
    assert_eq!(fs::read_to_string(&path).unwrap(), first);
    let limited = format!(
        "restrict,command=\"internal-sftp\" ssh-ed25519 {} current",
        synthetic()
    );
    fs::write(&path, &limited).unwrap();
    assert_eq!(local_script(&home), 0);
    assert_eq!(fs::read_to_string(&path).unwrap(), limited);
    fs::write(&path, "# original").unwrap();
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| assert_eq!(local_script(&home), 0));
        }
    });
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        format!("# original{first}")
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn unix_remote_refuses_links_and_unsafe_permissions() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let home = Home::new();
    let other = home.0.join("other");
    fs::create_dir(&other).unwrap();
    symlink(&other, home.ssh()).unwrap();
    assert_eq!(local_script(&home), 42);
    assert!(!other.join("authorized_keys").exists());
    fs::remove_file(home.ssh()).unwrap();
    private_dir(&home.ssh()).unwrap();
    let target = other.join("safe");
    fs::write(&target, "untouched").unwrap();
    let file = home.ssh().join("authorized_keys");
    symlink(&target, &file).unwrap();
    assert_eq!(local_script(&home), 42);
    fs::remove_file(&file).unwrap();
    fs::hard_link(&target, &file).unwrap();
    assert_eq!(local_script(&home), 42);
    assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
    fs::remove_file(&file).unwrap();
    fs::write(&file, "# original").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();
    assert_eq!(local_script(&home), 42);
    assert_eq!(fs::read_to_string(file).unwrap(), "# original");
}

#[test]
fn windows_command_fits_and_separates_shared_consent() {
    for shared in [false, true] {
        let command = remote_command(&synthetic(), true, shared);
        assert!(
            command.len() <= 7900,
            "Windows command length {}",
            command.len()
        );
        let encoded = command
            .strip_prefix("powershell.exe -NoProfile -NonInteractive -EncodedCommand ")
            .unwrap();
        let bytes = STANDARD.decode(encoded).unwrap();
        let script = String::from_utf16(
            &bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&s| u16::from_le_bytes(s))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(script.contains(&format!("$allowShared = ${shared}")));
        assert!(script.contains("if ($admin -and !$allowShared) { exit 41 }"));
        assert!(script.contains(&synthetic()));
        assert!(!script.contains("@KEY@") && !script.contains("@SHARED@"));
    }
}

#[cfg(unix)]
#[test]
fn detached_launcher_does_not_cancel_live_prompt() {
    let home = Home::new();
    let ticket = Ticket(home.0.join("prompt.pending"));
    let lease = fs::File::create(ticket.running()).unwrap();
    lease.lock().unwrap();
    assert!(ticket.active().unwrap());
    let mut launcher = Command::new("/usr/bin/true").spawn().unwrap();
    let result = ticket.result();
    let publisher = thread::spawn(move || {
        thread::sleep(Duration::from_millis(2300));
        config::put(result, r#"{"code":0}"#).unwrap();
        drop(lease);
    });
    assert_eq!(ticket.wait(&mut launcher).unwrap(), 0);
    publisher.join().unwrap();
    launcher.wait().unwrap();
}

#[cfg(unix)]
#[test]
fn closing_terminal_releases_lock_and_cancels_early() {
    let home = Home::new();
    let ticket = Ticket(home.0.join("prompt.pending"));
    let lease = fs::File::create(ticket.running()).unwrap();
    lease.lock().unwrap();
    assert!(ticket.active().unwrap());
    drop(lease);
    // A concurrent fork can briefly hold another reference until exec
    // closes the inherited descriptor. The real waiter polls as well.
    let deadline = Instant::now() + Duration::from_secs(1);
    while ticket.active().unwrap() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!ticket.active().unwrap());
    let mut launcher = Command::new("/usr/bin/true").spawn().unwrap();
    let start = Instant::now();
    assert!(
        ticket
            .wait(&mut launcher)
            .unwrap_err()
            .to_string()
            .contains("已关闭")
    );
    assert!(start.elapsed() < Duration::from_secs(6));
    launcher.wait().unwrap();
    drop(ticket);
    assert!(!home.0.join("prompt.running").exists());
}
