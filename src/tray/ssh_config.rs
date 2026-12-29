//! Manage only LANHub's SSH entries. Existing aliases remain importable, and
//! no operation adds a file-transfer grant, installs a key or connects to a peer.
#[path = "ssh_config/document.rs"]
mod document;
#[path = "ssh_config/storage.rs"]
mod storage;
#[cfg(test)]
#[path = "ssh_config/tests.rs"]
mod tests;

use crate::{config, records, sftp};
use anyhow::{Context, Result, ensure};
use document::Document;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    path::Path,
};

#[derive(Debug, PartialEq)]
struct Entry {
    alias: String,
    host: String,
    user: String,
    port: u16,
}

fn validate_alias(alias: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&alias.len())
            && !records::reserved(alias)
            && alias
                .as_bytes()
                .first()
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
            && alias
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
        "SSH 别名须为 1 至 64 位字母、数字、点、下划线或短横线，不能以点或短横线开头，不能使用保留文件名"
    );
    Ok(())
}

impl Entry {
    fn new(req: &Value) -> Result<Self> {
        let entry = Self {
            alias: req["alias"].as_str().context("请输入别名")?.into(),
            // ssh -G canonicalizes the DNS host to lowercase, but preserves User.
            host: req["host"]
                .as_str()
                .context("请输入主机地址")?
                .to_ascii_lowercase(),
            user: req["user"].as_str().context("请输入用户名")?.into(),
            port: req["port"]
                .as_u64()
                .and_then(|v| v.try_into().ok())
                .context("端口范围应为 1 至 65535")?,
        };
        entry.validate()?;
        Ok(entry)
    }

    fn validate(&self) -> Result<()> {
        validate_alias(&self.alias)?;
        ensure!(self.port != 0, "端口范围应为 1 至 65535");
        ensure!((1..=128).contains(&self.user.len()), "请输入 SSH 用户名");
        sftp::validate_target(&self.value())?;
        // Never treat a percent token in HostName as a hostname template.
        let name = self.host.strip_suffix('.').unwrap_or(&self.host);
        let dns = name.len() <= 253
            && name.split('.').all(|part| {
                (1..=63).contains(&part.len())
                    && !part.starts_with('-')
                    && !part.ends_with('-')
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            });
        ensure!(
            dns || self.host.parse::<IpAddr>().is_ok(),
            "请输入有效的主机名或 IP 地址"
        );
        Ok(())
    }

    fn value(&self) -> Value {
        json!({"alias":self.alias,"host":self.host,"user":self.user,"port":self.port,"managed":true})
    }

    /// Validate the effective target, not merely the generated directives:
    /// OpenSSH keeps the first applicable setting, including from a wildcard.
    fn verify(&self, staged: Option<&Path>) -> Result<()> {
        let actual = sftp::resolve_with_config(&json!({"host":self.alias}), staged)
            .context("无法用 ssh -G 检查 SSH 配置，请确认原文件及 Include 有效")?;
        ensure!(
            actual == format!("{}@{}:{}", self.user, self.host, self.port),
            "SSH 实际解析的主机、用户或端口与设置不符，请检查已有通配符、Match 和 Include 配置"
        );
        Ok(())
    }
}

fn manual_names(home: &Path, doc: &Document<'_>) -> Result<HashSet<String>> {
    Ok(sftp::aliases_from_config(home, doc.original)?
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect())
}

fn readonly(alias: &str) -> Value {
    json!({"alias":alias,"managed":false})
}

/// Never run Match exec or make a network request while rendering the list.
/// An invalid ownership marker only disables editing, not manual SSH imports.
pub fn list() -> Result<Value> {
    let home = config::home()?;
    let aliases = sftp::aliases()?;
    let bytes = storage::read(&home.join(".ssh/config")).ok().flatten();
    let mut rows = aliases.iter().map(|s| readonly(s)).collect::<Vec<_>>();
    if let Some(bytes) = bytes
        && let Ok(doc) = Document::parse(&bytes)
        && !doc.entries.is_empty()
    {
        let manual = manual_names(&home, &doc)?;
        let managed: HashMap<_, _> = doc.entries.iter().map(|e| (e.alias.as_str(), e)).collect();
        for (alias, row) in aliases.iter().zip(&mut rows) {
            if !manual.contains(&alias.to_ascii_lowercase())
                && let Some(entry) = managed.get(alias.as_str())
            {
                *row = entry.value();
            }
        }
    }
    Ok(Value::Array(rows))
}

