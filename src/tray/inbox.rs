//! Per-peer signed directory announcements. Local reads never initiate SSH.
use crate::{
    config, pair, records,
    sftp::{self, Sftp},
    viewer,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    rand::SystemRandom,
    signature::{self, KeyPair},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, thread};
const MAX: u64 = 16 * 1024;
const PREFIX: &[u8] = b"LANHub/inbox/v1\0";

struct Identity {
    fingerprint: String,
    public: Vec<u8>,
}
impl Identity {
    fn parse(der: &[u8]) -> Result<Self> {
        let (rest, cert) = x509_parser::parse_x509_certificate(der)
            .map_err(|_| anyhow::anyhow!("设备证书无效"))?;
        let point = &cert.public_key().subject_public_key.data;
        ensure!(
            rest.is_empty() && matches!(point.len(), 65 | 97) && point[0] == 4,
            "设备证书不支持目录签名"
        );
        Ok(Self {
            fingerprint: format!("{:x}", Sha256::digest(der)),
            public: point.to_vec(),
        })
    }
    fn peer(device: &Value) -> Result<Self> {
        let cert = device["cert"].as_str().context("尚未配对")?;
        ensure!(
            !cert.is_empty() && cert.len() <= MAX as usize,
            "请检查设备配对"
        );
        Self::parse(&STANDARD.decode(cert)?)
    }
    fn local() -> Result<Self> {
        Self::parse(&fs::read("device.der")?)
    }

    fn verify(&self, recipient: &Identity, mut record: Value) -> Result<String> {
        ensure!(
            self.fingerprint != recipient.fingerprint
                && record.as_object().is_some_and(|obj| obj.len() == 5)
                && record["v"].as_u64() == Some(1)
                && record["sender"] == self.fingerprint
                && record["recipient"] == recipient.fingerprint
                && record["path"].is_string(),
            "接收目录声明无效"
        );
        let sig = STANDARD.decode(record["signature"].as_str().context("目录声明缺少签名")?)?;
        record.as_object_mut().unwrap().remove("signature");
        let algorithm = if self.public.len() == 97 {
            &signature::ECDSA_P384_SHA256_ASN1
        } else {
            &signature::ECDSA_P256_SHA256_ASN1
        };
        signature::UnparsedPublicKey::new(algorithm, &self.public)
            .verify(&statement(&record)?, &sig)
            .map_err(|_| anyhow::anyhow!("目录声明签名无效"))?;
        Ok(record["path"].as_str().unwrap().to_owned())
    }
}

// Sorted, compact UTF-8 JSON is the original v1 wire encoding.
fn statement(fields: &Value) -> Result<Vec<u8>> {
    let mut data = PREFIX.to_vec();
    serde_json::to_writer(&mut data, fields)?;
    Ok(data)
}

fn previous(s: &mut Sftp, target: &str) -> Result<Option<Vec<u8>>> {
    let Some(meta) = s.lstat(target)? else {
        return Ok(None);
    };
    ensure!(
        meta.is_file() && (1..=MAX).contains(&meta.size),
        "原有接收目录声明无效，已保留"
    );
    let file = s.open_read(target)?;
    let mut buf = Vec::new();
    while buf.len() <= meta.size as usize {
        let chunk = s.read(&file, buf.len() as u64, meta.size as usize + 1 - buf.len())?;
        if chunk.is_empty() {
            break;
        }
        buf.extend(chunk);
    }
    s.close(&file)?;
    ensure!(buf.len() as u64 == meta.size, "原有目录声明已变化");
    Ok(Some(buf))
}

/// Older installations use P-384 with SHA-256 for the v1 document. Keep
/// that wire format and the original PKCS#8 identity during upgrades.
fn sign(sender: &Identity, pkcs8: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    if sender.public.len() == 97 {
        use p384::{
            ecdsa::{Signature, SigningKey, signature::hazmat::PrehashSigner},
            pkcs8::DecodePrivateKey,
        };
        let key =
            SigningKey::from_pkcs8_der(pkcs8).map_err(|_| anyhow::anyhow!("设备身份不可用"))?;
        ensure!(
            key.verifying_key().to_encoded_point(false).as_bytes() == sender.public,
            "设备身份不匹配"
        );
        let signature: Signature = key
            .sign_prehash(&Sha256::digest(data))
            .map_err(|_| anyhow::anyhow!("无法签署目录声明"))?;
        Ok(signature.to_der().as_bytes().to_vec())
    } else {
        let rng = SystemRandom::new();
        let key = signature::EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            pkcs8,
            &rng,
        )
        .map_err(|_| anyhow::anyhow!("设备身份不可用"))?;
        ensure!(sender.public == key.public_key().as_ref(), "设备身份不匹配");
        Ok(key
            .sign(&rng, data)
            .map_err(|_| anyhow::anyhow!("无法签署目录声明"))?
            .as_ref()
            .to_vec())
    }
}

