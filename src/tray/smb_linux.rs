//! GNOME session mounts. Query the local tracker only, never probe the shares
//! to populate a page. No kernel mount or privileged helper is needed.
#[path = "smb_linux/dialog.rs"]
mod dialog;

use super::{Share, validate_share};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    env,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn bus(args: &[&str]) -> Result<Value> {
    let out = Command::new("/usr/bin/busctl")
        .args(["--user", "--timeout=5s", "--json=short", "call"])
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .context("需要 systemd 的 busctl")?;
    ensure!(out.status.success(), "无法访问 GNOME 会话的 GVfs 挂载服务");
    if out.stdout.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&out.stdout).context("无法读取 GVfs 挂载信息")
}

// busctl exposes the GVariant mount spec values as NUL-terminated byte arrays.
// Do not parse display names, URIs with credentials or translated gio output.
fn field(v: &Value) -> Option<String> {
    if v["type"] != "ay" {
        return None;
    }
    let mut bytes = v["data"]
        .as_array()?
        .iter()
        .map(|n| u8::try_from(n.as_u64()?).ok())
        .collect::<Option<Vec<_>>>()?;
    if bytes.pop() != Some(0) || bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

struct Instance {
    item: Share,
    owner: String,
    path: String,
}

fn instance(row: &Value, session: &str) -> Option<Instance> {
    let spec = &row[10][1];
    if field(&spec["type"])? != "smb-share" {
        return None;
    }
    let host = field(&spec["server"])?;
    let share = field(&spec["share"])?;
    validate_share(&host, &share).ok()?;
    let owner = row[0].as_str()?;
    let path = row[1].as_str()?;
    if !owner.starts_with(':') || !path.starts_with("/org/gtk/vfs/mount/") {
        return None;
    }
    let host = match spec.get("port") {
        None => host,
        Some(p) => format!("{host}:{}", field(p)?.parse::<u16>().ok()?),
    };
    Some(Instance {
        item: Share {
            source: format!("//{host}/{share}"),
            target: format!("smb://{host}/{share}"),
            identity: format!("{session}:{owner}{path}"),
        },
        owner: owner.to_owned(),
        path: path.to_owned(),
    })
}

fn instances() -> Result<Vec<Instance>> {
    ensure!(
        Path::new("/usr/libexec/gvfsd-smb").is_file() && Path::new("/usr/bin/gio").is_file(),
        "请安装 gvfs-backends 和 libglib2.0-bin 后再使用 SMB"
    );
    let bus_id = bus(&[
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "GetId",
    ])?;
    let session = bus_id["data"][0].as_str().context("无法识别桌面会话")?;
    let mounts = bus(&[
        "org.gtk.vfs.Daemon",
        "/org/gtk/vfs/mounttracker",
        "org.gtk.vfs.MountTracker",
        "ListMounts2",
        "b",
        "true",
    ])?;
    ensure!(
        mounts["type"] == "a(sossssssbay(aya{sv})ay)",
        "不支持此 GVfs 挂载接口"
    );
    Ok(mounts["data"][0]
        .as_array()
        .context("无法读取挂载列表")?
        .iter()
        .filter_map(|row| instance(row, session))
        .collect())
}

pub(super) fn list() -> Result<Vec<Share>> {
    Ok(instances()?.into_iter().map(|v| v.item).collect())
}

fn uri(host: &str, share: &str) -> Result<String> {
    use std::fmt::Write;
    validate_share(host, share)?;
    let mut value = format!("smb://{host}/");
    for b in share.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            value.push(char::from(b));
        } else {
            write!(value, "%{b:02X}")?;
        }
    }
    Ok(value)
}

/// GTK must own the main thread. Keep it out of the worker except in this
/// short-lived child and never use the stdin/stdout protocol for authentication.
pub(crate) fn helper(args: &[String]) -> Result<()> {
    let [_, host, share] = args else {
        bail!("缺少 SMB 挂载参数")
    };
    dialog::run(&uri(host, share)?, &format!("smb://{host}/{share}"))
}

