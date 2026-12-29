//! The detector owns LOCAL. The dashboard owns OVERRIDE. Only a pinned,
//! authenticated input peer may supply a mapping for the same physical panel.
use crate::records;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, io::Write, path::Path};

const LOCAL: &str = "input-lg-local";
const PEER: &str = "input-lg-peer";
const OVERRIDE: &str = "input-lg-override";
const PORTS: [&str; 5] = ["unknown", "hdmi", "dp1", "hdmi1", "hdmi2"];
const SOURCES: [&str; 3] = ["unknown", "edid", "manual"];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Panel {
    serial: String,
    raw: u8,
    port: u8,
    source: u8,
}

fn read(root: &Path, name: &str) -> Option<String> {
    let line = String::from_utf8(records::document_bytes(&root.join(name), 128).ok()?).ok()?;
    let line = line.strip_suffix('\n').unwrap_or(&line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    (!line.contains(['\r', '\n'])).then(|| line.to_owned())
}

fn publish(root: &Path, name: &str, line: String) -> Result<()> {
    if read(root, name).as_ref() == Some(&line) {
        return Ok(());
    }
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| anyhow::anyhow!("无法保存显示器设置"))?;
    let temp = root.join(format!(".input-lg-{:032x}.tmp", u128::from_le_bytes(bytes)));
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.create_new(true).write(true).open(&temp)?;
    let result = writeln!(f, "{line}");
    drop(f);
    if let Err(e) = result.and_then(|_| fs::rename(&temp, root.join(name))) {
        let _ = fs::remove_file(temp);
        return Err(e.into());
    }
    Ok(())
}

