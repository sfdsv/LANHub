//! Temporary SMB mappings for the worker's Windows logon session.
//! Inventory reads provider and DOS-device metadata without opening the share.
#[path = "smb_windows/api.rs"]
mod api;

use super::Share;
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Only accept ordinary share roots. In particular never reinterpret an SSHFS
/// provider path, a WebDAV authority, or an extended Windows device path as SMB.
fn source(unc: &str) -> Option<String> {
    let (host, share) = unc.strip_prefix(r"\\")?.split_once('\\')?;
    if [host, share].iter().any(|s| {
        s.is_empty()
            || s.trim() != *s
            || s.ends_with('.')
            || s.contains(['/', '\\', ':', '?', '*', '"', '<', '>', '|'])
            || s.chars().any(char::is_control)
    }) || host.contains(['@', ' '])
        || matches!(
            host.to_ascii_lowercase().as_str(),
            "sshfs" | "sshfs.r" | "sshfs.k" | "sshfs.kr" | "sshfs-win"
        )
    {
        return None;
    }
    Some(format!("//{host}/{share}"))
}

/// WNet has no generation number for a mapping. Bind the DOS device and
/// both endpoints to a single logon, including its timestamp across boots.
fn identity(session: &[u8], device: &str, target: &str, source: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(session);
    for field in [device, target, source] {
        hash.update([0]);
        hash.update(field.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

pub(super) fn list() -> Result<Vec<Share>> {
    inventory(None)
}

/// A control operation checks its drive last, without doing potentially slow
/// provider lookups on unrelated drives between that check and the operation.
fn inventory(only: Option<&str>) -> Result<Vec<Share>> {
    let mut rows = BTreeMap::new();
    let disks = api::connected()?;
    if disks.is_empty() {
        return Ok(Vec::new());
    }
    let session = api::session()?;
    for (target, unc) in disks {
        if only.is_some_and(|letter| letter != target) {
            continue;
        }
        let Some(source) = source(&unc) else {
            continue;
        };
        let Some(device) = api::current(&target, &unc) else {
            continue;
        };
        let identity = identity(&session, &device, &target, &source);
        let item = Share {
            source,
            target: target.clone(),
            identity,
        };
        ensure!(
            rows.insert(target, item).is_none(),
            "SMB 盘符有冲突，请刷新"
        );
    }
    Ok(rows.into_values().collect())
}

pub(super) fn mount(host: &str, share: &str, target: &str) -> Result<Share> {
    ensure!(
        matches!(target.as_bytes(), [b'D'..=b'Z', b':']),
        "请选择空闲盘符"
    );
    let unc = format!(r"\\{host}\{share}");
    let requested = source(&unc).context("SMB 共享名称无效")?;
    api::session()?;
    api::connect(&unc, target)?;

    // A competing process may have changed the letter during the credential
    // prompt. Do not tear down a drive that we have not positively identified.
    let warning = "Windows 已执行映射，但无法核验归属，请在资源管理器中核对盘符";
    inventory(Some(target))
        .context(warning)?
        .into_iter()
        .find(|item| item.target == target && item.source.eq_ignore_ascii_case(&requested))
        .context(warning)
}

fn recheck(item: &Share) -> Result<()> {
    ensure!(
        matches!(item.target.as_bytes(), [b'D'..=b'Z', b':'])
            && inventory(Some(&item.target))?.contains(item),
        "SMB 映射已变化，请刷新"
    );
    Ok(())
}

pub(super) fn unmount(item: &Share) -> Result<()> {
    recheck(item)?;
    api::disconnect(&item.target)
}

pub(super) fn open(item: &Share) -> Result<()> {
    recheck(item)?;
    crate::viewer::open_mount(&item.target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_unc_share_roots() {
        assert_eq!(source(r"\\lab\数据 1").as_deref(), Some("//lab/数据 1"));
        assert_eq!(source(r"\\192.0.2.1\D$").as_deref(), Some("//192.0.2.1/D$"));
        for name in [
            r"\\SSHFS.KR\user@lab",
            r"\\sshfs\host",
            r"\\server@SSL\DavWWWRoot",
            r"\\?\UNC\lab",
            r"\\.\share",
            r"\\lab\..",
            r"\\lab\",
            r"\\lab\share\folder",
            r"\\lab\share/folder",
            r"\\lab\X:",
            "\\\\lab\\share\0other",
        ] {
            assert!(source(name).is_none());
        }
    }

    #[test]
    fn session_device_and_both_endpoints_must_match() {
        let original = identity(b"session", "device", "X:", "//lab/data");
        assert_ne!(original, identity(b"other", "device", "X:", "//lab/data"));
        assert_ne!(original, identity(b"session", "new", "X:", "//lab/data"));
        assert_ne!(original, identity(b"session", "device", "Y:", "//lab/data"));
        assert_ne!(original, identity(b"session", "device", "X:", "//lab/alt"));
    }
}
