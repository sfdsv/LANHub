use super::*;

fn request(alias: &str) -> Value {
    json!({"alias":alias,"host":"192.0.2.8","user":"alice","port":2222,"edit":false})
}

#[test]
fn tokens_and_path_traversal_are_rejected() {
    for alias in [
        "",
        ".",
        "..",
        "con",
        "LPT1.pub",
        "bad.",
        "-F",
        "a\\b",
        "a/b",
        "foo*",
        "abc\nProxyCommand false",
        "bad%h",
        "a:b",
    ] {
        assert!(Entry::new(&request(alias)).is_err(), "{alias}");
    }
    for (key, bad) in [
        ("host", json!("bad%h")),
        ("host", json!("-o")),
        ("host", json!("host\nUser attacker")),
        ("user", json!("ab # bad")),
        ("user", json!("")),
        ("port", json!(0)),
        ("port", json!(65536)),
        ("port", json!(true)),
    ] {
        let mut req = request("test");
        req[key] = bad;
        assert!(Entry::new(&req).is_err());
    }
}

#[test]
fn manual_bytes_are_lossless_and_changed_suffix_is_read_only() -> Result<()> {
    for input in [
        b"".as_slice(),
        b"# obsolete \xef\xff\r\nHost x\r\n  User example",
        b"\xef\xbb\xbf# existing\r\nHost y\r\n",
        b"# test\nHost z",
        b"# final\n",
    ] {
        let mut document = Document::parse(input)?;
        document.entries.push(Entry::new(&request("test"))?);
        let bytes = document.render();
        assert!(bytes.starts_with(input));
        let mut reread = Document::parse(&bytes)?;
        assert_eq!(reread.original, input);
        reread.entries.clear();
        assert_eq!(reread.render(), input);
        let mut changed = bytes.clone();
        let at = changed.windows(5).position(|w| w == b"alice").unwrap();
        changed[at] = b'x';
        assert!(Document::parse(&changed).is_err());
        let mut appended = bytes;
        appended.extend(b"Host custom\n");
        assert!(Document::parse(&appended).is_err());
    }
    Ok(())
}

