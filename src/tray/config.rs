//! Local grants, atomic storage and control of the existing clipboard agent.
use crate::{records, sftp};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

pub fn portable() -> bool {
    Path::new("portable.flag").is_file()
}

pub fn home() -> Result<PathBuf> {
    Ok(
        env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .context("找不到用户目录")?
            .into(),
    )
}

pub fn random_id() -> Result<String> {
    let mut data = [0; 16];
    getrandom::getrandom(&mut data).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(format!("{:032x}", u128::from_le_bytes(data)))
}

/// Publish only complete records. The containing application directory is private.
pub fn put(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> Result<()> {
    let path = path.as_ref();
    let tmp = path.with_extension(format!("{}.tmp", random_id()?));
    let mut opts = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.create_new(true).write(true).open(&tmp)?;
    let result = file.write_all(data.as_ref());
    drop(file);
    if let Err(err) = result.and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(tmp);
        return Err(err.into());
    }
    Ok(())
}

pub fn load() -> Result<Value> {
    let p = Path::new("devices.json");
    if !p.try_exists()? {
        return Ok(json!({"devices":[],"active":"","enabled":false}));
    }
    let cfg = records::document(p, 16 * 1024 * 1024)?;
    let mut seen = std::collections::HashSet::new();
    ensure!(
        cfg["active"].is_string() && cfg["enabled"].is_boolean(),
        "设备配置无效"
    );
    for d in cfg["devices"].as_array().context("设备列表无效")? {
        let id = d["id"].as_str().context("设备编号无效")?;
        ensure!(
            records::identifier(id)
                && seen.insert(id)
                && d["name"].is_string()
                && d["cert"].is_string(),
            "设备记录无效"
        );
    }
    Ok(cfg)
}

pub fn save(cfg: &Value) -> Result<()> {
    let data = serde_json::to_vec_pretty(cfg)?;
    ensure!(data.len() <= 16 * 1024 * 1024, "设备列表过大");
    put("devices.json", data)
}

pub fn find<'a>(cfg: &'a Value, id: &Value) -> Result<&'a Value> {
    cfg["devices"]
        .as_array()
        .context("设备列表无效")?
        .iter()
        .find(|d| d["id"] == *id)
        .context("未选择设备或设备已删除")
}

pub fn active(cfg: &Value) -> Option<&Value> {
    find(cfg, &cfg["active"]).ok()
}

pub fn new_device(host: &str) -> Result<Value> {
    Ok(
        json!({"id":random_id()?,"host":host,"name":host,"user":"","port":0,"folder":"~/LANHub",
        "send":false,"menu":false,"direction":"both","text":true,"image":true,"reconnect":true,
        "cert":"","role":"connect","endpoint":""}),
    )
}

fn mask(d: &Value) -> Result<u8> {
    for key in ["text", "image", "reconnect"] {
        ensure!(d[key].is_boolean(), "剪贴板同步选项无效")
    }
    let mask = (d["text"] == true) as u8 + 2 * (d["image"] == true) as u8;
    ensure!(
        mask > 0 && matches!(d["direction"].as_str(), Some("both" | "send" | "receive")),
        "请指定同步方向并至少保留一种内容"
    );
    Ok(mask)
}

/// Only user-editable fields may cross the UI boundary. Pins come from pairing.
pub fn draft(cfg: &Value, fields: &Value) -> Result<Value> {
    ensure!(fields.is_object(), "设备信息无效");
    let mut d = match fields.get("id") {
        None => new_device("")?,
        Some(id) if id == "" => new_device("")?,
        Some(id) => find(cfg, id)?.clone(),
    };
    let old = d.clone();
    for key in [
        "name",
        "host",
        "user",
        "port",
        "folder",
        "send",
        "menu",
        "text",
        "image",
        "reconnect",
        "direction",
    ] {
        if let Some(v) = fields.get(key) {
            d[key] = v.clone();
        }
    }
    for key in ["name", "host", "user", "folder"] {
        let s = d[key].as_str().context("设备信息无效")?;
        ensure!(
            s.chars().count() <= 4096 && records::printable(s),
            "设备名称、SSH 目标或目录无效"
        );
        d[key] = json!(s.trim());
    }
    if d["name"] == "" {
        d["name"] = d["host"].clone()
    }
    if d["folder"] == "" {
        d["folder"] = json!("~/LANHub")
    }
    ensure!(
        d["port"].as_u64().is_some_and(|p| p <= 65535),
        "SSH 端口无效"
    );
    sftp::validate_target(&d)?;
    ensure!(
        d["send"].is_boolean() && d["menu"].is_boolean(),
        "需要布尔选项"
    );
    if d["send"] != true {
        d["menu"] = json!(false)
    }
    mask(&d)?;
    if ["host", "user", "port"].iter().any(|&k| old[k] != d[k]) {
        d.as_object_mut().unwrap().remove("receipt_dir");
    }
    Ok(d)
}

