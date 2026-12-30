//! Read-only dashboard data. Opening any displayed item still requires a fresh
//! check by the worker using its receipt ID and index, never the displayed path.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    cmp::Reverse,
    collections::BinaryHeap,
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

#[path = "jobs/recovery_view.rs"]
mod recovery_view;

const LIMIT: usize = 100;
const TASK_BYTES: usize = 1024 * 1024;
const ROW_BYTES: usize = 128 * 1024;

use crate::records::*;

/// Bound the candidate set even in a long-lived receipt directory.
fn recent(directory: &Path) -> Vec<Value> {
    let Ok(items) = fs::read_dir(directory) else {
        return vec![];
    };
    let mut newest = BinaryHeap::new();
    for entry in items.flatten() {
        let name = entry.file_name();
        if !name
            .to_str()
            .and_then(|n| n.strip_suffix(".json"))
            .is_some_and(identifier)
        {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && plain(&meta)
            && meta.is_file()
            && (1..=RECEIPT_BYTES).contains(&meta.len())
            && let Ok(time) = meta.modified()
        {
            newest.push(Reverse((time, entry.path())));
            if newest.len() > LIMIT {
                newest.pop();
            }
        }
    }
    newest
        .into_sorted_vec()
        .iter()
        .filter_map(|Reverse((_, path))| incoming(path))
        .collect()
}

#[derive(PartialEq)]
struct HistoryKey {
    sent: PathBuf,
    written: Option<(SystemTime, u64)>,
    received: PathBuf,
    published: Option<SystemTime>,
}

thread_local! {
    static CACHE: RefCell<Option<(HistoryKey, Vec<Value>)>> = const { RefCell::new(None) };
}

/// Discard file names and history allocations on the bridge thread when the view closes.
pub fn release() {
    CACHE.set(None);
}

/// Only shorten a suffix. The viewer resolves each visible index against the
/// unabridged record on disk, and requires an exact match for outgoing paths.
fn preview(row: &mut Value, budget: usize) -> usize {
    let Value::Array(paths) = row["paths"].take() else {
        return 0;
    };
    let total = paths.len();
    let warning = row["warning"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(512)
        .collect::<String>();
    let label = |shown| {
        let note = format!("共 {total} 项，任务列表仅展示前 {shown} 项");
        if warning.is_empty() {
            note
        } else {
            format!("{warning} · {note}")
        }
    };
    row["pathCount"] = json!(total);
    row["paths"] = json!([]);
    // Reserve enough digits for the final count before fitting whole paths.
    row["warning"] = json!(label(total));
    let mut size = row.to_string().len();
    let mut shown = Vec::new();
    for path in paths {
        let next = path.to_string().len() + usize::from(!shown.is_empty());
        if size + next > budget {
            break;
        }
        size += next;
        shown.push(path);
    }
    row["warning"] = json!(label(shown.len()));
    row["paths"] = Value::Array(shown);
    size
}

/// Fit small rows first and share the remaining snapshot budget across large
/// batches. Preserve chronological order and never rewrite either history.
fn bound_history(rows: &mut Vec<Value>) {
    let mut sizes: Vec<_> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| (row.to_string().len(), i))
        .collect();
    sizes.sort_unstable();
    let mut available = TASK_BYTES - 2 - rows.len().saturating_sub(1);
    for (rank, (size, i)) in sizes.into_iter().enumerate() {
        let budget = ROW_BYTES.min(available / (rows.len() - rank));
        let used = if size <= budget {
            size
        } else {
            preview(&mut rows[i], budget)
        };
        if used == 0 || used > budget {
            // Oversized metadata must not suppress other valid rows.
            rows[i] = Value::Null;
        } else {
            available -= used;
        }
    }
    rows.retain(|row| !row.is_null());
}

/// Both writers publish by rename. Avoid rescanning up to 200 records on every UI poll.
fn tasks(root: &Path, home: &Path) -> Vec<Value> {
    let sent = root.join("sent.json");
    let received = home.join("LANHub/.receipts");
    let written = sent
        .symlink_metadata()
        .ok()
        .filter(|m| plain(m) && m.is_file())
        .and_then(|m| Some((m.modified().ok()?, m.len())));
    let directory = |p: &Path| p.symlink_metadata().ok().filter(|m| plain(m) && m.is_dir());
    let published = received
        .parent()
        .and_then(directory)
        .and_then(|_| directory(&received))
        .and_then(|m| m.modified().ok());
    let key = HistoryKey {
        sent,
        written,
        received,
        published,
    };
    CACHE.with_borrow_mut(|cache| {
        if let Some((old, rows)) = cache
            && old == &key
        {
            return rows.clone();
        }
        let mut rows = if key.published.is_some() {
            recent(&key.received)
        } else {
            vec![]
        };
        if key.written.is_some()
            && let Ok(Value::Array(batch)) = document(&key.sent, 16 * 1024 * 1024)
        {
            rows.extend(batch.iter().take(LIMIT).filter_map(outgoing));
        }
        rows.sort_by(|a, b| b["when"].as_str().cmp(&a["when"].as_str()));
        bound_history(&mut rows);
        *cache = Some((key, rows.clone()));
        rows
    })
}

/// Only expose public scalar fields, excluding credentials and certificate pins.
fn device(d: &Value, meta: &Value) -> Option<Value> {
    let id = d["id"].as_str()?;
    let mut item = json!({
        "id": id, "port": d["port"].as_u64().unwrap_or(0),
        "paired": d["cert"].as_str().is_some_and(|s| !s.is_empty()),
        "inboxStatus": meta["inboxStatuses"][id].as_str().unwrap_or("")
    });
    for field in [
        "role",
        "endpoint",
        "name",
        "host",
        "user",
        "folder",
        "direction",
    ] {
        item[field] = d[field].as_str().unwrap_or("").into();
    }
    for field in ["send", "menu", "text", "image", "reconnect"] {
        item[field] = d[field].as_bool().unwrap_or(false).into();
    }
    Some(item)
}

/// Compose a display-only snapshot without network access or starting any worker.
pub fn read(root: &Path, home: &Path) -> Result<Value> {
    let config_path = root.join("devices.json");
    let config = if config_path.try_exists()? {
        document(&config_path, 16 * 1024 * 1024).context("设备配置读取失败")?
    } else {
        json!({"devices":[]})
    };
    let meta = document(&root.join("view-meta.json"), 1024 * 1024).unwrap_or_default();
    let devices: Vec<_> = config["devices"]
        .as_array()
        .context("设备列表无效")?
        .iter()
        .filter_map(|d| device(d, &meta))
        .collect();
    let mut inboxes: Vec<_> = meta["inboxes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = item["deviceId"].as_str()?;
            if !id.is_empty() && !devices.iter().any(|d| d["id"] == id && d["paired"] == true) {
                return None;
            }
            Some(json!({
                "deviceId":id, "name":item["name"].as_str()?, "path":item["path"].as_str()?
            }))
        })
        .collect();
    if inboxes.is_empty() {
        inboxes.push(json!({"deviceId":"", "name":"默认目录", "path":home.join("LANHub")}));
    }
    let auto = fs::read_to_string(root.join("tray.state"))
        .unwrap_or_default()
        .lines()
        .nth(1)
        == Some("1");
    let enabled = config["enabled"].as_bool().unwrap_or(false);
    let state = enabled
        .then(|| status(root))
        .flatten()
        .unwrap_or_else(|| "stopped".into());
    let mut result = json!({
        "standalone":false,
        "localIP":meta["localIP"].as_str().unwrap_or(""), "active":config["active"].as_str().unwrap_or(""),
        "enabled":enabled, "status":state, "auto":auto, "portable":root.join("portable.flag").is_file()
    });
    result["devices"] = Value::Array(devices);
    result["inboxes"] = Value::Array(inboxes);
    // Locks and checkpoints can change independently of delivery history.
    let mut rows = recovery_view::rows(root);
    rows.extend(tasks(root, home));
    result["tasks"] = Value::Array(rows);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "lanhub-snapshot-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn oversized_newest_batch_preserves_other_history_and_disk_indices() -> Result<()> {
        let dir = Fixture::new();
        let latest = (0..5000)
            .map(|i| format!("/files/{}/{i}.txt", "a".repeat(210)))
            .collect::<Vec<_>>();
        let history = json!([
            {"id":"a".repeat(32),"target":"test","deviceId":"d","when":"2026-12-29 11:20","paths":latest,"warning":"部分送达"},
            {"id":"b".repeat(32),"target":"test","deviceId":"d","when":"2026-12-29 10:00","paths":["/file.txt"]}
        ]);
        let source = serde_json::to_vec(&history)?;
        assert!(source.len() > TASK_BYTES);
        let path = dir.0.join("sent.json");
        fs::write(&path, &source)?;
        let rows = tasks(&dir.0, &dir.0);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], "a".repeat(32));
        assert_eq!(rows[0]["pathCount"], latest.len());
        assert!(rows[0]["warning"].as_str().unwrap().contains("部分送达"));
        assert!(rows[0].to_string().len() <= ROW_BYTES);
        let shown = rows[0]["paths"].as_array().unwrap();
        assert!(!shown.is_empty());
        assert_eq!(
            shown,
            &history[0]["paths"].as_array().unwrap()[..shown.len()]
        );
        assert_eq!(rows[1]["paths"], json!(["/file.txt"]));
        assert_eq!(fs::read(path)?, source);
        Ok(())
    }

    #[test]
    fn many_large_rows_share_the_snapshot_budget() {
        let mut rows = (0..100)
            .map(|i| json!({"id":i, "paths": vec!["中文".repeat(60); 50]}))
            .collect::<Vec<_>>();
        let last = json!({"id":100,"paths":["/tiny"]});
        rows.push(last.clone());
        bound_history(&mut rows);
        assert_eq!(rows.len(), 101);
        assert_eq!(rows.last().unwrap(), &last);
        assert!(
            rows[..100]
                .iter()
                .all(|row| row["pathCount"] == 50 && row["paths"][0].is_string())
        );
        assert!(serde_json::to_vec(&rows).unwrap().len() <= TASK_BYTES);
    }

    #[test]
    fn public_fields_only_and_live_connection() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let empty = read(root, root).unwrap();
        assert_eq!(empty["devices"], json!([]));
        assert_eq!(empty["inboxes"][0]["path"], json!(root.join("LANHub")));
        let device = json!({"id":"a", "host":"lab", "cert":"SECRET", "receipt_dir":"SECRET", "send":true, "user":{"key":"SECRET"}});
        fs::write(
            root.join("devices.json"),
            json!({"devices":[device], "enabled":true, "active":"a"}).to_string(),
        )
        .unwrap();
        fs::write(root.join("tray.state"), "1\n1\n0\nlab\n").unwrap();
        fs::write(
            root.join("view-meta.json"),
            json!({
                "inboxes":[{"deviceId":"a","name":"实验室","path":"/mock","field":"SECRET"}],
                "inboxStatuses":{"a":"待同步"}, "localIP":"127.0.0.1"
            })
            .to_string(),
        )
        .unwrap();
        let pid = std::process::id();
        fs::write(root.join("connection"), format!("{pid} connected")).unwrap();
        assert_eq!(read(root, root).unwrap()["status"], "stopped");
        #[cfg(unix)]
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), root.join("lanhub")).unwrap();
        #[cfg(any(windows, target_os = "macos"))]
        fs::write(root.join("agent.pid"), pid.to_string()).unwrap();
        let snapshot = read(root, root).unwrap();
        assert_eq!(snapshot["devices"][0]["paired"], true);
        assert_eq!(snapshot["devices"][0]["inboxStatus"], "待同步");
        assert_eq!(snapshot["inboxes"][0]["path"], "/mock");
        assert_eq!(snapshot["status"], "connected");
        assert_eq!(snapshot["active"], "a");
        assert_eq!(snapshot["auto"], true);
        assert!(!snapshot.to_string().contains("SECRET"));
    }

    #[test]
    fn canonical_sftp_paths_only() {
        assert_eq!(
            local_path("/C:/Users/it/文件 1.png", true).unwrap(),
            r"C:\Users\it\文件 1.png"
        );
        assert_eq!(
            local_path("/tmp/文件 1.png", false).unwrap(),
            "/tmp/文件 1.png"
        );
        for invalid in [
            "//share/dir",
            "/tmp/a/../b",
            "/tmp/./file",
            "relative",
            "/",
            "/a//b",
            "/C:/foo\nexe",
        ] {
            assert!(local_path(invalid, false).is_none());
            assert!(local_path(invalid, true).is_none());
        }
        for name in [
            "/C:/file:stream",
            "/C:/bad. ",
            "/C:/CON.txt",
            "/C:/lpt1",
            "/C:folder/file",
            "/C:",
        ] {
            assert!(local_path(name, true).is_none());
        }
    }

    #[test]
    fn history_is_bounded_ordered_and_refreshed_after_publication() {
        use std::time::{Duration, UNIX_EPOCH};
        let fixture = Fixture::new();
        let root = &fixture.0;
        let dir = root.join("LANHub/.receipts");
        fs::create_dir_all(&dir).unwrap();
        let file = if cfg!(windows) {
            "/D:/missing.txt"
        } else {
            "/missing.txt"
        };
        let raw = json!({"v":1, "sender":"电脑", "paths":[file], "extra":"SECRET"}).to_string();
        fs::write(dir.join("inbox-test.json"), &raw).unwrap();
        fs::write(
            dir.join(format!("{:032x}.json", 600)),
            " ".repeat(RECEIPT_BYTES as usize + 1),
        )
        .unwrap();
        fs::write(
            dir.join(format!("{:032x}.json", 601)),
            raw.replace("电脑", " "),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            dir.join("inbox-test.json"),
            dir.join(format!("{:032x}.json", 602)),
        )
        .unwrap();
        assert!(tasks(root, root).is_empty());
        fs::remove_file(dir.join(format!("{:032x}.json", 601))).unwrap();
        for i in 0..102 {
            let mut receipt = fs::File::create(dir.join(format!("{i:032x}.json"))).unwrap();
            std::io::Write::write_all(&mut receipt, raw.as_bytes()).unwrap();
            receipt
                .set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + i * 60))
                .unwrap();
        }
        let batch = json!([{"id":"a".repeat(32),"deviceId":"d","target":"server","when":"2050-01-01 12:00",
            "paths":["/report"],"warning":"warn","destination":"SECRET","detail":"SECRET"}]);
        fs::write(root.join("sent.json"), batch.to_string()).unwrap();
        let rows = tasks(root, root);
        assert_eq!(rows.len(), 101);
        assert_eq!(rows[0]["warning"], "warn");
        assert_eq!(rows[0]["direction"], "out");
        assert_eq!(rows[1]["id"], format!("{:032x}", 101));
        assert_eq!(rows.last().unwrap()["id"], format!("{:032x}", 2));
        assert_eq!(rows[1]["when"].as_str().unwrap().len(), 16);
        assert_eq!(rows[1]["state"], "已接收");
        assert!(!json!(rows).to_string().contains("SECRET"));
        assert_eq!(tasks(root, root), rows);
        fs::remove_file(root.join("sent.json")).unwrap();
        assert_eq!(tasks(root, root).len(), LIMIT);
        release();
        assert!(CACHE.with_borrow(Option::is_none));
    }
}
