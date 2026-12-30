use super::*;
use std::{fs, path::PathBuf};

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Result<Self> {
        let mut nonce = [0; 8];
        getrandom::getrandom(&mut nonce).map_err(|_| anyhow::anyhow!("random"))?;
        let root = std::env::temp_dir().join(format!(
            "lanhub-ssh-test-{:016x}",
            u64::from_be_bytes(nonce)
        ));
        fs::create_dir(&root)?;
        Ok(Self(root.canonicalize()?))
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn parse_config_in_encounter_order() -> Result<()> {
    let root = Sandbox::new()?;
    let ssh = root.0.join(".ssh");
    let children = ssh.join("test config");
    fs::create_dir_all(&children)?;
    fs::write(
        ssh.join("config"),
        "\u{feff} Host one two !bad m* a? -v a/b user@host # comment\nInclude \"test config/[0-9]*.conf\"\nHost=last",
    )?;
    fs::write(children.join("2.conf"), "Host = four\nInclude config")?;
    fs::write(children.join("1.conf"), "HOST=two three")?;
    fs::write(children.join("ignored.conf"), "Host five")?;
    assert_eq!(
        config::load(&root.0)?,
        ["one", "two", "three", "four", "last"]
    );
    Ok(())
}

#[test]
fn reject_unsafe_ssh_arguments() -> Result<()> {
    let cmd = ssh::sftp_command(&json!({"host":"device", "user":"test", "port":2222}))?;
    let args: Vec<_> = cmd.get_args().map(|v| v.to_str().unwrap()).collect();
    assert!(args.contains(&"StrictHostKeyChecking=yes"));
    assert!(args.contains(&"BatchMode=yes"));
    assert_eq!(
        &args[args.len() - 7..],
        ["-l", "test", "-p", "2222", "-s", "device", "sftp"]
    );
    for bad in [
        json!({"host":"-v"}),
        json!({"host":"x y"}),
        json!({"host":"ok","user":"a;exit"}),
        json!({"host":"ok","port":true}),
        json!({"host":"ok","port":65536}),
    ] {
        assert!(ssh::sftp_command(&bad).is_err());
    }
    Ok(())
}

#[test]
fn pinned_sftp_preserves_alias_and_rejects_invalid_or_conflicting_overrides() -> Result<()> {
    let device = json!({"host":"office","user":"alice","port":2200});
    for (address, option) in [
        ("host.example", "HostName=host.example"),
        ("192.0.2.1", "HostName=192.0.2.1"),
        ("2001:db8::42", "HostName=2001:db8::42"),
        ("[::1]", "HostName=::1"),
        ("fe80::1%12", "HostName=fe80::1%%12"),
    ] {
        let cmd = ssh::pinned_sftp_command(&device, &format!("alice@{address}:2200"))?;
        let args: Vec<_> = cmd.get_args().map(|v| v.to_str().unwrap()).collect();
        for expected in [
            option,
            "CanonicalizeHostname=no",
            "StrictHostKeyChecking=yes",
            "BatchMode=yes",
            "ControlPath=none",
        ] {
            assert!(args.contains(&expected));
        }
        assert_eq!(
            &args[args.len() - 7..],
            ["-l", "alice", "-p", "2200", "-s", "office", "sftp"]
        );
    }
    for invalid in [
        "bob@host:2200",
        "alice@host:2222",
        "alice@host:+2200",
        "alice@host:0",
        "alice@host:65536",
        "alice@host:2200:2200",
        "alice@host",
        "alice@host%h:2200",
        "alice@host\nother:2200",
        "alice@[host]:2200",
        "alice@fe80::1%%lo:2200",
        "alice@fe80::1%:2200",
        "alice@::1",
        "@host:2200",
        "alice@host@office:2200",
        "alice@-v:2200",
        "alice@host name:2200",
    ] {
        assert!(
            ssh::pinned_sftp_command(&device, invalid).is_err(),
            "{invalid}"
        );
    }
    let stop = AtomicBool::new(true);
    let error = Sftp::connect_pinned(&device, "alice@host:2200", Some(&stop))
        .err()
        .unwrap();
    assert!(error.to_string().contains("已取消"));
    Ok(())
}

/// Evaluate the generated command with OpenSSH itself, without opening a
/// network connection or reading the current user's configuration or keys.
#[cfg(unix)]
#[test]
fn pinned_endpoint_survives_alias_change_and_keeps_jump_host_and_identity() -> Result<()> {
    if !std::path::Path::new("/usr/bin/ssh").is_file() {
        return Ok(());
    }
    let root = Sandbox::new()?;
    let config = root.0.join("test config");
    let device = json!({"host":"office", "user":"", "port":0});
    for (configured, expected) in [
        ("[2001:db8::9]", "2001:db8::9"),
        // OpenSSH normalizes the zone using the local interface name.
        #[cfg(target_os = "macos")]
        ("fe80::1%%lo0", "fe80::1%lo0"),
        #[cfg(not(target_os = "macos"))]
        ("fe80::1%%lo", "fe80::1%lo"),
        ("192.0.2.10", "192.0.2.10"),
    ] {
        fs::write(
            &config,
            format!("Host office\n HostName {configured}\n User alice\n Port 2201\n"),
        )?;
        let endpoint = resolve_with_config(&device, Some(&config))?;
        assert_eq!(endpoint, format!("alice@{expected}:2201"));
        fs::write(
            &config,
            "Host office\n HostName 192.0.2.20\n User bob\n Port 2222\n IdentityFile fixture-key\n ProxyJump fixture-jump\n",
        )?;
        assert_ne!(endpoint, resolve_with_config(&device, Some(&config))?);
        let pinned = ssh::pinned_sftp_command(&device, &endpoint)?;
        let evaluated = Command::new("/usr/bin/ssh")
            .args(["-G", "-F"])
            .arg(&config)
            .args(pinned.get_args())
            .output()?;
        assert!(
            evaluated.status.success(),
            "{}",
            String::from_utf8_lossy(&evaluated.stderr)
        );
        let output = String::from_utf8(evaluated.stdout)?;
        for field in [
            format!("hostname {expected}").as_str(),
            "user alice",
            "port 2201",
            "identityfile fixture-key",
            "proxyjump fixture-jump",
        ] {
            assert!(output.lines().any(|line| line == field), "missing {field}");
        }
    }
    Ok(())
}

#[test]
fn canonical_remote_paths() -> Result<()> {
    assert_eq!(folder_path("~/LANHub", "/home/user")?, "/home/user/LANHub");
    assert_eq!(
        folder_path(r"C:\Users\测试\LANHub", "/D:/Work")?,
        "/C:/Users/测试/LANHub"
    );
    assert_eq!(
        folder_path("D:/New folder", "/C:/Users/user")?,
        "/D:/New folder"
    );
    for bad in [
        "../x",
        "~/a/../b",
        "/a/../b",
        r"C:\..\x",
        "/unsafe\nfolder",
        "~another",
    ] {
        assert!(folder_path(bad, "/C:/Users/test").is_err());
    }
    Ok(())
}

/// Use a real local SFTP process, without SSH login or any user profile.
#[test]
#[cfg(unix)]
fn binary_io_and_safe_publication() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    if !std::path::Path::new(LOCAL_SERVER).is_file() {
        return Ok(());
    }
    let root = Sandbox::new()?;
    let work = root.0.to_str().unwrap();
    let parent = format!("{work}/目录/接收");
    let mut s = Sftp::local()?;
    let check = s.inspect_folder(&parent)?;
    assert_eq!(check["volumePath"], work);
    assert_eq!(check["exists"], false);
    assert!(check["volume"]["total"].as_u64().unwrap() > 0);
    assert!(!root.0.join("目录").exists());
    assert!(s.require_dir(&parent).is_err());
    s.mkdirs(&parent)?;
    s.require_dir(&parent)?;
    let alias = format!("{work}/alias");
    symlink(&parent, &alias)?;
    assert!(s.inspect_folder(&alias).is_err());
    assert_eq!(s.inspect_folder(&parent)?["exists"], true);
    assert!(s.require_dir(&alias).is_err());
    assert!(s.mkdirs(&format!("{alias}/unsafe")).is_err());
    assert_eq!(fs::metadata(&parent)?.permissions().mode() & 0o777, 0o700);
    let path = format!("{parent}/示例 文件.txt");
    assert!(s.lstat(&path)?.is_none());
    let file = s.open_new(&path)?;
    let bytes: Vec<_> = (0..MAX_IO - 111).map(|n| (n % 251) as u8).collect();
    s.write(&file, 0, &bytes)?;
    s.close(&file)?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    assert!(s.open_new(&path).is_err());
    let file = s.open_write(&path)?;
    s.write(&file, bytes.len() as u64, b"extra")?;
    s.close(&file)?;
    let file = s.open_read(&path)?;
    assert_eq!(s.read(&file, 0, bytes.len())?, bytes);
    assert_eq!(s.read(&file, bytes.len() as u64, CHUNK * 2)?, b"extra");
    assert!(s.read(&file, bytes.len() as u64 + 5, 1)?.is_empty());
    s.close(&file)?;
    let listed = s.list(&parent, &|| false)?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "示例 文件.txt");
    assert_eq!(listed[0].attrs.size, bytes.len() as u64 + 5);
    let output = format!("{parent}/dest");
    fs::write(&output, b"existing")?;
    assert!(s.rename(&path, &output).is_err());
    assert_eq!(fs::read(&output)?, b"existing");
    s.replace(&path, &output)?;
    assert!(s.lstat(&path)?.is_none());
    s.remove(&output)?;
    s.rmdir(&parent)?;
    Ok(())
}

