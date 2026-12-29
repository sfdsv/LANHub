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
        identity: [0; 4],
    });
    assert_eq!(
        stage_token("Office-118", &tree, "/C:/Users/it/下 载", &|| false)?,
        "4b66dd3abd7c3a687044ace7ca6690bd"
    );
    assert_eq!(
        partial_name(Path::new(r"C:\测试 Files\☔😀\.abc.txt"), ".abc (1).txt")?,
        ".lanclip-b8508dd45275cab6e84b9e43.part"
    );
    assert_eq!(suffixed(".hidden", 1, false), ".hidden (1)");
    assert_eq!(suffixed("dir.test", 1, true), "dir.test (1)");
    assert_eq!(suffixed("a.b.c", 9, false), "a.b (9).c");
    assert!(stage_token("host", &tree, "/dir", &|| true).is_err());
    Ok(())
}

#[test]
fn cancelled_before_connect() {
    let err = upload(
        &json!({}),
        &["x".into()],
        &mut |_, _, _| unreachable!(),
        &|| true,
        None,
    )
    .unwrap_err();
    assert_eq!(
        err.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::Interrupted
    );
}

#[cfg(target_os = "linux")]
pub(crate) mod local {
    use super::*;
    use std::{cell::Cell, os::unix::fs::symlink};

    pub(crate) struct Fixture(pub(crate) PathBuf);

    impl Fixture {
        pub(crate) fn new() -> Result<Self> {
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
        ) -> Result<Delivery> {
            self.send_checked(paths, report, cancelled, None)
        }

        pub(crate) fn send_checked(
            &self,
            paths: &[&str],
            report: &mut dyn FnMut(u64, u64, &str),
            cancelled: &dyn Fn() -> bool,
            journal: Option<&dyn Checkpoint>,
        ) -> Result<Delivery> {
            let mut budget = ScanBudget::default();
            let trees = paths
                .iter()
                .map(|p| scan(&self.0.join(p), cancelled, &mut budget))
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
                    journal,
                    stamps: selection_stamps(&trees, cancelled)?,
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
    fn scan_budget_covers_pending_children_and_multiple_roots() -> Result<()> {
        let f = Fixture::new()?;
        let first = f.0.join("one");
        fs::write(&first, b"x")?;
        let mut budget = ScanBudget {
            nodes: MAX_NODES - 1,
            bytes: 0,
        };
        scan(&first, &|| false, &mut budget)?;
        assert!(scan(&first, &|| false, &mut budget).is_err());
        budget.nodes = MAX_NODES - 1;
        let mut visited = 0;
        let error = visit(&f.0, &|| false, &mut budget, |_| {
            visited += 1;
            Ok(())
        })
        .unwrap_err();
        assert!(error.to_string().contains("分批发送"));
        assert_eq!(visited, 0);
        let mut bytes = ScanBudget {
            nodes: 0,
            bytes: MAX_PATH_BYTES - 1,
        };
        assert!(scan(&first, &|| false, &mut bytes).is_err());
        Ok(())
    }

    #[test]
    fn cancellation_during_publication_barrier_sends_no_rename() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        struct AtBarrier(Cell<bool>, Cell<bool>);
        impl Checkpoint for AtBarrier {
            fn ready(&self, _: &[u8; 32]) -> Result<String> {
                unreachable!()
            }
            fn invalid_source(&self) {
                unreachable!()
            }
            fn publishing(&self, _: &str) -> Result<()> {
                self.0.set(true);
                Ok(())
            }
            fn rejected(&self) -> Result<()> {
                self.1.set(true);
                Ok(())
            }
            fn published(&self, _: Option<(&Path, &[u8; 32])>) -> Result<()> {
                unreachable!()
            }
        }
        let f = Fixture::new()?;
        fs::write(f.0.join("first"), b"hello")?;
        let barrier = AtBarrier(Cell::new(false), Cell::new(false));
        assert!(
            f.send_checked(
                &["first"],
                &mut |_, _, _| {},
                &|| barrier.0.get(),
                Some(&barrier)
            )
            .is_err()
        );
        assert!(barrier.1.get());
        assert!(!f.0.join("inbox/first").exists());
        assert_eq!(only_entry(&f.0.join("inbox"))?.extension().unwrap(), "part");
        Ok(())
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
        let Delivery {
            paths: targets,
            warning,
            ..
        } = f.send(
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
        let again = f.send(&paths, &mut |_, _, _| {}, &|| false)?.paths;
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
        let Delivery {
            paths: targets,
            warning,
            ..
        } = retry()?;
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
        let Delivery {
            paths: targets,
            warning,
            ..
        } = send()?;
        assert_eq!(fs::read(&targets[0])?, bytes);
        assert!(!warning.is_empty());
        assert!(!f.0.join("receipts").exists());
        let again = send()?.paths;
        assert!(again[0].ends_with("/hello (1).txt"));
        fs::write(&part, b"retained")?;
        fs::remove_file(&file)?;
        symlink(&part, &file)?;
        assert!(send().is_err());
        Ok(())
    }

    #[test]
    fn interrupted_batch_receipts_and_verified_resume_skip_published_prefix() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let f = Fixture::new()?;
        let inbox = f.0.join("inbox");
        let receipts = f.0.join("receipts");
        fs::create_dir(&receipts)?;
        let names = ["first.txt", "second.bin", "folder"];
        fs::write(f.0.join(names[0]), b"first")?;
        let bytes = vec![0x74; CHUNK + 29];
        fs::write(f.0.join(names[1]), &bytes)?;
        fs::create_dir(f.0.join(names[2]))?;
        let stop = Cell::new(false);
        let first = f.send(&names, &mut |n, _, _| stop.set(n > 5), &|| stop.get())?;
        assert!(first.incomplete);
        assert!(first.warning.contains("部分送达 1/3"));
        assert_eq!(first.paths, [inbox.join(names[0]).to_str().unwrap()]);
        assert!(!inbox.join(names[1]).exists());
        let first_receipt = only_entry(&receipts)?;
        assert_eq!(
            crate::records::incoming(&first_receipt).unwrap()["paths"],
            json!(first.paths)
        );
        let mut offset = 0;
        let rest = f.send(
            &names[first.paths.len()..],
            &mut |n, _, msg| {
                if msg.starts_with("续传 · ") {
                    offset = n;
                }
            },
            &|| false,
        )?;
        assert_eq!(offset, CHUNK as u64);
        assert!(!rest.incomplete);
        assert!(rest.warning.is_empty());
        assert_eq!(fs::read(inbox.join(names[1]))?, bytes);
        assert!(inbox.join(names[2]).is_dir());
        assert_eq!(inbox.read_dir()?.count(), 3);
        assert_eq!(receipts.read_dir()?.count(), 2);
        let last = receipts
            .read_dir()?
            .flatten()
            .map(|e| e.path())
            .find(|p| p != &first_receipt)
            .unwrap();
        assert_eq!(
            crate::records::incoming(&last).unwrap()["paths"],
            json!(rest.paths)
        );
        Ok(())
    }