fn forget(root: &Path, name: &str) -> Result<()> {
    match fs::remove_file(root.join(name)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn valid(port: u8, source: u8) -> bool {
    matches!((port, source), (0..=1, 0) | (2..=4, 1) | (3..=4, 2))
}
impl Panel {
    fn parse(line: &str) -> Option<Self> {
        let mut fields = line.split(' ');
        let serial = fields.next()?;
        let port = fields.next()?;
        let source = fields.next()?;
        if fields.next().is_some()
            || !(1..=64).contains(&serial.len())
            || !serial
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || b"._-".contains(&c))
            || !serial.as_bytes()[0].is_ascii_alphanumeric()
            || serial.bytes().all(|c| c == b'0')
        {
            return None;
        }
        let port = PORTS.iter().position(|p| *p == port)? as u8;
        let source = SOURCES.iter().position(|s| *s == source)? as u8;
        valid(port, source).then(|| Self {
            serial: serial.into(),
            raw: port,
            port,
            source,
        })
    }
    pub(crate) fn local(root: &Path) -> Self {
        let Some(mut panel) = read(root, LOCAL)
            .and_then(|v| Self::parse(&v))
            .filter(|p| p.source != 2)
        else {
            return Self::default();
        };
        if panel.raw == 1
            && let Some(line) = read(root, OVERRIDE)
            && let Some((serial, port)) = line.split_once(' ')
            && serial == panel.serial
            && matches!(port, "hdmi1" | "hdmi2")
        {
            panel.port = if port == "hdmi1" { 3 } else { 4 };
            panel.source = 2;
        }
        panel
    }
    fn tag(&self) -> [u8; 16] {
        if self.serial.is_empty() {
            return [0; 16];
        }
        Sha256::digest(self.serial.as_bytes())[..16]
            .try_into()
            .unwrap()
    }
    pub(crate) fn offer(&self) -> [u8; 18] {
        let mut out = [0u8; 18];
        out[..16].copy_from_slice(&self.tag());
        out[16] = self.port;
        out[17] = self.source;
        out
    }
    fn version(&self) -> String {
        format!("{:x}", Sha256::digest(self.offer()))
    }
    pub(crate) fn accept(&self, root: &Path, remote: [u8; 18]) -> Result<bool> {
        let (port, source) = (remote[16], remote[17]);
        if self.serial.is_empty() || self.tag() != remote[..16] || !valid(port, source) {
            forget(root, PEER)?;
            return Ok(false);
        }
        publish(
            root,
            PEER,
            format!(
                "{} {} {}",
                self.serial, PORTS[port as usize], SOURCES[source as usize]
            ),
        )?;
        Ok(self.port >= 2 && port >= 2 && self.port != port)
    }
    fn view(&self) -> Value {
        json!({"present":!self.serial.is_empty(),"raw":PORTS[self.raw as usize],
            "port":PORTS[self.port as usize],"source":SOURCES[self.source as usize]})
    }
}
pub(crate) fn snapshot(root: &Path) -> Value {
    let local = Panel::local(root);
    let peer = read(root, PEER)
        .and_then(|v| Panel::parse(&v))
        .filter(|p| p.serial == local.serial)
        .unwrap_or_default();
    json!({"local":local.view(),"peer":peer.view(),"version":local.version(),
        "conflict":local.port>=2 && local.port==peer.port})
}

pub(crate) fn calibrate(root: &Path, request: &Value) -> Result<()> {
    let local = Panel::local(root);
    ensure!(
        request["version"] == local.version(),
        "显示器已变化，请刷新后重试"
    );
    ensure!(
        local.raw == 1,
        "仅在本机能识别 HDMI 但无法判断接口编号时需要校准"
    );
    match request["port"].as_str() {
        Some(port @ ("hdmi1" | "hdmi2")) => {
            ensure!(
                read(root, PEER)
                    .and_then(|v| Panel::parse(&v))
                    .is_none_or(|p| p.serial != local.serial || PORTS[p.port as usize] != port),
                "此端口已由另一台电脑使用，请检查接线"
            );
            publish(root, OVERRIDE, format!("{} {port}", local.serial)).context("保存校准失败")?;
        }
        Some("auto") if local.source == 2 => forget(root, OVERRIDE).context("清除校准失败")?,
        _ => anyhow::bail!("请选择本机实际连接的 HDMI 端口"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_canonical_monitor_records() {
        for bad in [
            "0 dp1 edid",
            "000 hdmi unknown",
            "ABC dp1 manual",
            "abc dp1 edid",
            ".. dp1 edid",
            "ABC hdmi edid",
            "ABC hdmi2 unknown",
            "ABC  dp1 edid",
            "ABC dp1 edid\nX",
            "ABC hdmi1 manual extra",
        ] {
            assert!(Panel::parse(bad).is_none(), "{bad}");
        }
    }
    #[test]
    fn calibration_is_panel_bound_and_never_overrides_detection() {
        let mut random = [0; 8];
        getrandom::getrandom(&mut random).unwrap();
        let root =
            &std::env::temp_dir().join(format!("lanhub-lg-{:x}", u64::from_le_bytes(random)));
        fs::create_dir(root).unwrap();
        publish(root, LOCAL, "PX hdmi unknown".into()).unwrap();
        let set = |port: &str| json!({"version":snapshot(root)["version"],"port":port});
        let initial = set("hdmi1");
        assert!(calibrate(root, &set("dp1")).is_err());
        calibrate(root, &initial).unwrap();
        assert_eq!(snapshot(root)["local"]["source"], "manual");
        assert!(calibrate(root, &initial).is_err());
        let panel = Panel::local(root);
        let offer = |s: &str| Panel::parse(s).unwrap().offer();
        assert!(panel.accept(root, offer("PX dp1 edid")).unwrap());
        assert!(!panel.accept(root, offer("PX hdmi1 manual")).unwrap());
        assert_eq!(snapshot(root)["conflict"], true);
        assert!(!panel.accept(root, offer("PY hdmi2 edid")).unwrap());
        assert!(read(root, PEER).is_none());
        publish(root, LOCAL, "PY hdmi unknown".into()).unwrap();
        assert_eq!(snapshot(root)["local"]["source"], "unknown");
        publish(root, LOCAL, "PX hdmi2 edid".into()).unwrap();
        assert_eq!(snapshot(root)["local"]["port"], "hdmi2");
        assert!(calibrate(root, &set("hdmi1")).is_err());
        publish(root, LOCAL, "PX hdmi unknown".into()).unwrap();
        calibrate(root, &set("auto")).unwrap();
        assert_eq!(snapshot(root)["local"]["port"], "hdmi");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join(LOCAL), root.join(PEER)).unwrap();
            assert!(read(root, PEER).is_none());
        }
        fs::remove_dir_all(root).unwrap()
    }
}