/// Recheck the original SSH sources and effective destination before enrolling.
pub fn managed(alias: &str) -> Result<Value> {
    validate_alias(alias)?;
    let home = config::home()?;
    let path = home.join(".ssh/config");
    let raw = storage::read(&path)?.context("没有 SSH 配置")?;
    let document = Document::parse(&raw)?;
    let entry = document
        .entries
        .iter()
        .find(|e| e.alias == alias)
        .context("该别名不由 LANHub 管理")?;
    ensure!(
        !manual_names(&home, &document)?.contains(&alias.to_ascii_lowercase()),
        "SSH 手动配置存在同名别名"
    );
    entry.check_binding(&home)?;
    entry.verify(None)?;
    ensure!(
        storage::read(&path)?.as_ref() == Some(&raw),
        "SSH 配置已改变，请刷新后重试"
    );
    Ok(entry.value())
}

impl Entry {
    /// Re-adding a removed host must not silently repurpose its old identity.
    fn check_binding(&self, home: &Path) -> Result<()> {
        storage::check_identity(home, &self.alias)?;
        let dir = home.join(".ssh/lanhub").join(&self.alias);
        let marker = dir.join("target.json");
        match marker.symlink_metadata() {
            Ok(_) => ensure!(
                records::document(&marker, 4096)?
                    == json!({"host":self.host,"user":self.user,"port":self.port}),
                "该别名的专用密钥已绑定其他目标，请使用新别名"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                for name in ["id_ed25519", "id_ed25519.pub"] {
                    ensure!(
                        matches!(dir.join(name).symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
                        "发现未绑定的同名密钥，已保留，请使用新别名"
                    );
                }
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

/// Paused transfers and signed receipts also reference the device's alias.
fn require_unused(alias: &str) -> Result<()> {
    let devices = config::load()?;
    for d in devices["devices"].as_array().context("设备配置无效")? {
        ensure!(
            !d["host"]
                .as_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(alias)),
            "该别名正在「我的设备」中使用，请先更换设备的 SSH 目标或选择新别名"
        );
    }
    Ok(())
}

fn update(alias: &str, edit: bool, new: Option<Entry>) -> Result<()> {
    validate_alias(alias)?;
    let _guard = storage::lock()?;
    let home = config::home()?;
    let path = home.join(".ssh/config");
    let prior = storage::read(&path)?;
    let mut doc = Document::parse(prior.as_deref().unwrap_or_default())?;
    let manual = manual_names(&home, &doc)?;
    ensure!(
        !manual.contains(&alias.to_ascii_lowercase()),
        "SSH 手动配置中已存在此别名，不能覆盖"
    );
    let index = doc
        .entries
        .iter()
        .position(|e| e.alias.eq_ignore_ascii_case(alias));
    let same = if edit {
        let index = index.context("该 SSH 别名不由 LANHub 管理")?;
        ensure!(
            doc.entries[index].alias == alias,
            "不能修改已托管的 SSH 别名"
        );
        let old = doc.entries.remove(index);
        new.as_ref() == Some(&old)
    } else {
        ensure!(index.is_none(), "SSH 别名已存在");
        false
    };
    if let Some(entry) = &new {
        entry.check_binding(&home)?;
    }
    if same {
        return new.context("缺少 SSH 配置")?.verify(None);
    }
    require_unused(alias)?;
    let idx = index.unwrap_or(doc.entries.len());
    if let Some(entry) = new {
        doc.entries.insert(idx, entry);
    }
    let bytes = doc.render();
    storage::publish(&path, prior.as_deref(), &bytes, |temp| {
        if let Some(entry) = doc.entries.get(idx).filter(|entry| entry.alias == alias) {
            entry.verify(Some(temp))?;
            entry.check_binding(&home)?;
        }
        ensure!(
            !manual_names(&home, &doc)?.contains(&alias.to_ascii_lowercase()),
            "SSH Include 中新增了同名别名，请刷新后重试"
        );
        require_unused(alias)
    })
}

pub fn save(req: &Value) -> Result<Value> {
    let entry = Entry::new(req)?;
    let edit = req["edit"].as_bool().context("请指定新增或编辑 SSH 别名")?;
    let result = entry.value();
    let alias = entry.alias.clone();
    update(&alias, edit, Some(entry))?;
    Ok(result)
}

pub fn remove(alias: &str) -> Result<()> {
    update(alias, true, None)
}