fn matching(host: &str, share: &str) -> Result<Vec<Share>> {
    // The GVfs SMB mapper normalizes the case of both the server and share.
    let source = format!("//{host}/{share}").to_lowercase();
    Ok(list()?
        .into_iter()
        .filter(|s| s.source.to_lowercase() == source)
        .collect())
}

pub(super) fn mount(host: &str, share: &str, _target: &str) -> Result<Share> {
    validate_share(host, share)?;
    ensure!(matching(host, share)?.is_empty(), "此共享已挂载，请刷新");
    let mut child = Command::new(env::current_exe()?)
        .args(["smb-mount-dialog", host, share])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        if let Some(done) = child.try_wait()? {
            ensure!(
                done.success(),
                "SMB 挂载已取消或连接失败，请检查共享名、账号和桌面认证窗口"
            );
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("SMB 挂载超时，请刷新");
        }
        thread::sleep(Duration::from_millis(100));
    }
    let mut items = matching(host, share)?;
    ensure!(
        items.len() == 1,
        "挂载已完成，但未能唯一识别此共享，请在文件管理器中核对"
    );
    Ok(items.remove(0))
}

fn live(item: &Share) -> Result<Instance> {
    let mut current = instances()?
        .into_iter()
        .filter(|v| v.item.source.to_lowercase() == item.source.to_lowercase());
    let found = current.next().context("共享已卸载，请刷新")?;
    ensure!(
        &found.item == item && current.next().is_none(),
        "共享已变更或存在多个会话，请刷新"
    );
    Ok(found)
}

pub(super) fn open(item: &Share) -> Result<()> {
    let current = live(item)?;
    let (host, share) = current
        .item
        .source
        .trim_start_matches("//")
        .split_once('/')
        .context("共享地址无效")?;
    let status = Command::new("/usr/bin/gio")
        .arg("open")
        .arg(uri(host, share)?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    ensure!(status.success(), "打开 SMB 目录失败");
    Ok(())
}

pub(super) fn unmount(item: &Share) -> Result<()> {
    let current = live(item)?;
    // Address this instance's unique D-Bus name directly. An empty mount
    // source and zero flags let GVfs refuse a busy volume without forcing it.
    bus(&[
        &current.owner,
        &current.path,
        "org.gtk.vfs.Mount",
        "Unmount",
        "sou",
        "",
        "/",
        "0",
    ])
    .context("无法卸载，请关闭使用此共享的程序后重试")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bytes(s: &str) -> Value {
        json!({"type":"ay","data":s.bytes().chain([0]).collect::<Vec<_>>()})
    }

    #[test]
    fn identity_binds_a_specific_desktop_mount() {
        let mut v = json!([":1.9","/org/gtk/vfs/mount/1","private","untrusted","","","","",true,[0],
            [[47,0],{"type":bytes("smb-share"),"server":bytes("nas"),"share":bytes("数据 1"),
                "user":bytes("not-for-display")}],[0]]);
        let original = instance(&v, "session").unwrap().item;
        assert_eq!(original.source, "//nas/数据 1");
        assert_eq!(original.target, "smb://nas/数据 1");
        assert_ne!(original, instance(&v, "other").unwrap().item);
        v[0] = json!(":1.10");
        assert_ne!(original, instance(&v, "session").unwrap().item);
        v[10][1]["type"] = bytes("sftp");
        assert!(instance(&v, "session").is_none());
    }

    #[test]
    fn uri_encodes_one_share_component() {
        assert_eq!(
            uri("nas", "数据 1").unwrap(),
            "smb://nas/%E6%95%B0%E6%8D%AE%201"
        );
        assert!(uri("name@host", "docs").is_err());
        assert!(uri("nas", "a/b").is_err());
    }
}