    #[test]
    fn lost_second_source_retains_first_even_if_receipts_unavailable() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let f = Fixture::new()?;
        let second = f.0.join("second");
        fs::write(f.0.join("first"), b"one")?;
        fs::write(&second, b"two")?;
        let result = f.send(
            &["first", "second"],
            &mut |n, _, _| {
                if n == 3 {
                    fs::remove_file(&second).unwrap();
                }
            },
            &|| false,
        )?;
        assert!(result.incomplete);
        assert_eq!(result.paths.len(), 1);
        assert_eq!(fs::read(&result.paths[0])?, b"one");
        assert!(result.warning.contains("仅重发未完成"));
        assert!(result.warning.contains("无法读取本地文件"));
        assert!(result.warning.contains("收件记录"));
        Ok(())
    }

    #[test]
    fn split_large_receipts_are_readable_and_cover_every_path_once() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let f = Fixture::new()?;
        let paths = (0..2500)
            .map(|i| format!("/files/{}-{i:04}.txt", "中文\"".repeat(7)))
            .collect::<Vec<_>>();
        receipts(&mut Sftp::local()?, f.0.to_str().unwrap(), "test", &paths)?;
        let mut loaded = Vec::new();
        for entry in f.0.read_dir()? {
            let entry = entry?;
            assert!(entry.metadata()?.len() <= RECEIPT_BYTES);
            let row = crate::records::incoming(&entry.path()).unwrap();
            loaded.extend(serde_json::from_value::<Vec<String>>(row["paths"].clone())?);
        }
        assert!(f.0.read_dir()?.count() > 1);
        loaded.sort();
        assert_eq!(loaded, paths);
        Ok(())
    }
}
