//! Successful network drives and imported terminal records, independent of boot-specific ownership
//! records. Reading this file never resolves a host or touches a mount point.
use super::{Protocol, Spec};
use crate::{config, records};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::OpenOptions,
    io::ErrorKind,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) const PATH: &str = "sshfs-history.json";
const MAX_ROWS: usize = 50;
const MAX_BYTES: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Entry {
    id: String,
    #[serde(flatten)]
    pub spec: Spec,
    last_used: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    imported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_digest: Option<String>,
}

fn read(path: &Path) -> Result<Vec<Entry>> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
        Ok(meta) => ensure!(
            meta.is_file() && records::plain(&meta),
            "挂载历史文件不可用"
        ),
    }
    let mut rows: Vec<Entry> = serde_json::from_value(records::document(path, MAX_BYTES)?)?;
    ensure!(rows.len() <= MAX_ROWS, "挂载历史记录过多");
    let mut ids = HashSet::new();
    for row in &rows {
        ensure!(
            records::identifier(&row.id)
                && ids.insert(&row.id)
                && row.last_used <= 253402300799
                && row
                    .endpoint_digest
                    .as_ref()
                    .is_none_or(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit())),
            "挂载历史记录无效"
        );
        row.spec.validate()?;
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.last_used));
    Ok(rows)
}

fn summary(entry: Entry) -> Value {
    let mut item = json!({
        "id": entry.id,
        "alias": entry.spec.alias,
        "remote": entry.spec.remote,
        "target": entry.spec.target,
        "lastUsed": entry.last_used
    });
    if entry.imported {
        item["imported"] = true.into();
    }
    if entry.spec.protocol == Protocol::Smb {
        item["protocol"] = "smb".into();
    }
    item
}

pub(super) fn attach(live: &mut Value) {
    match read(Path::new(PATH)) {
        Ok(rows) => live["history"] = Value::Array(rows.into_iter().map(summary).collect()),
        Err(_) => {
            live["history"] = json!([]);
            live["historyWarning"] = "无法读取挂载历史，已保留原文件。当前挂载仍可管理。".into();
        }
    }
}

pub(super) fn lookup(id: &str) -> Result<Entry> {
    ensure!(records::identifier(id), "无效的挂载历史编号");
    read(Path::new(PATH))?
        .into_iter()
        .find(|e| e.id == id)
        .context("挂载历史已变化，请刷新")
}

/// Older ownership files predate the endpoint field. Never guess when the
/// same alias, remote path and local target have had several destinations.
pub(super) fn legacy_digest(spec: &Spec) -> Result<String> {
    let mut matches = read(Path::new(PATH))?
        .into_iter()
        .filter(|e| !e.imported && &e.spec == spec);
    let digest = matches.next().and_then(|e| e.endpoint_digest);
    digest
        .filter(|_| matches.next().is_none())
        .context("无法核对旧挂载的连接信息，请手动重新挂载后再分析")
}

/// A short write lock covers only the read/modify/rename cycle. Never hold
/// it while asking OpenSSH to authenticate or waiting for a filesystem.
pub(super) fn lock(path: &Path) -> Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let lock = options.open(path.with_extension("lock"))?;
    let meta = lock.metadata()?;
    ensure!(meta.is_file() && records::plain(&meta), "挂载历史锁异常");
    lock.try_lock().context("网络磁盘正在更新，请稍后重试")?;
    Ok(lock)
}

fn update(path: &Path, change: impl FnOnce(&mut Vec<Entry>) -> Result<()>) -> Result<()> {
    let _guard = lock(path)?;
    let mut rows = read(path)?;
    change(&mut rows)?;
    let data = serde_json::to_vec_pretty(&rows)?;
    ensure!(data.len() as u64 <= MAX_BYTES, "挂载历史文件过大");
    config::put(path, data)
}

fn promote(rows: &mut Vec<Entry>, spec: Spec, digest: Option<String>, now: u64) -> Result<()> {
    // A retargeted alias must get a new id so stale UI actions cannot replay it.
    let id = match rows
        .iter()
        .find(|e| e.spec == spec && e.endpoint_digest == digest)
    {
        Some(e) => e.id.clone(),
        None => config::random_id()?,
    };
    rows.retain(|e| e.spec != spec);
    rows.insert(
        0,
        Entry {
            id,
            spec,
            last_used: now,
            imported: false,
            endpoint_digest: digest,
        },
    );
    rows.truncate(MAX_ROWS);
    Ok(())
}

pub(super) fn remember(spec: Spec, digest: Option<String>) -> Result<()> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    update(Path::new(PATH), |rows| promote(rows, spec, digest, now))
}

pub(super) fn forget(id: &str) -> Result<()> {
    ensure!(records::identifier(id), "无效的挂载历史编号");
    update(Path::new(PATH), |rows| {
        let index = rows
            .iter()
            .position(|e| e.id == id)
            .context("挂载历史已变化，请刷新")?;
        rows.remove(index);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn spec(index: usize) -> Spec {
        Spec {
            protocol: Protocol::Sshfs,
            alias: "studio".into(),
            remote: format!("/数据/项目 {index}"),
            target: if cfg!(windows) {
                "Y:".into()
            } else {
                "/home/test/My Drive".into()
            },
        }
    }

    #[test]
    fn recent_unique_successes_keep_identity_except_after_retarget() -> Result<()> {
        let mut rows = Vec::new();
        for i in 0..=MAX_ROWS {
            promote(&mut rows, spec(i), Some("a".repeat(64)), i as u64)?;
        }
        assert_eq!(rows.len(), MAX_ROWS);
        assert!(!rows.iter().any(|r| r.spec == spec(0)));
        let id = rows.last().unwrap().id.clone();
        rows.last_mut().unwrap().imported = true;
        promote(&mut rows, spec(1), Some("a".repeat(64)), 80)?;
        assert!(!rows[0].imported);
        assert_eq!(rows[0].id, id);
        assert_eq!(rows[0].last_used, 80);
        promote(&mut rows, spec(1), Some("b".repeat(64)), 81)?;
        assert_ne!(rows[0].id, id);
        assert_eq!(rows.iter().filter(|r| r.spec == spec(1)).count(), 1);
        Ok(())
    }

    #[test]
    fn no_touch_on_read_and_damage_never_overwritten() -> Result<()> {
        let dir = std::env::temp_dir().join(config::random_id()?);
        fs::create_dir(&dir)?;
        let path = dir.join(PATH);
        assert!(read(&path)?.is_empty() && !path.exists());
        update(&path, |rows| {
            promote(rows, spec(4), Some("a".repeat(64)), 12)
        })?;
        let rows = read(&path)?;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].spec == spec(4));
        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};
            assert_eq!(path.metadata()?.permissions().mode() & 0o077, 0);
            let link = dir.join("symlink.json");
            symlink(&path, &link)?;
            assert!(update(&link, |_| Ok(())).is_err());
            assert!(link.is_symlink());
        }
        fs::write(&path, b"[corrupt")?;
        assert!(update(&path, |_| Ok(())).is_err());
        assert_eq!(fs::read(&path)?, b"[corrupt");
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
