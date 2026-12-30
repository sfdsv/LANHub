//! Exercise the same inherited pipes as the tray in a disposable user profile.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

struct Profile(PathBuf);

impl Profile {
    fn new() -> Self {
        // Parallel tests can start within the same system clock tick.
        let mut id = [0; 16];
        getrandom::getrandom(&mut id).unwrap();
        let root = std::env::temp_dir().join(format!(
            "lanhub-worker-test-{:032x}",
            u128::from_le_bytes(id)
        ));
        fs::create_dir(&root).unwrap();
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(root)
    }

    fn worker(&self) -> Worker {
        let root = &self.0;
        let mut command = Command::new(env!("CARGO_BIN_EXE_lanhub-worker"));
        // No desktop session, SSH agent, or user systemd socket in Linux tests.
        #[cfg(target_os = "linux")]
        command.env_clear().env("XDG_RUNTIME_DIR", root);
        let mut child = command
            .current_dir(root)
            .env("LANHUB_STANDALONE", "0")
            .env("LANHUB_HOME", root)
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("APPDATA", root)
            .env("XDG_DATA_HOME", root)
            .env("XDG_CONFIG_HOME", root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        Worker { child, rx, seq: 0 }
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Worker {
    child: Child,
    rx: mpsc::Receiver<Value>,
    seq: u64,
}

impl Worker {
    fn receive(&self) -> Value {
        self.rx
            .recv_timeout(Duration::from_secs(12))
            .expect("worker timed out")
    }

    fn request(&mut self, mut req: Value) -> Value {
        self.seq += 1;
        let seq = self.seq;
        req["_session"] = json!(7);
        req["_seq"] = json!(seq);
        req["id"] = json!(seq);
        writeln!(self.child.stdin.as_mut().unwrap(), "{req}").unwrap();
        loop {
            let msg = self.receive();
            if msg["id"] == seq {
                assert_eq!(msg["_session"], 7);
                break msg;
            }
        }
    }

    fn stop(mut self) {
        // Child::wait closes the inherited stdin pipe, just like tray retirement.
        assert!(self.child.wait().unwrap().success());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn unavailable_portable_extension_cannot_commit_a_failed_peer_switch() {
    let profile = Profile::new();
    let root = &profile.0;
    // No extension exists in this isolated XDG_DATA_HOME. The portable
    // worker must refuse to touch any desktop extension outside it.
    fs::write(root.join("portable.flag"), "").unwrap();
    let device = |id: &str| {
        json!({
            "id":id, "name":"test", "host":"localhost", "cert":"AQ==",
            "direction":"both", "role":"connect", "endpoint":"127.0.0.1:47521",
            "text":true, "image":true, "reconnect":true, "send":false
        })
    };
    let old = "a".repeat(32);
    let new = "b".repeat(32);
    let cfg = json!({"devices":[device(&old),device(&new)], "active":old,"enabled":true});
    let path = root.join("devices.json");
    for request in [
        json!({"op":"activate","deviceId":new}),
        json!({"op":"enable","value":true}),
        json!({"op":"bootstrap"}),
    ] {
        fs::write(&path, serde_json::to_vec(&cfg).unwrap()).unwrap();
        let mut worker = profile.worker();
        let response = worker.request(request);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("install-clipboard.sh")
        );
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["active"], old);
        assert_eq!(saved["enabled"], false);
        assert_eq!(saved["devices"], cfg["devices"]);
        assert!(
            fs::read_to_string(root.join("tray.state"))
                .unwrap()
                .starts_with("0\n")
        );
        for stale in ["profile", "endpoint", "peer.der"] {
            assert!(!root.join(stale).exists());
        }
        worker.stop();
    }
}

#[test]
fn status_file_errors_do_not_terminate_the_worker_or_drop_its_replies() {
    let profile = Profile::new();
    let root = &profile.0;
    fs::write(root.join("portable.flag"), "").unwrap();
    let state = root.join("tray.state");
    let meta = root.join("view-meta.json");
    fs::create_dir(&state).unwrap();
    fs::create_dir(&meta).unwrap();
    let mut worker = profile.worker();
    let refresh = json!({"op":"refresh-meta"});
    assert!(worker.request(refresh.clone())["error"].is_null());
    fs::remove_dir(&state).unwrap();
    fs::remove_dir(&meta).unwrap();
    // Publication must retry without waiting for another UI request.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !state.is_file() || !meta.is_file() {
        assert!(std::time::Instant::now() < deadline, "status retry stalled");
        thread::sleep(Duration::from_millis(25));
    }
    assert!(worker.request(refresh)["error"].is_null());
    worker.stop();
}

#[test]
fn settings_permissions_and_retirement_without_an_interpreter() {
    let profile = Profile::new();
    let root = &profile.0;
    let mut worker = profile.worker();
    let save = worker.request(
        json!({"op":"save","device":{"host":"sample","name":"测试设备","menu":true,"cert":"ignored","endpoint":"untrusted"}}),
    );
    assert_eq!(save["error"], Value::Null);
    let bytes = fs::read(root.join("devices.json")).unwrap();
    let cfg: Value = serde_json::from_slice(&bytes).unwrap();
    let d = &cfg["devices"][0];
    assert_eq!(d["name"], "测试设备");
    assert_eq!(d["menu"], false);
    assert_eq!(d["cert"], "");
    assert_eq!(d["endpoint"], "");
    let denied = worker.request(json!({"op":"activate","deviceId":d["id"]}));
    assert!(denied["error"].is_string());
    let denied =
        worker.request(json!({"op":"send-id","deviceId":d["id"],"paths":[root.join("test.txt")]}));
    assert!(denied["error"].is_string());
    assert_eq!(bytes, fs::read(root.join("devices.json")).unwrap());
    let idle = worker.receive();
    assert_eq!(idle["event"], "idle");
    assert_eq!(idle["_seq"], 3);
    // Simulate a new command in transit while the tray processes the idle event.
    let removal = worker.request(json!({"op":"remove","deviceId":d["id"]}));
    assert!(removal.get("result").is_some());
    assert_eq!(worker.receive()["_seq"], 4);
    worker.stop();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn sshfs_history_survives_restart_without_mounting_or_detaching() {
    let profile = Profile::new();
    let root = &profile.0;
    let target = root.join("LANHub-Mounts").join("offline-a");
    let history = root.join("sshfs-history.json");
    let id = "a".repeat(32);
    let first = json!({
        "id":id, "alias":"offline-a", "remote":"~", "target":target, "lastUsed":1_700_000_002
    });
    let second = json!({
        "id":"b".repeat(32), "alias":"offline-b", "remote":"/数据 测试",
        "target":root.join("另一目录"), "lastUsed":1_700_000_001, "imported": true
    });
    let saved = json!([first, second]);
    let mut stored = saved.clone();
    stored[1]["endpointDigest"] = json!("e".repeat(64));
    fs::write(&history, serde_json::to_vec(&stored).unwrap()).unwrap();

    // A stale ownership record must never stand in for a kernel mount. Forgetting
    // a history ID must leave the separate ownership store untouched.
    let ownership = root.join("sshfs-mounts");
    fs::create_dir(&ownership).unwrap();
    let marker = ownership.join(format!("{id}.json"));
    let record = json!({"source":"offline-a:~","target":target}).to_string();
    fs::write(&marker, &record).unwrap();

    let status = |worker: &mut Worker| {
        let reply = worker.request(json!({"op":"sshMountStatus"}));
        assert_eq!(reply["error"], Value::Null);
        assert_eq!(reply["result"]["available"], false);
        assert!(reply["result"]["mounts"].is_array());
        reply["result"].clone()
    };
    let mut worker = profile.worker();
    let start = worker.request(json!({"op":"bootstrap"}));
    assert_eq!(start["error"], Value::Null);
    let initial = status(&mut worker);
    assert_eq!(initial["history"], saved);
    assert!(
        initial["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["target"] != first["target"])
    );
    worker.stop();
    assert!(!target.exists());

    let mut worker = profile.worker();
    let restored = status(&mut worker);
    assert_eq!(restored["history"], saved);
    assert_eq!(restored["mounts"], initial["mounts"]);
    for op in ["sshMountForget", "sshRemount"] {
        for invalid in ["../invalid".to_owned(), "c".repeat(32)] {
            let reply = worker.request(json!({"op":op,"historyId":invalid}));
            assert!(
                reply["error"].as_str().is_some_and(|s| s.contains("历史")),
                "{op} did not reject an invalid history ID"
            );
        }
    }
    assert_eq!(status(&mut worker)["history"], saved);
    let forget = worker.request(json!({"op":"sshMountForget","historyId":id}));
    assert_eq!(forget["error"], Value::Null);
    let remaining = json!([second]);
    assert_eq!(forget["result"]["history"], remaining);
    assert_eq!(forget["result"]["mounts"], initial["mounts"]);
    worker.stop();

    let mut worker = profile.worker();
    let final_state = status(&mut worker);
    assert_eq!(final_state["history"], remaining);
    assert_eq!(final_state["mounts"], initial["mounts"]);
    let stale = worker.request(json!({"op":"sshRemount","historyId":id}));
    assert!(stale["error"].is_string());
    worker.stop();
    assert_eq!(fs::read_to_string(marker).unwrap(), record);
    assert!(!target.exists());
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(history).unwrap()).unwrap(),
        json!([stored[1]])
    );
}

#[cfg(any(windows, target_os = "macos"))]
fn disabled_clipboard(profile: &Profile) -> Value {
    let id = "a".repeat(32);
    let config = json!({
        "active":id, "enabled":false,
        "devices":[{"id":id,"name":"fixture","cert":"YQ==","role":"connect",
            "endpoint":"127.0.0.1:47521","direction":"both","text":true,
            "image":true,"reconnect":true}]
    });
    fs::write(profile.0.join("devices.json"), config.to_string()).unwrap();
    config
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn disabled_clipboard_requires_explicit_consent_and_preserves_newer_config() {
    let profile = Profile::new();
    let path = profile.0.join("devices.json");
    let mut config = disabled_clipboard(&profile);
    let read = || serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
    let mut worker = profile.worker();
    let denied = worker.request(json!({"op":"reconnect"}));
    assert!(
        denied["error"].as_str().unwrap().contains("手动启用"),
        "{denied}"
    );
    assert_eq!(read(), config);
    // No native tray owns this profile. Both the pairing prompt and the
    // on/off switch must roll back consent when we cannot start.
    let activation = worker.request(json!({"op":"activate","deviceId":config["active"]}));
    assert!(
        activation["error"].as_str().unwrap().contains("桌面启动"),
        "{activation}"
    );
    assert_eq!(read(), config);
    let failed = worker.request(json!({"op":"enable","value":true}));
    assert!(
        failed["error"].as_str().unwrap().contains("桌面启动"),
        "{failed}"
    );
    assert_eq!(read(), config);
    config["devices"][0]["name"] = json!("newer");
    fs::write(&path, config.to_string()).unwrap();
    let stale = worker.request(json!({"op":"start"}));
    assert!(
        stale["error"].as_str().unwrap().contains("配置已变化"),
        "{stale}"
    );
    assert_eq!(read(), config);
    config["enabled"] = json!(true);
    fs::write(&path, config.to_string()).unwrap();
    let stopped = worker.request(json!({"op":"stop"}));
    assert!(stopped["error"].is_null(), "{stopped}");
    config["enabled"] = json!(false);
    assert_eq!(read(), config);
    worker.stop();
}

#[cfg(target_os = "macos")]
#[test]
fn clipboard_consent_precedes_launch_and_missing_pid_does_not_bypass_stop() {
    exercise_clipboard_consent(false);
}

#[cfg(target_os = "macos")]
#[test]
fn failed_launch_and_failed_stop_still_roll_back_auto_start() {
    exercise_clipboard_consent(true);
}

#[cfg(target_os = "macos")]
fn exercise_clipboard_consent(fail_launch: bool) {
    let profile = Profile::new();
    let root = profile.0.clone();
    disabled_clipboard(&profile);
    // Pretend to be the tray using only disposable files. Never launch an agent.
    let lock = fs::File::create(root.join("native.lock")).unwrap();
    lock.try_lock().unwrap();
    let tray = thread::spawn(move || {
        for (step, expected) in ["stop", "start", "stop"].into_iter().enumerate() {
            let started = std::time::Instant::now();
            while fs::rename(root.join("agent.cmd"), root.join("agent.processing")).is_err() {
                assert!(
                    started.elapsed() < Duration::from_secs(6),
                    "missing {expected}"
                );
                thread::sleep(Duration::from_millis(5));
            }
            let msg = fs::read_to_string(root.join("agent.processing")).unwrap();
            let (id, action) = msg.split_once(' ').unwrap();
            assert_eq!(action, expected);
            assert!(!root.join("agent.pid").exists());
            if action == "start" {
                let cfg: Value =
                    serde_json::from_slice(&fs::read(root.join("devices.json")).unwrap()).unwrap();
                assert_eq!(cfg["enabled"], true);
            }
            let status = if fail_launch && step > 0 {
                "error"
            } else {
                "ok"
            };
            fs::write(root.join("reply.tmp"), format!("{id} {status}")).unwrap();
            fs::rename(root.join("reply.tmp"), root.join("agent.reply")).unwrap();
        }
    });
    let mut worker = profile.worker();
    let start = worker.request(json!({"op":"start"}));
    if fail_launch {
        assert!(
            start["error"].as_str().unwrap().contains("无法确认"),
            "{start}"
        );
    } else {
        assert!(start["error"].is_null(), "{start}");
        let stop = worker.request(json!({"op":"stop"}));
        assert!(stop["error"].is_null(), "{stop}");
    }
    tray.join().unwrap();
    for stale in ["profile", "endpoint", "peer.der"] {
        assert!(!profile.0.join(stale).exists(), "{stale}");
    }
    worker.stop();
    let cfg: Value =
        serde_json::from_slice(&fs::read(profile.0.join("devices.json")).unwrap()).unwrap();
    assert_eq!(cfg["enabled"], false);
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn failed_peer_switch_keeps_previous_selection_without_resuming_sync() {
    let profile = Profile::new();
    let path = profile.0.join("devices.json");
    let mut config = disabled_clipboard(&profile);
    let mut other = config["devices"][0].clone();
    other["id"] = json!("b".repeat(32));
    other["cert"] = json!("Yg==");
    config["devices"].as_array_mut().unwrap().push(other);
    config["enabled"] = json!(true);
    fs::write(&path, config.to_string()).unwrap();
    let mut worker = profile.worker();
    let failed = worker.request(json!({"op":"activate","deviceId":"b".repeat(32)}));
    assert!(
        failed["error"].as_str().unwrap().contains("切换失败"),
        "{failed}"
    );
    config["enabled"] = json!(false);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
        config
    );
    let denied = worker.request(json!({"op":"reconnect"}));
    assert!(
        denied["error"].as_str().unwrap().contains("手动启用"),
        "{denied}"
    );
    worker.stop();
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn status_ignores_stale_native_process_and_transfer_records() {
    let profile = Profile::new();
    let root = &profile.0;
    let mut cfg = disabled_clipboard(&profile);
    cfg["enabled"] = true.into();
    fs::write(root.join("devices.json"), cfg.to_string()).unwrap();
    fs::write(root.join("tray.state"), "1\n0\n2\npeer\n完成").unwrap();
    fs::write(root.join("native.lock"), "").unwrap(); // present, but no owner
    fs::write(root.join("connection"), "123 connected").unwrap();
    fs::write(root.join("agent.pid"), "123").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_lanhub-worker"))
        .arg("status")
        .current_dir(root)
        .env("LANHUB_HOME", root)
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("APPDATA", root)
        .output()
        .unwrap();
    assert!(output.status.success());
    let state: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(state["tray"], false);
    assert_eq!(state["enabled"], true);
    assert_eq!(state["jobs"], 0);
    assert_eq!(state["clipboard"], "stopped");
}
