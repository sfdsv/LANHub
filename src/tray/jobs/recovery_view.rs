//! The tray reads compact summaries only. Source lists, resolved SSH settings
//! and the decision to resume are private to the worker.

use crate::records;
use crate::recovery_format::{Manifest, open_lock};
use serde_json::{Value, json};
use std::{cmp::Reverse, collections::BinaryHeap, fs, path::Path};

fn short(value: &str, n: usize) -> String {
    let mut chars = value.chars();
    let mut out: String = chars.by_ref().take(n).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn summary(directory: &Path, id: &str) -> Option<Value> {
    let item = Manifest::read(directory, id).ok()?;
    let when = records::local_time(
        &directory
            .join(format!("{id}.json"))
            .symlink_metadata()
            .ok()?,
    )?;
    let left = item.total - item.completed;
    let name = short(Path::new(&item.first).file_name()?.to_str()?, 100);
    let problem = item.blocked();
    let mut warning = problem
        .unwrap_or("仅在你确认后继续，发送前会重新校验源文件和 SSH 目标。")
        .to_owned();
    if !item.publishing.is_empty() {
        warning.push_str(&format!(" 待核对路径：{}", short(&item.publishing, 300)));
    }
    if item.completed > 0 {
        warning.push_str(" 已送达的项目可能尚未写入收发历史，请勿重复发送。");
        if !item.last_published.is_empty() {
            warning.push_str(&format!(
                " 最近确认路径：{}",
                short(&item.last_published, 300)
            ));
        }
    }
    Some(json!({
        "recoveryId":id,"revision":item.revision().ok()?,"deviceId":item.device,
        "direction":"out","target":short(&item.target,96),"when":when,
        "state":if problem.is_none() {"待恢复"} else {"需核对"},
        "detail":format!("已送达 {} / {} 项 · {}", item.completed, item.total, name),
        "firstName":name,"source":short(&item.first,420),"folder":short(&item.folder,300),
        "itemCount":left,"completedCount":item.completed,"canRecover":problem.is_none(),
        "warning":warning
    }))
}

pub(super) fn rows(root: &Path) -> Vec<Value> {
    const MAX: usize = 100;
    let dir = root.join("pending");
    if !dir
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir() && records::plain(&m))
    {
        return vec![];
    }
    let Ok(items) = fs::read_dir(&dir) else {
        return vec![];
    };
    let mut newest = BinaryHeap::new();
    let mut count = 0;
    for entry in items.flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".json"))
            .filter(|id| records::identifier(id))
        else {
            continue;
        };
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(time) = meta.modified() else { continue };
        if !meta.is_file()
            || !records::plain(&meta)
            || meta.len() > crate::recovery_format::META_LIMIT
        {
            continue;
        }
        if let Ok(lock) = open_lock(&dir, id, false) {
            if lock.try_lock_shared().is_err() {
                continue;
            }
            // Concurrent process launches may inherit the open file description
            // until exec. Release our probe explicitly before a user can claim.
            let _ = lock.unlock();
        }
        count += 1;
        newest.push(Reverse((time, id.to_owned())));
        if newest.len() > MAX {
            newest.pop();
        }
    }
    let mut budget = 255 * 1024;
    let mut out = Vec::new();
    for Reverse((_, id)) in newest.into_sorted_vec() {
        let Some(item) = summary(&dir, &id) else {
            continue;
        };
        let size = item.to_string().len() + 1;
        if size > budget {
            break;
        }
        budget -= size;
        out.push(item);
    }
    let extra = count - out.len();
    if extra > 0
        && let Some(first) = out.first_mut()
    {
        first["moreCount"] = json!(extra);
        first["warning"] = json!(format!(
            "{} 另有 {extra} 条记录，处理当前记录后可继续查看。",
            first["warning"].as_str().unwrap_or("")
        ));
    }
    out
}
