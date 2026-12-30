//! Revalidate every operation against the live mount inventory. A renderer
//! cannot turn a file manager request into opening an arbitrary path.
#[path = "mount_history.rs"]
mod history;
#[path = "share_state.rs"]
mod share_state;
#[cfg(target_os = "macos")]
#[path = "smb_macos.rs"]
mod smb;
#[cfg(target_os = "linux")]
#[path = "smb_linux.rs"]
pub(crate) mod smb;
#[cfg(windows)]
#[path = "smb_windows.rs"]
mod smb;

use crate::{config, mount_platform, records, sftp, ssh_setup, viewer};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Share {
    source: String,
    target: String,
    identity: String,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Protocol {
    #[default]
    Sshfs,
    Smb,
}

impl Protocol {
    fn is_sshfs(&self) -> bool {
        *self == Self::Sshfs
    }
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Spec {
    #[serde(default, skip_serializing_if = "Protocol::is_sshfs")]
    protocol: Protocol,
    alias: String,
    remote: String,
    target: String,
}

impl Spec {
    fn validate(&self) -> Result<()> {
        match self.protocol {
            Protocol::Sshfs => validate(&self.alias, &self.remote)?,
            Protocol::Smb => validate_share(&self.alias, &self.remote)?,
        }
        self.check_target()
    }

    fn check_target(&self) -> Result<()> {
        #[cfg(windows)]
        ensure!(
            matches!(self.target.as_bytes(), [b'D'..=b'Z', b':']),
            "请选择空闲盘符"
        );
        #[cfg(unix)]
        if self.protocol == Protocol::Smb {
            ensure!(
                self.target == format!("smb://{}/{}", self.alias, self.remote),
                "SMB 地址与共享名不符"
            );
            return Ok(());
        }
        #[cfg(unix)]
        ensure!(
            self.target.len() <= 4096
                && self.target.starts_with('/')
                && std::path::Path::new(&self.target).parent().is_some()
                && !self.target.split('/').any(|p| matches!(p, "." | ".."))
                && records::printable(&self.target),
            "请选择本机绝对目录"
        );
        Ok(())
    }
}

fn status() -> Result<Value> {
    let mut live = mount_platform::status()?;
    live["windows"] = cfg!(windows).into();
    live["home"] = json!(config::home()?);
    share_state::attach(&mut live);
    history::attach(&mut live);
    Ok(live)
}

/// A server and a single share name are data, never a URL with userinfo,
/// provider name, arbitrary UNC device path or shell expression.
fn validate_share(host: &str, share: &str) -> Result<()> {
    let numeric = host.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    ensure!(
        !host.is_empty()
            && host.len() <= 253
            && !matches!(
                host.to_ascii_lowercase().as_str(),
                "sshfs" | "sshfs.r" | "sshfs.k" | "sshfs.kr" | "sshfs-win"
            )
            && if numeric {
                host.parse::<std::net::Ipv4Addr>().is_ok()
            } else {
                host.split('.').all(|part| {
                    !part.is_empty()
                        && part.len() <= 63
                        && !part.starts_with('-')
                        && !part.ends_with('-')
                        && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
            },
        "SMB 服务器请填写 DNS 名称或 IPv4 地址"
    );
    ensure!(
        !share.is_empty()
            && share.encode_utf16().count() <= 80
            && records::printable(share)
            && share.trim() == share
            && !share.ends_with('.')
            && !share.contains(['\\', '/', ':', '?', '*', '"', '<', '>', '|']),
        "请填写单个 SMB 共享名，不含目录路径"
    );
    Ok(())
}

fn validate(alias: &str, remote: &str) -> Result<()> {
    sftp::validate_target(&json!({"host":alias}))?;
    ensure!(
        !alias.contains([':', '%']) && alias.len() <= 255,
        "SSH 别名无效"
    );
    ensure!(
        (remote == "~" || remote.starts_with('/'))
            && remote.len() <= 4096
            && records::printable(remote)
            && !remote.contains([',', '\\', '"'])
            && !remote.split('/').any(|s| matches!(s, "." | "..")),
        "请选择远端主目录 ~ 或绝对路径"
    );
    Ok(())
}

fn owned<'a>(live: &'a Value, source: &str, target: &str) -> Option<&'a Value> {
    live["mounts"].as_array()?.iter().find(|row| {
        row["protocol"] != "smb"
            && row["owned"] == true
            && row["source"] == source
            && row["target"] == target
    })
}

fn inspect_endpoint(alias: &str, expected: &str, endpoint: &str) -> Result<Value> {
    ensure!(
        expected == format!("{:x}", Sha256::digest(endpoint.as_bytes())),
        "SSH 别名对应的主机、用户或端口已变化。已停止分析，请核对后重新挂载。"
    );
    let (user, address) = endpoint.split_once('@').context("用户信息无效")?;
    let (host, port) = address.rsplit_once(':').context("主机信息无效")?;
    Ok(json!({"alias":alias, "host":host, "user":user, "port":port.parse::<u16>()?}))
}

/// Resolve on demand, and compare with the actual mount, never with a
/// renderer-provided endpoint or an unrelated mount of the same alias.
fn inspect(source: &str, target: &str, instance: &str) -> Result<Value> {
    let live = mount_platform::status()?;
    let entry = owned(&live, source, target)
        .filter(|m| m["instance"] == instance)
        .context("挂载已变更，请刷新列表")?;
    let (alias, remote) = source.split_once(':').context("挂载来源无效")?;
    validate(alias, remote)?;
    let expected = match entry["endpointDigest"].as_str() {
        Some(digest) => digest.to_owned(),
        None => history::legacy_digest(&Spec {
            protocol: Protocol::Sshfs,
            alias: alias.into(),
            remote: remote.into(),
            target: target.into(),
        })?,
    };
    ensure!(
        sftp::aliases()?.iter().any(|value| value == alias),
        "SSH 别名已移除"
    );
    inspect_endpoint(alias, &expected, &sftp::resolve(&json!({"host":alias}))?)
}

/// Resolve only in response to an explicit mount click. A saved alias is a
/// convenience, never permission to reuse it for a different SSH endpoint.
fn mount(mut spec: Spec, previous: Option<&str>) -> Result<Value> {
    if spec.protocol == Protocol::Smb {
        spec.alias.make_ascii_lowercase();
        #[cfg(unix)]
        if spec.target.is_empty() {
            spec.target = format!("smb://{}/{}", spec.alias, spec.remote);
        }
        spec.validate()?;
        share_state::connect(&spec)?;
        return finish(spec, None);
    }
    spec.validate()?;
    ensure!(
        sftp::aliases()?.contains(&spec.alias),
        "SSH 别名已移除，请选择「修改后挂载」重新指定主机"
    );
    let endpoint = sftp::resolve(&json!({"host":spec.alias}))?;
    let digest = format!("{:x}", Sha256::digest(endpoint.as_bytes()));
    if let Some(saved) = previous {
        ensure!(
            saved == digest,
            "SSH 别名对应的主机、用户或端口已变化，请核对后选择「修改后挂载」"
        );
    }
    ssh_setup::check(&json!({"alias":spec.alias}))?;
    mount_platform::mount(&spec.alias, &spec.remote, &spec.target, &digest)?;
    finish(spec, Some(digest))
}

fn finish(spec: Spec, digest: Option<String>) -> Result<Value> {
    let recorded = history::remember(spec, digest);
    let mut live = status()?;
    if recorded.is_err() {
        live["historyWarning"] = "目录已挂载，历史未能保存。请检查应用目录权限及历史文件。".into();
    }
    Ok(live)
}

pub fn request(req: &Value) -> Result<Value> {
    let field = |key: &str| {
        req[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("缺少挂载参数")
    };
    match req["op"].as_str() {
        Some("sshMountStatus") => return status(),
        Some("sshMountInspect") => {
            return inspect(field("source")?, field("target")?, field("instance")?);
        }
        Some("sshMount") => {
            return mount(
                serde_json::from_value(req.clone()).context("缺少挂载参数")?,
                None,
            );
        }
        Some("sshRemount") => {
            let entry = history::lookup(field("historyId")?)?;
            if entry.spec.protocol == Protocol::Smb {
                return mount(entry.spec, None);
            }
            let digest = entry
                .endpoint_digest
                .as_deref()
                .context("缺少原主机信息，请核对后选择「修改后挂载」")?;
            return mount(entry.spec, Some(digest));
        }
        Some("sshMountForget") => history::forget(field("historyId")?)?,
        Some(op @ ("sshUnmount" | "sshMountOpen")) if req["protocol"] == "smb" => {
            share_state::manage(field("source")?, field("target")?, op == "sshUnmount")?;
        }
        Some("sshUnmount") => mount_platform::unmount(field("source")?, field("target")?)?,
        Some("sshMountOpen") => {
            let (source, target) = (field("source")?, field("target")?);
            let live = status()?;
            ensure!(
                owned(&live, source, target).is_some(),
                "挂载已变更或不属于当前 LANHub，请刷新"
            );
            #[cfg(windows)]
            viewer::open_mount(target)?;
            #[cfg(unix)]
            viewer::open_dir(std::path::Path::new(target))?;
            return Ok(live);
        }
        _ => bail!("未知挂载操作"),
    }
    status()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smb_accepts_share_roots_but_no_credentials_or_paths() {
        for host in ["studio", "backup.office.test", "192.0.2.7"] {
            assert!(validate_share(host, "测试 Démo").is_ok());
        }
        for host in [
            "",
            "10.1",
            "guest@office",
            "server:445",
            "smb://server",
            "sshfs.kr",
            "-sn",
            "a..b",
        ] {
            assert!(validate_share(host, "share").is_err());
        }
        for name in [
            "",
            "share/child",
            "a\\file",
            "x:",
            ".",
            "..",
            "abc\n",
            " space",
        ] {
            assert!(validate_share("nas", name).is_err());
        }
    }

    #[test]
    fn only_exact_owned_mounts_can_open() {
        let live = json!({"mounts":[{"source":"lab:~","target":"/home/test","owned":true},
            {"source":"lab:~","target":"/etc","owned":false}]});
        assert!(owned(&live, "lab:~", "/home/test").is_some());
        assert!(owned(&live, "lab:/other", "/home/test").is_none());
        assert!(owned(&live, "lab:~", "/etc").is_none());
        assert!(owned(&live, "lab:~", "/home/test/../etc").is_none());
    }

    #[test]
    fn analysis_stays_with_original_user_host_and_port() {
        let id = "lab@2001:db8::1:2222";
        let expected = format!("{:x}", Sha256::digest(id));
        assert_eq!(
            inspect_endpoint("desk", &expected, id).unwrap(),
            json!({"alias":"desk","user":"lab","host":"2001:db8::1","port":2222})
        );
        for other in [
            "lab@2001:db8::1:22",
            "new@2001:db8::1:2222",
            "lab@other:2222",
        ] {
            assert!(inspect_endpoint("desk", &expected, other).is_err());
        }
    }

    #[test]
    fn reject_option_and_invalid_paths_before_login() {
        for path in ["~", "/", "/D:/测试 文件"] {
            validate("lab-1", path).unwrap();
        }
        for path in ["../x", "/etc/../x", "/x,allow_other", "/x\n", "x"] {
            assert!(validate("lab-1", path).is_err());
        }
        for name in ["-o", "lab:x", "%h", "host\n"] {
            assert!(validate(name, "~").is_err());
        }
    }
}
