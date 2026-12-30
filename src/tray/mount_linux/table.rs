//! Inspect kernel mount identities without touching SSHFS directories, which
//! may be blocked on a disconnected network. Never trust a mount path alone.
use super::{PREFIX, uid};
use crate::records;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Mount {
    id: u64,
    device: String,
    pub target: String,
    pub source: String,
    pub sshfs: bool,
    private_root: bool,
}

pub(super) struct Table {
    pub boot: String,
    pub mounts: Vec<Mount>,
}

/// Bind the random kernel label to the displayed source. A stale or edited
/// record cannot silently substitute another SSH alias or remote path.
pub(super) fn label(nonce: &str, source: &str, target: &str) -> String {
    let hash = Sha256::new()
        .chain_update(nonce)
        .chain_update(source)
        .chain_update([0])
        .chain_update(target)
        .finalize();
    format!("{hash:x}")[..32].to_owned()
}

/// mountinfo encodes whitespace and backslashes as octal byte escapes.
/// Decode once so a literal "\040" in a filename never becomes a space.
fn unescape(field: &str) -> String {
    let mut result = Vec::with_capacity(field.len());
    let mut data = field.as_bytes();
    while let Some((&first, rest)) = data.split_first() {
        if first == b'\\'
            && rest.len() >= 3
            && let Some(byte) = match &rest[..3] {
                b"040" => Some(b' '),
                b"011" => Some(b'\t'),
                b"012" => Some(b'\n'),
                b"134" => Some(b'\\'),
                _ => None,
            }
        {
            result.push(byte);
            data = &rest[3..];
        } else {
            result.push(first);
            data = rest;
        }
    }
    String::from_utf8_lossy(&result).into_owned()
}

impl Table {
    pub fn read() -> Result<Self> {
        let mountinfo = fs::read("/proc/self/mountinfo").context("无法读取系统挂载信息")?;
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        Self::parse(&String::from_utf8_lossy(&mountinfo), boot.trim())
    }

    pub fn parse(text: &str, boot: &str) -> Result<Self> {
        ensure!(!boot.is_empty(), "缺少系统启动标识");
        let owner = format!("user_id={}", uid());
        let mut mounts = Vec::new();
        for line in text.lines() {
            let (left, right) = line.split_once(" - ").context("挂载信息格式无效")?;
            let before: Vec<_> = left.split_ascii_whitespace().collect();
            let after: Vec<_> = right.split_ascii_whitespace().collect();
            ensure!(before.len() >= 6 && after.len() >= 3, "挂载信息不完整");
            let source = unescape(after[1]);
            let sshfs =
                after[0] == "fuse.sshfs" || (after[0] == "fuse" && source.starts_with("sshfs#"));
            let private_root = before[3] == "/"
                && after[2].split(',').any(|s| s == owner)
                && !after[2]
                    .split(',')
                    .any(|s| matches!(s, "allow_other" | "allow_root"));
            mounts.push(Mount {
                id: before[0].parse()?,
                device: before[2].into(),
                target: unescape(before[4]),
                source,
                sshfs,
                private_root,
            });
        }
        ensure!(!mounts.is_empty(), "无法判断现有挂载");
        Ok(Self {
            boot: boot.into(),
            mounts,
        })
    }

    pub fn ensure_free(&self, target: &Path) -> Result<()> {
        for mount in &self.mounts {
            let path = Path::new(&mount.target);
            ensure!(!path.starts_with(target), "目录已有挂载或包含挂载点");
            ensure!(
                !mount.sshfs || !target.starts_with(path),
                "不能在其他 SSHFS 挂载中创建挂载点"
            );
        }
        Ok(())
    }

    /// Refuse a hidden or stacked mount. A plain fusermount -u must never
    /// detach a different filesystem mounted in the same location.
    pub fn unique(&self, target: &str) -> Option<&Mount> {
        let mut matching = self.mounts.iter().filter(|m| m.target == target);
        let first = matching.next()?;
        matching.next().is_none().then_some(first)
    }

    pub fn owned<'a>(&self, m: &Mount, record: &'a Value) -> Option<&'a str> {
        let source = record["source"].as_str()?;
        let nonce = record["nonce"].as_str()?;
        let mut expected = m.record(&self.boot, source, nonce);
        // Legacy records contained only the kernel identity. Endpoint metadata
        // is optional so an active mount survives an application upgrade.
        if let Some(value) = record.get("endpointDigest") {
            let digest = value.as_str()?;
            if digest.len() != 64 || !digest.bytes().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            expected["endpointDigest"] = value.clone();
        }
        if self.unique(&m.target)? == m
            && records::identifier(nonce)
            && m.marker()? == label(nonce, source, &m.target)
            && records::printable(source)
            && record == &expected
        {
            Some(source)
        } else {
            None
        }
    }
}

impl Mount {
    pub fn marker(&self) -> Option<&str> {
        let tag = self.source.strip_prefix(PREFIX)?;
        (self.sshfs && self.private_root && records::identifier(tag)).then_some(tag)
    }
    pub fn record(&self, boot: &str, source: &str, nonce: &str) -> Value {
        json!({"v":1,"boot":boot,"mountId":self.id,"device":self.device,"uid":uid(),
            "marker":self.source,"target":self.target,"source":source,"nonce":nonce})
    }
}
