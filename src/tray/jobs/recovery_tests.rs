//! Isolated recovery scenarios. No user configuration, live SSH or global cwd.
use super::*;
#[path = "recovery_view.rs"]
mod view;

const ENDPOINT: &str = "user@example.test:2022";

struct Sandbox {
    root: PathBuf,
    device: Value,
    paths: Vec<String>,
}

impl Sandbox {
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("lanhub-resume-{}", config::random_id()?));
        fs::create_dir(&root)?;
        // macOS TMPDIR may start with the /var symlink. Use the real
        // directory to exercise the same no-symlink checks as the sender.
        #[cfg(target_os = "macos")]
        let root = root.canonicalize()?;
        let folder = root.join("samples");
        fs::create_dir(&folder)?;
        fs::write(folder.join("中.txt"), b"first")?;
        let file = root.join("other.zip");
        fs::write(&file, b"second")?;
        let device = json!({
           "id":config::random_id()?, "name":"test", "host":"lab", "user":"it",
           "folder":"~/LANHub", "send":true, "menu":true, "port":0,
           "password":"SECRET-PASS", "cert":"SECRET-CERT", "key":"SECRET-KEY"
        });
        let paths = vec![folder, file]
            .into_iter()
            .map(|p| p.to_str().unwrap().to_owned())
            .collect();
        Ok(Self {
            root,
            device,
            paths,
        })
    }

    fn create(&self) -> Result<Arc<Journal>> {
        Journal::create(&self.root, &self.device, &self.paths, true)
    }

    fn started(&self) -> Result<Arc<Journal>> {
        let journal = self.create()?;
        journal.begin()?;
        journal.bind(
            &self.device,
            ENDPOINT,
            &transfer::selection_stamp(&self.paths, &|| false)?,
            false,
        )?;
        Ok(journal)
    }

    fn cfg(&self) -> Value {
        json!({"devices":[self.device]})
    }

    fn request(&self) -> Value {
        let mut rows = view::rows(&self.root);
        assert_eq!(rows.len(), 1);
        let mut req = rows.pop().unwrap();
        req["confirmed"] = json!(true);
        req
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn confirmed_restart_keeps_the_unpublished_suffix_and_no_secrets() -> Result<()> {
    let x = Sandbox::new()?;
    let j = x.started()?;
    assert!(view::rows(&x.root).is_empty());
    j.publishing("/remote/samples (2)")?;
    let remaining = transfer::selection_stamp(&x.paths[1..], &|| false)?;
    j.published(Some((Path::new(&x.paths[1]), &remaining)))?;
    j.interrupted(true)?;
    for suffix in ["sources", "json"] {
        let data = fs::read_to_string(j.path(suffix))?;
        assert!(!data.contains("SECRET-"));
        assert!(!data.contains(ENDPOINT));
    }
    drop(j);
    let mut req = x.request();
    assert_eq!(req["state"], "待恢复");
    assert_eq!(req["firstName"], "other.zip");
    assert_eq!(req["completedCount"], 1);
    assert!(
        req["warning"]
            .as_str()
            .unwrap()
            .contains("尚未写入收发历史")
    );
    assert!(
        req["warning"]
            .as_str()
            .unwrap()
            .contains("/remote/samples (2)")
    );
    assert_eq!(req["itemCount"], 1);
    req["confirmed"] = json!(false);
    assert!(Journal::claim(&x.root, &req).is_err());
    req["confirmed"] = json!(true);
    req["paths"] = json!(["/never-trust-the-ui"]);
    let j = Journal::claim(&x.root, &req)?;
    assert!(Journal::claim(&x.root, &req).is_err());
    assert!(view::rows(&x.root).is_empty());
    let (_, paths, menu) = j.restore(&x.cfg())?;
    assert!(menu);
    assert_eq!(paths, x.paths[1..]);
    j.begin()?;
    j.bind(
        &x.device,
        ENDPOINT,
        &transfer::selection_stamp(&paths, &|| false)?,
        false,
    )?;
    j.publishing("/remote/other.zip")?;
    j.published(None)?;
    drop(j);
    assert!(Journal::claim(&x.root, &req).is_err());
    let done = x.request();
    assert_eq!(done["canRecover"], false);
    assert_eq!(done["completedCount"], 2);
    let j = Journal::claim(&x.root, &done)?;
    assert!(j.restore(&x.cfg()).is_err());
    j.remove()?;
    drop(j);
    assert!(view::rows(&x.root).is_empty());
    assert_eq!(fs::read(&x.paths[1])?, b"second");
    Ok(())
}

#[test]
fn unknown_rename_result_never_retries_and_cannot_be_cleared_by_pause() -> Result<()> {
    let x = Sandbox::new()?;
    let j = x.started()?;
    j.publishing("/dir/samples")?;
    j.rejected()?;
    j.publishing("/dir/samples (1)")?;
    assert!(j.interrupted(true).is_err());
    assert!(j.cancel().is_err());
    drop(j);
    let req = x.request();
    assert_eq!(req["canRecover"], false);
    assert_eq!(req["state"], "需核对");
    assert!(
        req["warning"]
            .as_str()
            .unwrap()
            .contains("/dir/samples (1)")
    );
    let j = Journal::claim(&x.root, &req)?;
    assert!(j.restore(&x.cfg()).is_err());
    assert!(j.begin().is_err());
    Ok(())
}

#[test]
fn unverified_queue_is_review_only_and_bound_queue_can_resume() -> Result<()> {
    let x = Sandbox::new()?;
    let j = x.create()?;
    drop(j);
    let unverified = x.request();
    assert_eq!(unverified["canRecover"], false);
    let j = Journal::claim(&x.root, &unverified)?;
    assert!(j.restore(&x.cfg()).is_err());
    j.remove()?;
    let queued = x.create()?;
    queued.bind(
        &x.device,
        ENDPOINT,
        &transfer::selection_stamp(&x.paths, &|| false)?,
        true,
    )?;
    drop(queued);
    let req = x.request();
    assert_eq!(req["canRecover"], true);
    assert_eq!(Journal::claim(&x.root, &req)?.restore(&x.cfg())?.1, x.paths);
    Ok(())
}

#[test]
fn changed_grants_effective_aliases_and_manifests_block_transmission() -> Result<()> {
    for key in [
        "menu",
        "send",
        "host",
        "user",
        "port",
        "folder",
        "receipt_dir",
    ] {
        let x = Sandbox::new()?;
        drop(x.started()?);
        let mut cfg = x.cfg();
        cfg["devices"][0][key] = json!(false);
        let j = Journal::claim(&x.root, &x.request())?;
        assert!(j.restore(&cfg).is_err(), "{key}");
        drop(j);
        assert_eq!(x.request()["canRecover"], false);
    }
    let x = Sandbox::new()?;
    drop(x.started()?);
    let j = Journal::claim(&x.root, &x.request())?;
    let (device, paths, _) = j.restore(&x.cfg())?;
    j.begin()?;
    assert!(
        j.bind(
            &device,
            "user@other.test:2022",
            &transfer::selection_stamp(&paths, &|| false)?,
            false
        )
        .is_err()
    );
    drop(j);
    assert_eq!(x.request()["canRecover"], false);

    let y = Sandbox::new()?;
    let j = y.started()?;
    fs::write(
        j.path("sources"),
        serde_json::to_vec(&json!([y.paths[0], y.paths[0]]))?,
    )?;
    drop(j);
    assert!(
        Journal::claim(&y.root, &y.request())?
            .restore(&y.cfg())
            .is_err()
    );
    assert_eq!(y.request()["canRecover"], false);
    Ok(())
}

#[test]
fn changed_source_tree_is_blocked_before_connect() -> Result<()> {
    let x = Sandbox::new()?;
    drop(x.started()?);
    fs::write(Path::new(&x.paths[0]).join("new.txt"), b"must not be sent")?;
    let claimed = Journal::claim(&x.root, &x.request())?;
    let (_, paths, _) = claimed.restore(&x.cfg())?;
    claimed.begin()?;
    assert!(
        claimed
            .bind(
                &x.device,
                ENDPOINT,
                &transfer::selection_stamp(&paths, &|| false)?,
                false
            )
            .is_err()
    );
    drop(claimed);
    assert_eq!(x.request()["canRecover"], false);
    Ok(())
}

#[test]
fn dispatch_during_preflight_keeps_the_first_resolved_endpoint() -> Result<()> {
    let x = Sandbox::new()?;
    let j = x.create()?;
    let endpoint = j.pin(&x.device, |_| Ok(ENDPOINT.to_owned()))?;
    assert_eq!(endpoint.as_deref(), Some(ENDPOINT));
    j.begin()?;
    assert!(j.pin(&x.device, |_| unreachable!())?.is_none());
    let stamp = transfer::selection_stamp(&x.paths, &|| false)?;
    assert!(j.bind(&x.device, ENDPOINT, &stamp, true).is_err());
    assert!(j.bind(&x.device, "newuser@lab:22", &stamp, false).is_err());
    drop(j);
    assert_eq!(x.request()["canRecover"], false);
    Ok(())
}

#[test]
fn visible_recovery_budget_rotates_as_records_are_removed() -> Result<()> {
    let mut x = Sandbox::new()?;
    x.device["folder"] = json!("长".repeat(500));
    for _ in 0..105 {
        drop(x.create()?);
    }
    let mut rows = view::rows(&x.root);
    assert!(!rows.is_empty() && rows.len() <= 100);
    assert!(serde_json::to_vec(&rows)?.len() <= 256 * 1024);
    assert_eq!(rows[0]["moreCount"], 105 - rows.len());
    let hidden = rows[0]["moreCount"].as_u64().unwrap();
    rows[0]["confirmed"] = json!(true);
    Journal::claim(&x.root, &rows[0])?.remove()?;
    let next = view::rows(&x.root);
    assert_eq!(next[0]["moreCount"], hidden - 1);
    assert!(
        !next
            .iter()
            .any(|row| row["recoveryId"] == rows[0]["recoveryId"])
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn local_sftp_recovers_after_rename_without_republishing_the_first_directory() -> Result<()> {
    use std::cell::Cell;
    if !Path::new(crate::sftp::LOCAL_SERVER).is_file() {
        return Ok(());
    }
    let mut local = Sandbox::new()?;
    let remote = transfer::tests::local::Fixture::new()?;
    let folder = remote.0.join("inbox");
    let receipts = remote.0.join("receipts");
    fs::create_dir(&receipts)?;
    local.device["folder"] = json!(folder);
    local.device["receipt_dir"] = json!(receipts);
    let payload = vec![0x5f; 512 * 1024];
    fs::write(&local.paths[1], &payload)?;
    let j = local.started()?;
    let stop = Cell::new(false);
    let partial = remote.send_checked(
        &[&local.paths[0], &local.paths[1]],
        &mut |done, _, _| stop.set(done > 5),
        &|| stop.get(),
        Some(j.as_ref()),
    )?;
    assert!(partial.incomplete);
    assert_eq!(partial.paths.len(), 1);
    assert_eq!(fs::read(folder.join("samples/中.txt"))?, b"first");
    // Lose the worker between interrupted I/O and its final status event.
    drop(j);
    let req = local.request();
    assert_eq!(req["completedCount"], 1);
    let restored = Journal::claim(&local.root, &req)?;
    let (device, remaining, _) = restored.restore(&local.cfg())?;
    assert_eq!(remaining, local.paths[1..]);
    restored.begin()?;
    restored.bind(
        &device,
        ENDPOINT,
        &transfer::selection_stamp(&remaining, &|| false)?,
        false,
    )?;
    let mut prefix = 0;
    let rest = remote.send_checked(
        &[&remaining[0]],
        &mut |done, _, status| {
            if status.starts_with("续传") {
                prefix = done;
            }
        },
        &|| false,
        Some(restored.as_ref()),
    )?;
    assert!(!rest.incomplete && prefix > 0);
    assert_eq!(fs::read(folder.join("other.zip"))?, payload);
    assert_eq!(folder.read_dir()?.count(), 2);
    assert_eq!(receipts.read_dir()?.count(), 2);
    assert_eq!(restored.state()?.phase, Phase::Complete);
    restored.remove()?;
    drop(restored);
    assert!(view::rows(&local.root).is_empty());
    Ok(())
}
