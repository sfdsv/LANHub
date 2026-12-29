//! Store live SMB ownership separately from history. Only a current OS
//! mapping that still matches the recorded instance can be controlled.
use super::{Share, Spec, history, smb};
use crate::{config, records};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{io::ErrorKind, path::Path};

const STATE: &str = "smb-mounts.json";

fn load() -> Result<Vec<Share>> {
    let path = Path::new(STATE);
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
        Ok(_) => Ok(serde_json::from_value(records::document(
            path,
            1024 * 1024,
        )?)?),
    }
}

fn save(rows: &[Share]) -> Result<()> {
    config::put(STATE, serde_json::to_vec(rows)?)
}

fn reconcile(live: &[Share]) -> Result<Vec<Share>> {
    let mut saved = load()?;
    let count = saved.len();
    saved.retain(|row| live.contains(row));
    if saved.len() != count {
        save(&saved)?;
    }
    Ok(saved)
}

fn summary(item: &Share, saved: &[Share]) -> Value {
    json!({"protocol":"smb","source":item.source,"target":item.target,"owned":saved.contains(item)})
}

pub(super) fn attach(status: &mut Value) {
    let guard = history::lock(Path::new(STATE));
    let rows = match smb::list() {
        Ok(rows) => rows,
        Err(error) => {
            status["smbAvailable"] = false.into();
            status["smbMessage"] = error.to_string().into();
            return;
        }
    };
    status["smbAvailable"] = true.into();
    let saved = match guard.and_then(|_lock| reconcile(&rows)) {
        Ok(owned) => owned,
        Err(_) => {
            status["smbMessage"] = "暂时无法核实 SMB 归属，仅展示共享。请稍后刷新。".into();
            Vec::new()
        }
    };
    if let Some(mounts) = status["mounts"].as_array_mut() {
        mounts.extend(rows.iter().map(|s| summary(s, &saved)));
    }
}

pub(super) fn connect(spec: &Spec) -> Result<()> {
    let _guard = history::lock(Path::new(STATE))?;
    let live = smb::list()?;
    let mut rows = reconcile(&live)?;
    ensure!(
        live.iter()
            .all(|row| !row.target.eq_ignore_ascii_case(&spec.target)),
        "此挂载位置已占用，请刷新"
    );
    let item = smb::mount(&spec.alias, &spec.remote, &spec.target)?;
    rows.push(item);
    save(&rows).context("已连接 SMB，但未能保存归属。请从系统文件管理器管理此共享")
}

pub(super) fn manage(source: &str, target: &str, unmount: bool) -> Result<()> {
    let _guard = history::lock(Path::new(STATE))?;
    let mut saved = reconcile(&smb::list()?)?;
    let index = saved
        .iter()
        .position(|s| s.source == source && s.target == target)
        .context("SMB 共享已变化或不属于当前 LANHub，请刷新")?;
    if unmount {
        smb::unmount(&saved[index])?;
        saved.remove(index);
        save(&saved)?;
    } else {
        smb::open(&saved[index])?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn same_address_is_not_enough_to_control_a_replacement() {
    let s = Share {
        source: "//server/data".into(),
        target: "Z:".into(),
        identity: "session:a".into(),
    };
    let owned = std::slice::from_ref(&s);
    assert_eq!(summary(&s, owned)["owned"], true);
    assert!(summary(&s, owned).get("identity").is_none());
    let replacement = Share {
        identity: "session:b".into(),
        ..s.clone()
    };
    assert_eq!(summary(&replacement, owned)["owned"], false);
}
