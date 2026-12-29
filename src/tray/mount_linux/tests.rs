use super::*;
use std::os::unix::fs::symlink;

const TAG: &str = "0123456789abcdef0123456789abcdef";
const ROOT: &str = "10 1 8:1 / / rw,relatime shared:1 - ext4 /dev/test rw\n";

fn fake_mount(tag: &str) -> String {
    format!(
        r"102 10 0:91 / /home/test/接收\040目录 rw,nosuid,nodev,relatime shared:42 - fuse.sshfs {PREFIX}{tag} rw,user_id={},group_id=1000",
        uid()
    )
}

#[test]
fn ownership_is_bound_to_kernel_identity() -> Result<()> {
    let target = "/home/test/接收 目录";
    let tag = table::label(TAG, "test:~", target);
    let text = fake_mount(&tag);
    let table = Table::parse(&text, "boot")?;
    let m = table.unique(target).unwrap();
    assert_eq!(m.marker(), Some(tag.as_str()));
    let record = m.record("boot", "test:~", TAG);
    assert_eq!(table.owned(m, &record), Some("test:~"));
    let mut enriched = record.clone();
    enriched["endpointDigest"] = serde_json::json!("a".repeat(64));
    assert_eq!(table.owned(m, &enriched), Some("test:~"));
    enriched["mountId"] = serde_json::json!(-1);
    assert!(table.owned(m, &enriched).is_none());
    assert!(table.owned(m, &m.record("boot", "other:~", TAG)).is_none());
    for changed in [
        text.replace("102 ", "103 "),
        text.replace("0:91", "0:92"),
        text.replace(&tag, &"b".repeat(32)),
        text.replace("rw,user_id", "rw,allow_other,user_id"),
        text.replace("user_id=", "old_user_id="),
        text.replace(" / /home", " /subdir /home"),
        text.replace("fuse.sshfs", "ext4"),
        format!("{text}\n{text}"),
    ] {
        let other = Table::parse(&changed, "boot")?;
        assert!(other.owned(&other.mounts[0], &record).is_none());
    }
    let later = Table::parse(&text, "other-boot")?;
    assert!(later.owned(&later.mounts[0], &record).is_none());
    let foreign = Table::parse(
        r"33 10 0:2 / /test rw - fuse.sshfs remote:/a\040b\134040 rw,user_id=123",
        "boot",
    )?;
    assert!(foreign.mounts[0].sshfs);
    assert_eq!(foreign.mounts[0].source, r"remote:/a b\040");
    assert!(foreign.mounts[0].marker().is_none());
    assert!(foreign.ensure_free(Path::new("/test")).is_err());
    assert!(foreign.ensure_free(Path::new("/test/child")).is_err());
    assert!(Table::parse("invalid", "boot").is_err());
    Ok(())
}

#[test]
fn fixed_options_and_data_arguments() {
    for bad in [
        "-o",
        "other@host",
        "x:y",
        "..",
        "x/y",
        "x,allow_other",
        "$(id)",
    ] {
        assert!(validate(bad, "~").is_err());
    }
    for bad in [
        "/tmp,allow_other",
        "/tmp\nx",
        "/tmp/../foo",
        "./foo",
        "~/sub",
        "",
    ] {
        assert!(validate("test", bad).is_err());
    }
    let remote = "/C:/测试 $HOME ' ok";
    assert!(validate("test", remote).is_ok());
    let cmd = launch("test", remote, "/empty target", &format!("{PREFIX}{TAG}"));
    let args = cmd
        .get_args()
        .map(|s| s.to_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        &args[args.len() - 2..],
        ["test:/C:/测试 $HOME ' ok", "/empty target"]
    );
    for option in [
        "--user",
        "--collect",
        "--expand-environment=no",
        "StrictHostKeyChecking=yes",
        "BatchMode=yes",
        "umask=0077",
        "ControlPath=none",
    ] {
        assert!(args.iter().flat_map(|s| s.split(',')).any(|s| s == option));
    }
    assert!(
        !args
            .iter()
            .any(|s| s.contains("allow_other") || s.contains("allow_root"))
    );
}

#[test]
fn private_empty_directories_only() -> Result<()> {
    let home = env::temp_dir().join(format!("lanhub-mount-{}", config::random_id()?));
    fs::create_dir(&home)?;
    let result = (|| -> Result<()> {
        let table = Table::parse(ROOT, "boot")?;
        let default = prepare(&home, "host", "", &table)?;
        assert_eq!(default, home.join("LANHub-Mounts/host"));
        assert_eq!(default.metadata()?.mode() & 0o777, 0o700);
        fs::write(default.join(".hidden"), "keep")?;
        assert!(prepare(&home, "host", "", &table).is_err());
        assert_eq!(fs::read_to_string(default.join(".hidden"))?, "keep");
        symlink(home.join("LANHub-Mounts"), home.join("link"))?;
        let real = prepare(&home, "other", "", &table)?;
        for path in [
            home.join("link/other"),
            home.join("absent"),
            home.join("foo/../other"),
        ] {
            assert!(prepare(&home, "custom", path.to_str().unwrap(), &table).is_err());
        }
        assert_eq!(
            prepare(&home, "custom", real.to_str().unwrap(), &table)?,
            real
        );
        Ok(())
    })();
    fs::remove_dir_all(home)?;
    result
}
