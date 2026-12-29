//! A dedicated local grant pins one paired identity, independently of clipboard settings.
use crate::records;
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub(crate) const GRANT: &str = "input-share.json";

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Grant {
    pub(crate) device_id: String,
    pub(crate) cert: String,
    pub(crate) role: String,
    pub(crate) endpoint: String,
}

impl Grant {
    pub(crate) fn paired(root: &Path, id: &str) -> Result<Self> {
        ensure!(records::identifier(id), "无效的设备编号");
        let cfg =
            records::document(&root.join("devices.json"), 16 << 20).context("无法读取设备列表")?;
        Self::from_config(&cfg, id)
    }

    pub(super) fn from_config(cfg: &serde_json::Value, id: &str) -> Result<Self> {
        let mut matches = cfg["devices"]
            .as_array()
            .context("设备列表无效")?
            .iter()
            .filter(|d| d["id"] == id);
        let d = matches.next().context("设备已删除")?;
        ensure!(matches.next().is_none(), "设备编号重复");
        let cert = d["cert"].as_str().context("请先配对")?;
        let role = d["role"].as_str().context("配对角色无效")?;
        let endpoint = d["endpoint"].as_str().context("配对地址无效")?;
        ensure!(
            (1..=32768).contains(&cert.len())
                && STANDARD.decode(cert).is_ok()
                && matches!(role, "listen" | "connect")
                && endpoint.parse::<std::net::SocketAddr>().is_ok(),
            "请先完成设备配对"
        );
        Ok(Self {
            device_id: id.into(),
            cert: cert.into(),
            role: role.into(),
            endpoint: endpoint.into(),
        })
    }

    pub(super) fn read(root: &Path) -> Result<Self> {
        let path = root.join(GRANT);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let m = path.symlink_metadata()?;
            // SAFETY: geteuid takes no arguments.
            ensure!(m.mode() & 0o077 == 0 && m.uid() == unsafe { libc::geteuid() });
        }
        Ok(serde_json::from_value(records::document(&path, 65536)?)?)
    }

    pub(crate) fn load(root: &Path) -> Result<Self> {
        let grant = Self::read(root)?;
        ensure!(grant == Self::paired(root, &grant.device_id)?);
        Ok(grant)
    }
}
