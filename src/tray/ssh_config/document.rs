//! Only the verified final block is writable. Manual bytes are never decoded
//! for editing, reformatted, or placed inside a generated Host/Match section.
use super::{Entry, validate_alias};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

const START: &str = "# >>> LANHub SSH v1 ";
const END: &str = "# <<< LANHub SSH v1";
const MODIFIED: &str = "SSH 受管区已被手动修改或移动，请检查 ~/.ssh/config。已保留原文件";
const DEFAULT_KEYS: [&str; 5] = [
    "id_rsa",
    "id_ecdsa",
    "id_ecdsa_sk",
    "id_ed25519",
    "id_ed25519_sk",
];

pub(super) struct Document<'a> {
    pub original: &'a [u8],
    pub entries: Vec<Entry>,
    newline: &'static str,
}

fn newline(bytes: &[u8]) -> &'static str {
    match bytes.iter().position(|&b| b == b'\n') {
        Some(i) if i > 0 && bytes[i - 1] == b'\r' => "\r\n",
        None if cfg!(windows) => "\r\n",
        _ => "\n",
    }
}

impl<'a> Document<'a> {
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        ensure!(!bytes.contains(&0), "SSH 配置编码不受支持，未改动原文件");
        let mut offset = 0;
        let mut begin = None;
        let mut ends = 0;
        for line in bytes.split_inclusive(|&c| c == b'\n') {
            if line.starts_with(b"# >>> LANHub SSH") {
                ensure!(begin.replace(offset).is_none(), MODIFIED);
            }
            if line.starts_with(b"# <<< LANHub SSH") {
                ends += 1;
            }
            offset += line.len();
        }
        let Some(begin) = begin else {
            ensure!(ends == 0, MODIFIED);
            return Ok(Self {
                original: bytes,
                entries: vec![],
                newline: newline(bytes),
            });
        };
        ensure!(ends == 1, MODIFIED);
        let suffix = &bytes[begin..];
        let nl = newline(suffix);
        let mut lines = std::str::from_utf8(suffix).context(MODIFIED)?.lines();
        let header = lines
            .next()
            .and_then(|s| s.strip_prefix(START))
            .context(MODIFIED)?;
        let original = if header.starts_with("1 ") {
            bytes[..begin]
                .strip_suffix(nl.as_bytes())
                .context(MODIFIED)?
        } else {
            &bytes[..begin]
        };
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        while let Some(line) = lines.next() {
            let Some(alias) = line.strip_prefix("Host ") else {
                continue;
            };
            validate_alias(alias).context(MODIFIED)?;
            ensure!(seen.insert(alias.to_ascii_lowercase()), MODIFIED);
            let mut field = |key: &str| {
                lines
                    .next()
                    .and_then(|s| s.strip_prefix(key))
                    .context(MODIFIED)
            };
            ensure!(field("Match originalhost ")? == alias, MODIFIED);
            let entry = Entry {
                alias: alias.into(),
                host: field("    HostName ")?.into(),
                user: field("    User ")?.into(),
                port: field("    Port ")?.parse().context(MODIFIED)?,
            };
            entry.validate().context(MODIFIED)?;
            entries.push(entry);
        }
        let doc = Self {
            original,
            entries,
            newline: nl,
        };
        // Rebuilding also checks spacing, the separator flag, all authentication
        // directives and the checksum. Reject trailing user edits rather than
        // allowing the last generated Match to change their scope.
        ensure!(!doc.entries.is_empty() && doc.render() == bytes, MODIFIED);
        Ok(doc)
    }

    pub fn render(&self) -> Vec<u8> {
        let mut output = self.original.to_owned();
        if self.entries.is_empty() {
            return output;
        }
        let nl = self.newline;
        let sep = !output.is_empty() && !output.ends_with(b"\n");
        if sep {
            output.extend(nl.as_bytes());
        }
        let mut body = String::new();
        for Entry {
            alias,
            host,
            user,
            port,
        } in &self.entries
        {
            // Expose a normal Host alias but only bind it to the initial target,
            // including on OpenSSH's second pass after hostname canonicalization.
            body.push_str(&format!("Host {alias}{nl}Match originalhost {alias}{nl}    HostName {host}{nl}    User {user}{nl}    Port {port}{nl}    IdentityFile ~/.ssh/lanhub/{alias}/id_ed25519{nl}"));
            // Any explicit IdentityFile suppresses OpenSSH's built-in list.
            for key in DEFAULT_KEYS {
                body.push_str(&format!("    IdentityFile ~/.ssh/{key}{nl}"));
            }
        }
        let hash = Sha256::new()
            .chain_update([sep as u8])
            .chain_update(body.as_bytes())
            .finalize();
        output.extend(format!("{START}{} {hash:x}{nl}{body}{END}{nl}", sep as u8).as_bytes());
        output
    }
}