// A slow SSH login may outlive an edit or unpair. Recheck before writing
// to the destination, in addition to suppressing stale controller results.
fn still_allowed(device: &Value) -> Result<()> {
    ensure!(
        config::find(&config::load()?, &device["id"])? == device,
        "设备或目录权限已变化"
    );
    Ok(())
}

fn publish(device: &Value) -> Result<()> {
    ensure!(device["send"] == true, "仅支持有发送权限的配对设备");
    sftp::validate_target(device)?;
    let sender = Identity::local()?;
    let recipient = Identity::peer(device)?;
    ensure!(
        sender.fingerprint != recipient.fingerprint,
        "设备身份不匹配"
    );
    still_allowed(device)?;
    let mut s = Sftp::connect(device)?;
    let receipts = s.folder(
        device["receipt_dir"]
            .as_str()
            .filter(|d| !d.is_empty())
            .context("未设置接收记录目录")?,
    )?;
    s.require_dir(&receipts)?;
    let target = format!(
        "{}/inbox-{}.json",
        receipts.trim_end_matches('/'),
        sender.fingerprint
    );
    let old = previous(&mut s, &target)?;
    let prior = old
        .as_ref()
        .map(|bytes| sender.verify(&recipient, serde_json::from_slice(bytes)?))
        .transpose()?;
    let path = s.folder(device["folder"].as_str().context("接收目录无效")?)?;
    still_allowed(device)?;
    s.mkdirs(&path)?;
    let mut fields =
        json!({"v":1,"sender":sender.fingerprint,"recipient":recipient.fingerprint,"path":path});
    let sig = sign(&sender, &fs::read("device.key")?, &statement(&fields)?)?;
    fields["signature"] = json!(STANDARD.encode(sig));
    sender.verify(&recipient, fields.clone())?;
    if prior.as_ref() == Some(&path) {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&fields)?;
    ensure!(bytes.len() <= MAX as usize, "接收目录路径过长");
    let temp = format!("{target}.{}.tmp", config::random_id()?);
    let file = s.open_new(&temp)?;
    let result = (|| -> Result<()> {
        s.write(&file, 0, &bytes)?;
        s.close(&file)?;
        ensure!(
            s.lstat(&temp)?
                .is_some_and(|a| a.is_file() && a.size == bytes.len() as u64),
            "接收目录声明写入不完整"
        );
        still_allowed(device)?;
        if old.is_none() {
            return s.rename(&temp, &target);
        }
        ensure!(previous(&mut s, &target)? == old, "接收目录声明已变化");
        if s.replace(&temp, &target).is_err() {
            // Windows SFTP may lack posix-rename. Only move the verified version.
            ensure!(previous(&mut s, &target)? == old, "接收目录声明已变化");
            let backup = format!("{temp}.old");
            s.rename(&target, &backup)?;
            if let Err(err) = s.rename(&temp, &target) {
                s.rename(&backup, &target)?;
                return Err(err);
            }
            s.remove(&backup)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = s.remove(&temp);
    }
    result
}

fn resolve(cfg: &Value) -> Result<Vec<Value>> {
    let local = Identity::local()?;
    let directory = viewer::receipts(false)?;
    let mut paths = Vec::<Value>::new();
    for d in cfg["devices"].as_array().context("设备列表无效")? {
        let Ok(peer) = Identity::peer(d) else {
            continue;
        };
        let file = directory.join(format!("inbox-{}.json", peer.fingerprint));
        if let Ok(record) = records::document(&file, MAX)
            && let Ok(raw) = peer.verify(&local, record)
            && let Some(path) = records::local_path(&raw, cfg!(windows))
            && viewer::check_destination(Path::new(&path)).is_ok_and(|m| m.is_dir())
            && !paths.iter().any(|r| r["path"] == path)
        {
            paths.push(json!({"deviceId":d["id"],"name":d["name"],"path":path}));
        }
    }
    Ok(paths)
}

pub fn locations(cfg: &Value) -> Result<Vec<Value>> {
    let mut paths = resolve(cfg).unwrap_or_default();
    if paths.is_empty() {
        paths.push(json!({"deviceId":"","name":"默认目录","path":config::home()?.join("LANHub")}));
    }
    Ok(paths)
}

/// Serialize announcements across edits. Rebuild the queue on change and
/// discard stale completion events. The tray owns the offline retry timer.
#[derive(Default)]
pub struct Publisher {
    pending: std::collections::VecDeque<Value>,
    running: Option<Value>,
    statuses: Value,
    dirty: bool,
}
impl Publisher {
    pub fn busy(&self) -> bool {
        self.running.is_some() || !self.pending.is_empty()
    }
    pub fn refresh(&mut self) {
        self.dirty = true
    }
    pub fn schedule(&mut self, cfg: &Value) {
        self.dirty = true;
        self.pending.clear();
        self.statuses = json!({});
        for d in cfg["devices"].as_array().unwrap() {
            let id = d["id"].as_str().unwrap();
            let allowed = d["send"] == true
                && d["cert"] != ""
                && d["receipt_dir"]
                    .as_str()
                    .is_some_and(|p| !p.trim().is_empty());
            self.statuses[id] = json!(if allowed { "同步中" } else { "" });
            if allowed {
                self.pending.push_back(d.clone());
            }
        }
    }
    pub fn completed(&mut self, cfg: &Value, success: bool) {
        if let Some(d) = self.running.take()
            && config::find(cfg, &d["id"]).ok() == Some(&d)
        {
            self.statuses[d["id"].as_str().unwrap()] = json!(if success {
                "目录已同步"
            } else {
                "待同步"
            });
            self.pending.retain(|v| v != &d);
            self.dirty = true;
        }
    }

    pub fn tick(&mut self, cfg: &Value, done: impl FnOnce(bool) + Send + 'static) -> Result<()> {
        if self.running.is_none()
            && let Some(d) = self.pending.front()
        {
            // Keep the pending item on a transient spawn error. The owner
            // schedules the next attempt alongside the status-file retry.
            let item = d.clone();
            thread::Builder::new().spawn(move || {
                done(std::panic::catch_unwind(|| publish(&item).is_ok()).unwrap_or(false));
            })?;
            self.running = self.pending.pop_front();
        }
        if !self.dirty {
            return Ok(());
        }
        let statuses = if let Some(states) = self.statuses.as_object() {
            if self.busy() || states.values().any(|s| s == "待同步") {
                config::put("inbox.pending", "")?;
            } else {
                let _ = fs::remove_file("inbox.pending");
            }
            self.statuses.clone()
        } else {
            records::document(Path::new("view-meta.json"), 1024 * 1024)
                .ok()
                .and_then(|meta| meta.get("inboxStatuses").cloned())
                .unwrap_or(json!({}))
        };
        let meta = json!({"localIP":pair::preferred_address(cfg),"inboxStatuses":statuses,"inboxes":locations(cfg)?});
        config::put("view-meta.json", serde_json::to_vec(&meta)?)?;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_publish_completion_does_not_consume_newer_work() {
        let d = json!({"id":"id","name":"test","send":true,"cert":"c","folder":"old","receipt_dir":"receipts"});
        let mut controller = Publisher {
            running: Some(d.clone()),
            ..Default::default()
        };
        let mut cfg = json!({"devices":[d]});
        cfg["devices"][0]["folder"] = "new".into();
        controller.schedule(&cfg);
        controller.completed(&cfg, true);
        assert_eq!(controller.statuses["id"], "同步中");
        assert_eq!(controller.pending.len(), 1);
        controller.running = controller.pending.pop_front();
        controller.completed(&cfg, false);
        assert_eq!(controller.statuses["id"], "待同步");
        assert!(!controller.busy());
    }

    #[test]
    fn legacy_p384_identity() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["lanclip.local".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let sender = Identity::parse(cert.der()).unwrap();
        let peer = Identity {
            fingerprint: "peer".into(),
            public: vec![],
        };
        let mut row =
            json!({"v":1,"sender":sender.fingerprint,"recipient":"peer","path":"/D:/收件"});
        let signature = sign(&sender, &key.serialize_der(), &statement(&row).unwrap()).unwrap();
        row["signature"] = json!(STANDARD.encode(signature));
        assert_eq!(sender.verify(&peer, row).unwrap(), "/D:/收件");
    }
    #[test]
    fn exact_signed_destination() {
        let rng = SystemRandom::new();
        let alg = &signature::ECDSA_P256_SHA256_ASN1_SIGNING;
        let data = signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        let key = signature::EcdsaKeyPair::from_pkcs8(alg, data.as_ref(), &rng).unwrap();
        let sender = Identity {
            fingerprint: "a".into(),
            public: key.public_key().as_ref().to_vec(),
        };
        let peer = Identity {
            fingerprint: "b".into(),
            public: vec![],
        };
        let mut row = json!({"v":1,"sender":"a","recipient":"b","path":"/目录"});
        let raw = statement(&row).unwrap();
        assert_eq!(
            &raw[PREFIX.len()..],
            r#"{"path":"/目录","recipient":"b","sender":"a","v":1}"#.as_bytes()
        );
        row["signature"] = json!(STANDARD.encode(key.sign(&rng, &raw).unwrap().as_ref()));
        assert_eq!(sender.verify(&peer, row.clone()).unwrap(), "/目录");
        assert!(sender.verify(&sender, row.clone()).is_err());
        row["path"] = json!("/other");
        assert!(sender.verify(&peer, row).is_err());
    }
}