#[cfg(unix)]
struct Profile(std::path::PathBuf);
#[cfg(unix)]
impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A subprocess gets an isolated HOME and CWD. OpenSSH normally uses getpwuid
/// even if HOME is overridden, so every resolution explicitly selects a fixture.
#[cfg(unix)]
#[test]
fn isolated_crud() -> Result<()> {
    use std::{
        env, fs,
        os::unix::fs::{PermissionsExt, symlink},
        process::Command,
    };
    if !Path::new("/usr/bin/ssh").is_file() {
        return Ok(());
    }
    if env::var_os("LANHUB_SSH_CONFIG_TEST").is_none() {
        let home = (if cfg!(target_os = "macos") {
            env::temp_dir().canonicalize().unwrap()
        } else {
            env::temp_dir()
        })
        .join(format!("lanhub-ssh-{}", config::random_id()?));
        fs::create_dir(&home)?;
        let home = Profile(home);
        let shim = home.0.join("ssh");
        fs::write(
            &shim,
            r#"#!/bin/sh
for arg in "$@"; do
    if [ "$arg" = -F ]; then exec /usr/bin/ssh "$@"; fi
done
exec /usr/bin/ssh -F "$HOME/.ssh/config" "$@"
"#,
        )?;
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o700))?;
        let status = Command::new(env::current_exe()?)
            .args(["--exact", "ssh_config::tests::isolated_crud", "--nocapture"])
            .env_clear()
            .env("LANHUB_SSH_CONFIG_TEST", "1")
            .env("PATH", &home.0)
            .env("HOME", &home.0)
            .current_dir(&home.0)
            .status()?;
        ensure!(
            status.success() && home.0.join("passed").is_file(),
            "隔离测试失败"
        );
        return Ok(());
    }
    let home = config::home()?;
    ensure!(
        home == env::current_dir()?
            && home
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("lanhub-ssh-")
    );
    let config = home.join(".ssh/config");
    save(&request("first"))?;
    assert_eq!(fs::metadata(&config)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(home.join(".ssh"))?.permissions().mode() & 0o777,
        0o700
    );
    let mut mixed = request("Mixed");
    mixed["host"] = json!("Lab.Example.TEST");
    mixed["user"] = json!("Alice");
    save(&mixed)?;
    assert_eq!(managed("Mixed")?["host"], "lab.example.test");
    assert_eq!(managed("Mixed")?["user"], "Alice");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o400))?;
    assert!(remove("first").is_err());
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    remove("first")?;
    assert!(managed("Mixed").is_ok());
    remove("Mixed")?;
    // Legacy 0664 is accepted behind an owned private directory only.
    let ssh = home.join(".ssh");
    let set_mode = |path: &Path, bits| fs::set_permissions(path, fs::Permissions::from_mode(bits));
    set_mode(&config, 0o666)?;
    assert!(save(&request("legacy")).is_err());
    set_mode(&config, 0o664)?;
    set_mode(&ssh, 0o750)?;
    assert!(save(&request("legacy")).is_err());
    set_mode(&ssh, 0o700)?;
    let link = home.join("second-link");
    fs::hard_link(&config, &link)?;
    assert!(save(&request("legacy")).is_err());
    fs::remove_file(link)?;
    assert_eq!(fs::metadata(&config)?.permissions().mode() & 0o777, 0o664);
    save(&request("legacy"))?;
    assert_eq!(fs::metadata(&config)?.permissions().mode() & 0o777, 0o600);
    remove("legacy")?;
    let inc = home.join("hosts");
    fs::write(&inc, "Host included\n HostName 192.0.2.11\n")?;
    let original = format!(
        "# 用户备注\r\nInclude \"{}\"\r\nHost original\r\n HostName lab\r\nMatch final all\r\nHost blocked*\r\n HostName 192.0.2.99",
        inc.display()
    );
    fs::write(&config, &original)?;
    let existing = || sftp::resolve(&json!({"host":"original"}));
    let before = existing()?;
    for alias in ["original", "INCLUDED", "blocked1"] {
        assert!(save(&request(alias)).is_err(), "{alias}");
        assert_eq!(fs::read_to_string(&config)?, original);
    }
    save(&request("lab"))?;
    assert_eq!(existing()?, before);
    assert_eq!(managed("lab")?["host"], "192.0.2.8");
    let rows = list()?;
    assert!(rows.as_array().unwrap().contains(&readonly("included")));
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|v| v["alias"] == "lab" && v["managed"] == true)
    );
    let out = Command::new("ssh").args(["-G", "lab"]).output()?;
    let fields = String::from_utf8(out.stdout)?;
    assert!(fields.contains("identityfile ~/.ssh/lanhub/lab/id_ed25519\n"));
    assert!(fields.contains("identityfile ~/.ssh/id_ed25519\n"));
    let mut edit = request("lab");
    edit["edit"] = json!(true);
    edit["host"] = json!("192.0.2.9");
    save(&edit)?;
    assert_eq!(managed("lab")?["host"], "192.0.2.9");
    let snapshot = fs::read(&config)?;
    fs::write("devices.json",json!({"devices":[{"host":"LAB","send":true,"id":"a".repeat(32),"name":"demo","cert":""}],"active":"","enabled":false}).to_string())?;
    edit["port"] = json!(22);
    assert!(save(&edit).is_err());
    assert!(remove("lab").is_err());
    assert_eq!(fs::read(&config)?, snapshot);
    let mut paused = config::load()?;
    paused["devices"][0]["send"] = false.into();
    config::save(&paused)?;
    assert!(save(&edit).is_err());
    assert!(remove("lab").is_err());
    fs::remove_file("devices.json")?;
    fs::write(&inc, "Host lab\n")?;
    assert!(managed("lab").is_err());
    assert!(remove("lab").is_err());
    fs::write(&inc, "Host included\n")?;
    let key = home.join(".ssh/lanhub/lab/id_ed25519");
    fs::create_dir_all(key.parent().unwrap())?;
    set_mode(&ssh.join("lanhub"), 0o700)?;
    set_mode(key.parent().unwrap(), 0o700)?;
    fs::write(&key, "placeholder")?;
    fs::set_permissions(&key, fs::Permissions::from_mode(0o644))?;
    assert!(managed("lab").is_err());
    assert!(save(&edit).is_err());
    set_mode(&key, 0o600)?;
    assert!(managed("lab").is_err());
    let marker = key.with_file_name("target.json");
    fs::write(
        &marker,
        json!({"host":"192.0.2.9","user":"alice","port":2222}).to_string(),
    )?;
    managed("lab")?;
    assert!(save(&edit).is_err());
    fs::remove_file(marker)?;
    fs::remove_file(&key)?;
    remove("lab")?;
    assert_eq!(fs::read_to_string(&config)?, original);
    let error = storage::publish(&config, Some(original.as_bytes()), b"candidate", |_| {
        fs::write(&config, "# concurrent edit\n")?;
        Ok(())
    });
    assert!(error.is_err());
    assert_eq!(fs::read_to_string(&config)?, "# concurrent edit\n");
    fs::remove_file(&config)?;
    symlink(&inc, &config)?;
    assert!(save(&request("lab")).is_err());
    assert_eq!(fs::read_to_string(&inc)?, "Host included\n");
    fs::write("passed", "ok")?;
    Ok(())
}