#[test]
#[cfg(target_os = "linux")]
fn browse_skips_unrepresentable_names_and_closes_cancelled_directory() -> Result<()> {
    use std::{cell::Cell, ffi::OsStr, os::unix::ffi::OsStrExt};
    if !std::path::Path::new(LOCAL_SERVER).is_file() {
        return Ok(());
    }
    let root = Sandbox::new()?;
    let path = root.0.to_str().unwrap();
    fs::write(root.0.join("valid"), b"ok")?;
    fs::write(root.0.join(r"draft\notes"), b"skip")?;
    fs::write(root.0.join(OsStr::from_bytes(b"bad-\xff")), b"skip")?;
    let mut session = Sftp::local()?;
    assert!(session.list(path, &|| false).is_err());
    let checks = Cell::new(0);
    let result = session.list_visible(path, &|| {
        checks.set(checks.get() + 1);
        checks.get() >= 3
    });
    assert_eq!(result.err().unwrap().to_string(), "已取消");
    let listed = session.list_visible(path, &|| false)?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "valid");
    Ok(())
}

#[test]
#[cfg(unix)]
fn stalled_browser_handshake_is_cancellable() {
    use std::{sync::atomic::Ordering, thread, time::Duration};
    let cancelled = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(50));
            cancelled.store(true, Ordering::Relaxed);
        });
        // A local silent child keeps the pipes open without involving SSH.
        let result = Sftp::start(Command::new("/bin/sleep").arg("5"), Some(&cancelled));
        assert_eq!(result.err().unwrap().to_string(), "已取消");
    });
}
