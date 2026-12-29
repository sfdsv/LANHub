//! Regression vectors from the Python implementation and disposable SFTP sessions.
use super::*;

#[test]
fn legacy_names() -> Result<()> {
    let root = PathBuf::from(r"C:\测试 Files\☔😀");
    let tree = [
        ("☔😀", true, 0, 0),
        ("☔😀/.abc.txt", false, 123456, 1700000000123456700),
        ("☔😀/其他😀.xlsx", false, 789, 1700000042424242400),
    ]
    .map(|(label, dir, size, mtime_ns)| Node {
        path: root.clone(),
        relative: label.into(),
        dir,
        size,
        mtime_ns,
    });
    assert_eq!(
        stage_token("Office-118", &tree, "/C:/Users/it/下 载")?,
        "4b66dd3abd7c3a687044ace7ca6690bd"
    );
    assert_eq!(
        partial_name(Path::new(r"C:\测试 Files\☔😀\.abc.txt"), ".abc (1).txt")?,
        ".lanclip-b8508dd45275cab6e84b9e43.part"
    );
    assert_eq!(suffixed(".hidden", 1, false), ".hidden (1)");
    assert_eq!(suffixed("dir.test", 1, true), "dir.test (1)");
    assert_eq!(suffixed("a.b.c", 9, false), "a.b (9).c");
    Ok(())
}

#[test]
fn cancelled_before_connect() {
    let err = upload(
        &json!({}),
        &["x".into()],
        &mut |_, _, _| unreachable!(),
        &|| true,
    )
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
}

#[cfg(target_os = "linux")]
mod local {
    use super::*;
    use std::{cell::Cell, os::unix::fs::symlink};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Result<Self> {
            let mut id = [0; 16];
            getrandom::getrandom(&mut id).unwrap();
            let path =
                env::temp_dir().join(format!("lanhub-upload-{:032x}", u128::from_be_bytes(id)));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }

        fn send(
            &self,
            paths: &[&str],
            report: &mut dyn FnMut(u64, u64, &str),
            cancelled: &dyn Fn() -> bool,
        ) -> Result<(Vec<String>, String)> {
            let trees = paths
                .iter()
                .map(|p| scan(&self.0.join(p), cancelled))
                .collect::<Result<Vec<_>>>()?;
            let total = trees.iter().flatten().map(|n| n.size).sum();
            let device =
                json!({"folder":self.0.join("inbox"),"receipt_dir":self.0.join("receipts")});
            deliver(
                &mut Sftp::local()?,
                &device,
                &trees,
                "fixture",
                &self.0.join("locks"),
                &mut Progress {
                    done: 0,
                    total,
                    report,
                    cancelled,
                },
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn only_entry(dir: &Path) -> Result<PathBuf> {
        let mut iter = dir.read_dir()?;
        let item = iter.next().context("no entry")??;
        assert!(iter.next().is_none());
        Ok(item.path())
    }

    #[test]
    fn resume_directory_and_notify_once() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let f = Fixture::new()?;
        let folder = f.0.join("目录 续传");
        let receipts = f.0.join("receipts");
        fs::create_dir(&receipts)?;
        fs::create_dir_all(folder.join("b/empty"))?;
        fs::write(folder.join("a.txt"), b"first")?;
        let bytes = vec![0x73; CHUNK * 4 + 7];
        fs::write(folder.join("b/大 文件.bin"), &bytes)?;
        let stop = Cell::new(false);
        let paths = ["目录 续传"];
        let err = f
            .send(&paths, &mut |n, _, _| stop.set(n > 5), &|| stop.get())
            .unwrap_err();
        assert!(err.is::<io::Error>());
        assert!(receipts.read_dir()?.next().is_none());
        let stage = only_entry(&f.0.join("inbox"))?;
        assert_eq!(fs::read(stage.join("a.txt"))?, b"first");
        let part = stage
            .join("b")
            .join(partial_name(&folder.join("b/大 文件.bin"), "大 文件.bin")?);
        assert_eq!(part.metadata()?.len(), CHUNK as u64);
        let mut resumed = 0;
        let (targets, warning) = f.send(
            &paths,
            &mut |n, _, msg| {
                if msg.starts_with("续传") {
                    resumed = n;
                }
            },
            &|| false,
        )?;
        assert_eq!(resumed, 5 + CHUNK as u64);
        assert_eq!(warning, "");
        let target = Path::new(&targets[0]);
        assert!(target.join("b/empty").is_dir());
        assert_eq!(fs::read(target.join("b/大 文件.bin"))?, bytes);
        let entry = only_entry(&receipts)?;
        assert_eq!(entry.extension().unwrap(), "json");
        let record: Value = serde_json::from_slice(&fs::read(entry)?)?;
        assert_eq!(record, json!({"v":1,"sender":"fixture","paths":targets}));
        let (again, _) = f.send(&paths, &mut |_, _, _| {}, &|| false)?;
        assert_eq!(again[0], format!("{} (1)", targets[0]));
        Ok(())
    }

    #[test]
    fn changed_staging_is_not_published() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let f = Fixture::new()?;
        let src = f.0.join("folder");
        fs::create_dir(&src)?;
        fs::write(src.join("a"), b"original")?;
        let stop = Cell::new(false);
        let paths = ["folder"];
        f.send(
            &paths,
            &mut |_, _, name| stop.set(name.starts_with("校验目录")),
            &|| stop.get(),
        )
        .unwrap_err();
        let stage = only_entry(&f.0.join("inbox"))?;
        fs::create_dir(stage.join("stray"))?;
        let retry = || f.send(&paths, &mut |_, _, _| {}, &|| false);
        assert!(retry().is_err());
        fs::remove_dir(stage.join("stray"))?;
        fs::write(stage.join("a"), b"modified")?;
        assert!(retry().is_err());
        assert_eq!(fs::read(stage.join("a"))?, b"modified");
        fs::remove_file(stage.join("a"))?;
        symlink(src.join("a"), stage.join("a"))?;
        assert!(retry().is_err());
        assert_eq!(only_entry(&f.0.join("inbox"))?, stage);
        fs::write(src.join("a"), b"new revision")?;
        let (targets, warning) = retry()?;
        assert_eq!(fs::read(Path::new(&targets[0]).join("a"))?, b"new revision");
        assert!(stage.join("a").is_symlink());
        assert!(warning.contains("送达"));
        Ok(())
    }

    #[test]
    fn file_prefix_collision_and_write_lock() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let f = Fixture::new()?;
        let file = f.0.join("hello.txt");
        let bytes = vec![0x33; CHUNK + 101];
        fs::write(&file, &bytes)?;
        fs::create_dir(f.0.join("inbox"))?;
        let temp = partial_name(&file, "hello.txt")?;
        let part = f.0.join("inbox").join(&temp);
        fs::write(&part, b"bad-prefix")?;
        let locked = lock(&f.0.join("locks"), &temp)?;
        let send = || {
            f.send(
                &["hello.txt"],
                &mut |_, _, msg| assert!(!msg.starts_with("续传")),
                &|| false,
            )
        };
        assert!(send().is_err());
        assert_eq!(fs::read(&part)?, b"bad-prefix");
        drop(locked);
        let (targets, warning) = send()?;
        assert_eq!(fs::read(&targets[0])?, bytes);
        assert!(!warning.is_empty());
        assert!(!f.0.join("receipts").exists());
        let (again, _) = send()?;
        assert!(again[0].ends_with("/hello (1).txt"));
        fs::write(&part, b"retained")?;
        fs::remove_file(&file)?;
        symlink(&part, &file)?;
        assert!(send().is_err());
        Ok(())
    }
}