pub fn wake() {
    #[cfg(windows)]
    {
        use windows_sys::{
            Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_APP},
            core::w,
        };
        // SAFETY: the window receives a signal only, no cross-process pointers.
        unsafe {
            let hwnd = FindWindowW(w!("LANHub.Tray"), w!("LANHub"));
            if !hwnd.is_null() {
                PostMessageW(hwnd, WM_APP + 3, 0, 0);
            }
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn agent(action: &str) -> Result<()> {
    let id = random_id()?;
    put("agent.cmd", format!("{id} {action}"))?;
    wake();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(8) {
        if let Ok(s) = fs::read_to_string("agent.reply")
            && let Some((key, status)) = s.trim().split_once(' ')
            && key == id
        {
            ensure!(status == "ok", "剪贴板进程操作失败");
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50));
    }
    bail!("等待托盘管理剪贴板进程超时")
}

#[cfg(target_os = "linux")]
fn extension_command(action: &str, uuid: &str) -> Result<bool> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("gnome-extensions")
        .args([action, uuid])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() > Duration::from_secs(6) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("GNOME 剪贴板扩展超时")
        }
        thread::sleep(Duration::from_millis(15));
    }
    let out = child.wait_with_output()?;
    if !out.status.success() && action == "info" {
        return Ok(false);
    }
    ensure!(out.status.success(), "无法操作 GNOME 剪贴板扩展");
    Ok(String::from_utf8_lossy(&out.stdout).contains("State: ACTIVE"))
}

#[cfg(target_os = "linux")]
fn extension(action: &str) -> Result<bool> {
    const NORMAL: &str = "lanclip@sfdsv.github.io";
    const PORTABLE: &str = "lanhub-portable@sfdsv.github.io";
    let (current, other) = if portable() {
        (PORTABLE, NORMAL)
    } else {
        (NORMAL, PORTABLE)
    };
    if current == PORTABLE {
        // Another extracted copy may own the per-user extension. Never
        // enable or disable its clipboard on behalf of this one.
        let base = env::var_os("XDG_DATA_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or(home()?.join(".local/share"));
        let script = base
            .join("gnome-shell/extensions")
            .join(current)
            .join("extension.js");
        let encoded = STANDARD.encode(env::current_dir()?.as_os_str().as_encoded_bytes());
        let matches = fs::read_to_string(script)
            .is_ok_and(|s| s.contains(&format!("GLib.base64_decode(\"{encoded}\")")));
        if !matches {
            ensure!(
                action != "enable",
                "请先在此便携版目录运行 install-clipboard.sh，注销并重新登录"
            );
            return Ok(false);
        }
    }
    if action == "enable" {
        ensure!(
            !extension_command("info", other)?,
            "请先在另一版本中停止剪贴板同步"
        );
    }
    extension_command(action, current)
}

pub fn stop() -> Result<()> {
    #[cfg(any(windows, target_os = "macos"))]
    // The tray owns the process handle. A missing PID observation must
    // never be taken as proof that the clipboard child has stopped.
    if crate::running()? {
        agent("stop")?
    }
    #[cfg(target_os = "linux")]
    {
        extension("disable")?;
        let start = Instant::now();
        while records::status(Path::new(".")).is_some() || extension("info")? {
            ensure!(
                start.elapsed() < Duration::from_secs(4),
                "无法停止 GNOME 剪贴板扩展"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = fs::remove_file("connection");
    Ok(())
}

/// Called only after stopping the previous agent. Its first state record
/// confirms the new process actually loaded the profile and started.
pub fn start_stopped(d: &Value) -> Result<()> {
    #[cfg(any(windows, target_os = "macos"))]
    ensure!(crate::running()?, "请先在桌面启动 LANHub");
    let m = mask(d)?;
    let send = if d["direction"] == "receive" { 0 } else { m };
    let recv = if d["direction"] == "send" { 0 } else { m };
    let role = d["role"].as_str().context("配对信息缺失")?;
    let endpoint = d["endpoint"].as_str().context("目标地址缺失")?;
    ensure!(
        matches!(role, "listen" | "connect") && endpoint.parse::<std::net::SocketAddr>().is_ok(),
        "目标地址无效"
    );
    let cert = STANDARD.decode(d["cert"].as_str().context("请先配对")?)?;
    ensure!(!cert.is_empty(), "请先配对");
    put("peer.der", cert)?;
    put("endpoint", endpoint)?;
    put(
        "profile",
        format!("{role} {endpoint} {send} {recv} {}", d["reconnect"]),
    )?;
    #[cfg(any(windows, target_os = "macos"))]
    {
        // The native tray acknowledges only its own child's first live
        // connection record. A PID file on its own is never authoritative.
        agent("start")
    }
    #[cfg(target_os = "linux")]
    {
        for attempt in 0..2 {
            if attempt > 0 {
                stop()?
            }
            extension("enable")?;
            for _ in 0..20 {
                if records::status(Path::new(".")).is_some() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        bail!("剪贴板扩展未启动，请检查 GNOME 扩展状态")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_implicit_grants() {
        let cfg = json!({"devices":[]});
        let d = draft(
            &cfg,
            &json!({"host":"example","menu":true,"cert":"fake","role":"listen","receipt_dir":"~"}),
        )
        .unwrap();
        assert!(
            d["menu"] == false
                && d["send"] == false
                && d["cert"] == ""
                && d["role"] == "connect"
                && d["receipt_dir"].is_null()
        );
        assert!(draft(&cfg, &json!({"host":"example","send":1})).is_err());
        assert!(draft(&cfg, &json!({"host":"example","id":"phantom"})).is_err());
    }
}
