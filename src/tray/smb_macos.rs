use super::Share;
use crate::mount_platform;
use anyhow::{Result, bail, ensure};
use std::{process::Command, time::Duration};
pub(super) fn list() -> Result<Vec<Share>> {
    Ok(mount_platform::volumes()?
        .into_iter()
        .filter(|v| v.kind == "smbfs")
        .filter_map(|v| {
            let raw = v.source.strip_prefix("//")?;
            let (server, share) = raw.split_once('/')?;
            let host = server.rsplit('@').next()?;
            Some(Share {
                source: format!("smb://{host}/{share}"),
                target: v.target,
                identity: v.identity,
            })
        })
        .collect())
}
pub(super) fn mount(host: &str, share: &str, _target: &str) -> Result<Share> {
    let name: String = share
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let url = format!("smb://{host}/{name}");
    let matches = |s: &Share| {
        s.source.eq_ignore_ascii_case(&url)
            || s.source
                .eq_ignore_ascii_case(&format!("smb://{host}/{share}"))
    };
    ensure!(!list()?.iter().any(matches), "该共享已挂载");
    ensure!(
        Command::new("/usr/bin/open").arg(&url).status()?.success(),
        "无法启动 Finder"
    );
    for _ in 0..120 {
        if let Some(row) = list()?.into_iter().find(matches) {
            return Ok(row);
        }
        std::thread::sleep(Duration::from_millis(250))
    }
    bail!("未确认挂载，请检查 Finder 登录提示")
}
pub(super) fn open(s: &Share) -> Result<()> {
    crate::viewer::open_dir(std::path::Path::new(&s.target))
}
pub(super) fn unmount(s: &Share) -> Result<()> {
    mount_platform::eject(&s.target)
}
