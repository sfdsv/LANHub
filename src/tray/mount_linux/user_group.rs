//! Narrow exception for existing 0775 directories on user-private-group
//! systems. The default mount tree and application state never use it.
use super::uid;
use anyhow::{Context, Result, ensure};
use std::{fs, os::unix::fs::MetadataExt, path::Path, process::Command};

fn private_group(passwd: &str, groups: &str, id: u32) -> bool {
    let id = id.to_string();
    let mut users = passwd
        .lines()
        .map(|s| s.split(':').collect::<Vec<_>>())
        .filter(|f| f.get(3) == Some(&id.as_str()));
    let Some(user) = users.next() else {
        return false;
    };
    if user[2] != id || users.next().is_some() {
        return false;
    }
    let mut matching = groups
        .lines()
        .map(|s| s.split(':').collect::<Vec<_>>())
        .filter(|f| f.get(2) == Some(&id.as_str()));
    let Some(group) = matching.next() else {
        return false;
    };
    group.len() == 4
        && group[0] == user[0]
        && matching.next().is_none()
        && (group[3].is_empty() || group[3] == user[0])
}

fn accounts(db: &str, config: &str) -> Result<String> {
    // Directory services may disable enumeration, hiding other members.
    let sources = config
        .lines()
        .filter_map(|s| s.split_once(':'))
        .find(|(key, _)| key.trim() == db)
        .context("无法确认账号来源")?
        .1;
    let sources = sources.split_whitespace().collect::<Vec<_>>();
    ensure!(
        sources == ["files"] || sources == ["files", "systemd"],
        "无法确认本地用户组"
    );
    let out = Command::new("/usr/bin/getent").arg(db).output()?;
    ensure!(out.status.success(), "无法核对本地用户组");
    Ok(String::from_utf8(out.stdout)?)
}

pub(super) fn check(path: &Path) -> Result<(u64, u64)> {
    let id = uid();
    let initial = path.symlink_metadata()?;
    ensure!(
        initial.mode() & 0o7777 == 0o775 && initial.uid() == id && initial.gid() == id,
        "需要本人所有的空目录"
    );
    let config = fs::read_to_string("/etc/nsswitch.conf")?;
    ensure!(
        private_group(
            &accounts("passwd", &config)?,
            &accounts("group", &config)?,
            id
        ),
        "目录允许其他用户写入"
    );
    for dir in path.ancestors() {
        let meta = dir.symlink_metadata()?;
        ensure!(
            meta.is_dir() && (meta.uid() == id || meta.uid() == 0),
            "路径所有者异常"
        );
        if meta.mode() & 0o022 == 0 {
            continue;
        }
        ensure!(
            meta.uid() == id && meta.gid() == id && meta.mode() & 0o7777 == 0o775,
            "目录允许其他用户写入"
        );
        let acl = Command::new("/usr/bin/getfacl")
            .env_remove("POSIXLY_CORRECT")
            .args(["-cpn", "--"])
            .arg(dir)
            .output()?;
        ensure!(
            acl.status.success()
                && String::from_utf8(acl.stdout)?.trim() == "user::rwx\ngroup::rwx\nother::r-x",
            "请使用没有扩展访问权限的空目录"
        );
    }
    Ok((initial.dev(), initial.ino()))
}

#[cfg(test)]
#[test]
fn excludes_shared_and_ambiguous_groups() {
    let user = "one:x:1000:1000::/home/one:/bin/sh";
    let group = "one:x:1000:";
    assert!(private_group(user, group, 1000));
    assert!(!private_group(user, "staff:x:1000:", 1000));
    assert!(!private_group(user, "one:x:1000:two", 1000));
    assert!(!private_group(
        &format!("{user}\ntwo:x:1001:1000:"),
        group,
        1000
    ));
    assert!(!private_group(
        user,
        &format!("{group}\nother:x:1000:"),
        1000
    ));
}
