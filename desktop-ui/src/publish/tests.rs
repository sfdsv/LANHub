use super::*;
use std::env;

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Result<Self> {
        let mut tag = [0; 16];
        getrandom::getrandom(&mut tag).map_err(|_| anyhow::anyhow!("test entropy"))?;
        let root = env::temp_dir()
            .canonicalize()?
            .join(format!("lanhub-publish-{:032x}", u128::from_le_bytes(tag)));
        fs::create_dir(&root)?;
        let sandbox = Self(root);
        fs::create_dir(sandbox.local())?;
        fs::create_dir(sandbox.remote())?;
        Ok(sandbox)
    }

    fn local(&self) -> PathBuf {
        self.0.join("本地项目")
    }
    fn remote(&self) -> PathBuf {
        self.0.join("站点根")
    }

    #[cfg(unix)]
    fn compare(&self, site: &Site, flag: &AtomicBool) -> Result<Plan> {
        preview::walk(
            site,
            self.remote().to_str().unwrap(),
            &self.local(),
            flag,
            |_| {},
            preview::Connection::Ssh(Sftp::local()?),
            "test@localhost:22".into(),
        )
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture_site(protocol: &str) -> Site {
    Site {
        protocol: protocol.to_owned(),
        host: "127.0.0.1".to_owned(),
        port: 22,
        ..Site::default()
    }
}

#[test]
fn cancelled_invalid_and_parent_paths_never_start_a_connection() -> Result<()> {
    let temp = Sandbox::new()?;
    let flag = AtomicBool::new(true);
    for protocol in ["ftp", "ftps", "sftp"] {
        let site = fixture_site(protocol);
        assert!(preview(&site, "", "/", &temp.local(), &flag, |_| unreachable!()).is_err());
        for bad in ["..", "relative", "/dir/../file", "/a//b", "/x\n"] {
            assert!(
                preview(
                    &site,
                    "",
                    bad,
                    &temp.local(),
                    &AtomicBool::new(false),
                    |_| unreachable!()
                )
                .is_err()
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
mod local {
    use super::*;
    use std::os::unix::fs::symlink;

    fn index(plan: &Plan, name: &str) -> usize {
        plan.rows
            .iter()
            .position(|row| row.path == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    #[test]
    fn actual_sftp_recursive_diff_only_selected_new_files_commit() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let temp = Sandbox::new()?;
        let local = temp.local();
        let remote = temp.remote();
        let site = fixture_site("sftp");
        let flag = AtomicBool::new(false);
        for dir in [&local, &remote] {
            fs::create_dir(dir.join("shared"))?;
            fs::write(dir.join("shared/same"), b"same")?;
            fs::write(dir.join("empty-file"), b"")?;
        }
        let body = vec![42; 2 * BLOCK + 37];
        fs::create_dir_all(local.join("文 档/sub"))?;
        fs::write(local.join("文 档/sub/a #%.bin"), &body)?;
        fs::write(local.join("not-selected"), b"local")?;
        fs::write(local.join("shared/different"), b"xxxx")?;
        fs::write(remote.join("shared/different"), b"yyyy")?;
        fs::create_dir(remote.join("only-remote"))?;
        fs::write(remote.join("only-remote/keep"), b"keep")?;
        fs::create_dir(local.join("type-change"))?;
        fs::write(remote.join("type-change"), b"file")?;
        fs::create_dir(local.join("empty-dir"))?;
        symlink(&local, local.join("cycle"))?;
        symlink(&remote, remote.join("link"))?;
        let plan = temp.compare(&site, &flag)?;
        assert!(plan.writable);
        let parent = plan.remote.as_str();
        for (name, kind) in [
            ("shared/same", Kind::Same),
            ("empty-file", Kind::Same),
            ("shared/different", Kind::Conflict),
            ("only-remote/keep", Kind::RemoteOnly),
            ("type-change", Kind::Conflict),
            ("empty-dir", Kind::Skipped),
            ("cycle", Kind::Skipped),
            ("link", Kind::Skipped),
            ("文 档/sub/a #%.bin", Kind::New),
            ("not-selected", Kind::New),
        ] {
            assert_eq!(plan.rows[index(&plan, name)].kind, kind, "{name}");
        }
        let id = index(&plan, "文 档/sub/a #%.bin");
        let conflict = index(&plan, "shared/different");
        assert!(authorize(&site, parent, &plan, &[id, conflict]).is_err());
        assert!(authorize(&site, parent, &plan, &[id, id]).is_err());
        assert!(authorize(&site, "/", &plan, &[id]).is_err());
        let mut changed = site.clone();
        changed.port += 1;
        assert!(authorize(&changed, parent, &plan, &[id]).is_err());
        let mut tampered = plan.clone();
        tampered.rows[id].path = "../unexpected".into();
        assert!(authorize(&site, parent, &tampered, &[id]).is_err());
        assert!(!remote.join("文 档").exists());
        let mut last = Progress::default();
        let result = apply_with(
            &site,
            parent,
            &plan,
            &[id],
            &flag,
            |p| last = p,
            Sftp::local,
        )?;
        assert_eq!(
            (result.committed, result.skipped, result.cancelled),
            (1, 0, false),
            "{}",
            result.message
        );
        assert_eq!(last.bytes, body.len() as u64);
        assert!(!result.incomplete);
        assert_eq!(fs::read(remote.join("文 档/sub/a #%.bin"))?, body);
        assert!(!remote.join("not-selected").exists());
        assert!(!remote.join("empty-dir").exists());
        assert_eq!(fs::read(remote.join("only-remote/keep"))?, b"keep");
        assert_eq!(fs::read(remote.join("shared/different"))?, b"yyyy");
        let again = temp.compare(&site, &flag)?;
        assert_eq!(
            again.rows[index(&again, "文 档/sub/a #%.bin")].kind,
            Kind::Same
        );
        Ok(())
    }

    #[test]
    fn changed_source_late_collision_and_new_links_fail_closed() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let temp = Sandbox::new()?;
        let local = temp.local();
        let remote = temp.remote();
        let site = fixture_site("sftp");
        let flag = AtomicBool::new(false);
        for name in ["changed", "replaced", "collision"] {
            fs::write(local.join(name), b"orig")?;
        }
        fs::create_dir(local.join("nested"))?;
        fs::write(local.join("nested/a"), b"keep")?;
        let plan = temp.compare(&site, &flag)?;
        fs::write(local.join("changed"), b"modified")?;
        fs::remove_file(local.join("replaced"))?;
        symlink(local.join("changed"), local.join("replaced"))?;
        fs::write(remote.join("collision"), b"remote writer")?;
        let ids = ["changed", "replaced", "collision"].map(|s| index(&plan, s));
        let result = apply_with(&site, &plan.remote, &plan, &ids, &flag, |_| {}, Sftp::local)?;
        assert_eq!((result.skipped, result.committed), (3, 0));
        assert!(result.incomplete);
        assert_eq!(fs::read(remote.join("collision"))?, b"remote writer");
        assert_eq!(fs::read_dir(&remote)?.count(), 1);
        symlink(&remote, remote.join("nested"))?;
        let result = apply_with(
            &site,
            &plan.remote,
            &plan,
            &[index(&plan, "nested/a")],
            &flag,
            |_| {},
            Sftp::local,
        )?;
        assert_eq!(result.committed, 0);
        assert!(!remote.join("a").exists());
        Ok(())
    }

    #[test]
    fn vanished_ancestor_cannot_be_recreated_by_a_pending_plan() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let temp = Sandbox::new()?;
        let site = fixture_site("sftp");
        let flag = AtomicBool::new(false);
        let dir = temp.remote().join("existing");
        fs::create_dir(&dir)?;
        fs::create_dir_all(temp.local().join("existing/new"))?;
        fs::write(temp.local().join("existing/new/file"), b"data")?;
        let plan = temp.compare(&site, &flag)?;
        let selected = [index(&plan, "existing/new/file")];
        for removed in [dir, temp.remote()] {
            fs::remove_dir(&removed)?;
            let out = apply_with(
                &site,
                &plan.remote,
                &plan,
                &selected,
                &flag,
                |_| {},
                Sftp::local,
            )?;
            assert!(out.incomplete && !out.cancelled);
            assert_eq!(out.committed, 0);
            assert!(!removed.exists());
        }
        Ok(())
    }

    #[test]
    fn a_concurrent_destination_is_retained_at_commit_time() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let temp = Sandbox::new()?;
        let src = temp.local().join("source");
        let dst = temp.remote().join("destination");
        fs::write(&src, b"selected for upload")?;
        let result = file_io::upload_open(
            &mut Sftp::local()?,
            dst.to_str().unwrap(),
            &mut File::open(src)?,
            &AtomicBool::new(false),
            |_| {},
            |_, _, _| {
                fs::write(&dst, b"concurrent owner")?;
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&dst)?, b"concurrent owner");
        assert_eq!(fs::read_dir(temp.remote())?.count(), 1);
        Ok(())
    }

    #[test]
    fn cancellation_retains_confirmed_count_and_removes_only_own_stage() -> Result<()> {
        if !Path::new("/usr/lib/openssh/sftp-server").is_file() {
            return Ok(());
        }
        let temp = Sandbox::new()?;
        let local = temp.local();
        let remote = temp.remote();
        let site = fixture_site("sftp");
        let flag = AtomicBool::new(false);
        fs::write(local.join("one"), b"one")?;
        fs::write(local.join("two"), vec![3; BLOCK + 1])?;
        let plan = temp.compare(&site, &flag)?;
        let selected = [index(&plan, "one"), index(&plan, "two")];
        let result = apply_with(
            &site,
            &plan.remote,
            &plan,
            &selected,
            &flag,
            |p| {
                if p.committed == 1 {
                    flag.store(true, Relaxed);
                }
            },
            Sftp::local,
        )?;
        assert!(result.cancelled);
        assert!(result.incomplete);
        assert_eq!(result.committed, 1);
        assert_eq!(fs::read(remote.join("one"))?, b"one");
        assert!(!remote.join("two").exists());
        flag.store(false, Relaxed);
        let mut file = File::open(local.join("two"))?;
        assert!(
            file_io::upload_open(
                &mut Sftp::local()?,
                remote.join("two").to_str().unwrap(),
                &mut file,
                &flag,
                |_| flag.store(true, Relaxed),
                |_, _, _| unreachable!()
            )
            .is_err()
        );
        assert_eq!(fs::read_dir(&remote)?.count(), 1);
        Ok(())
    }
}

// Exercise the actual curl transport against a loopback-only FTP fixture. It
// accepts only browsing commands and can deliberately refuse explicit TLS.
#[cfg(target_os = "linux")]
mod loopback {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };

    fn serve(listener: TcpListener, tls: bool) -> Result<()> {
        for _ in 0..if tls { 1 } else { 2 } {
            let (mut socket, _) = listener.accept()?;
            socket.set_read_timeout(Some(Duration::from_secs(4)))?;
            let mut input = BufReader::new(socket.try_clone()?);
            let mut subdir = false;
            let mut passive = None;
            socket.write_all(b"220 Local test\r\n")?;
            loop {
                let mut line = String::new();
                if input.read_line(&mut line)? == 0 {
                    break;
                }
                let cmd = line.split_whitespace().next().unwrap_or("");
                ensure!(!tls || matches!(cmd, "AUTH" | "QUIT"), "TLS downgrade");
                let response = match cmd {
                    "AUTH" => "534 TLS unavailable".into(),
                    "USER" => "331 Password required".into(),
                    "PASS" => "230 OK".into(),
                    "PWD" => "257 \"/\"".into(),
                    "CWD" => {
                        ensure!(line.trim_end() == "CWD sub", "unexpected directory");
                        subdir = true;
                        "250 OK".into()
                    }
                    "TYPE" => "200 OK".into(),
                    "EPSV" => {
                        let data = TcpListener::bind("127.0.0.1:0")?;
                        let port = data.local_addr()?.port();
                        passive = Some(data);
                        format!("229 Extended passive mode (|||{port}|)")
                    }
                    "MLSD" => {
                        socket.write_all(b"150 Opening\r\n")?;
                        let (mut data, _) = passive.take().unwrap().accept()?;
                        if subdir {
                            data.write_all(
                                b"type=file;size=3; same-size\r\ntype=file;size=5; keep\r\n",
                            )?;
                        } else {
                            data.write_all(b"type=dir; sub\r\ntype=file;size=4; changed\r\n")?;
                        }
                        drop(data);
                        "226 Done".into()
                    }
                    "QUIT" => {
                        socket.write_all(b"221 Bye\r\n")?;
                        break;
                    }
                    _ => anyhow::bail!("unexpected FTP operation"),
                };
                write!(socket, "{response}\r\n")?;
            }
        }
        Ok(())
    }

    #[test]
    fn ftp_compares_names_and_sizes_only_and_ftps_cannot_downgrade() -> Result<()> {
        if !Path::new("/usr/bin/curl").is_file() {
            return Ok(());
        }
        let temp = Sandbox::new()?;
        let local = temp.local();
        fs::create_dir(local.join("sub"))?;
        fs::write(local.join("sub/same-size"), b"abc")?;
        fs::write(local.join("sub/new"), b"new")?;
        fs::write(local.join("changed"), b"different")?;
        let flag = AtomicBool::new(false);
        for tls in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let mut site = fixture_site(if tls { "ftps" } else { "ftp" });
            site.port = listener.local_addr()?.port();
            let worker = thread::spawn(move || serve(listener, tls));
            let result = preview(&site, "fixture-pass", "/", &local, &flag, |_| {});
            if tls {
                let error = result.err().context("explicit FTPS silently downgraded")?;
                assert!(!error.to_string().contains("fixture-pass"));
            } else {
                let plan = result?;
                assert!(!plan.writable);
                assert!(!plan.notice.contains("fixture-pass"));
                let kind = |path: &str| plan.rows.iter().find(|r| r.path == path).unwrap().kind;
                assert_eq!(kind("changed"), Kind::Conflict);
                assert_eq!(kind("sub/same-size"), Kind::Unverified);
                assert_eq!(kind("sub/new"), Kind::New);
                assert_eq!(kind("sub/keep"), Kind::RemoteOnly);
                let i = plan.rows.iter().position(|r| r.kind == Kind::New).unwrap();
                assert!(apply(&site, "/", &plan, &[i], &flag, |_| unreachable!()).is_err());
            }
            worker.join().expect("FTP fixture panicked")?;
        }
        Ok(())
    }
}
