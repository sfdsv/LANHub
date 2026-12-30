//! On-demand tray operations and the administrative CLI. The working
//! directory is the private LANHub installation, never a shell selection.
#[path = "../tray/config.rs"]
mod config;
#[path = "../tray/inbox.rs"]
mod inbox;
#[cfg(target_os = "macos")]
#[path = "../tray/integration_macos.rs"]
mod integration;
#[cfg(not(target_os = "macos"))]
#[path = "../tray/integration.rs"]
mod integration;
#[path = "../tray/jobs.rs"]
mod jobs;
#[cfg(target_os = "macos")]
#[path = "../tray/macos_home.rs"]
mod macos_home;
#[cfg(target_os = "macos")]
#[path = "../tray/mount_macos.rs"]
mod mount_platform;
#[cfg(target_os = "linux")]
#[path = "../tray/mount_linux.rs"]
mod mount_platform;
#[cfg(windows)]
#[path = "../tray/mount_windows.rs"]
mod mount_platform;
#[path = "../tray/mounts.rs"]
mod mounts;
#[path = "../tray/operations.rs"]
mod operations;
#[path = "../tray/pair.rs"]
mod pair;
#[path = "../tray/records.rs"]
mod records;
#[path = "../tray/jobs/recovery_format.rs"]
mod recovery_format;
use lanhub_sftp as sftp;
#[path = "../tray/ssh_config.rs"]
mod ssh_config;
#[path = "../tray/ssh_server.rs"]
mod ssh_server;
#[path = "../tray/ssh_setup.rs"]
mod ssh_setup;
#[path = "../tray/transfer.rs"]
mod transfer;
#[path = "../tray/viewer.rs"]
mod viewer;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

fn running() -> Result<bool> {
    if !Path::new("native.lock").exists() {
        return Ok(false);
    }
    let file = fs::OpenOptions::new().write(true).open("native.lock")?;
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(fs::TryLockError::WouldBlock) => Ok(true),
        Err(fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Read only the active tray's diagnostics. A state file is never an authorization.
fn input_status(root: &Path, tray_running: bool) -> Result<Value> {
    ensure!(tray_running, "请先在桌面启动 LANHub");
    let pid = records::document(&root.join("native.pid"), 16)?
        .as_u64()
        .filter(|pid| *pid > 0)
        .context("托盘进程无效")?;
    if !root.join("input-share.json").try_exists()? {
        return Ok(json!({"trayPid":pid, "enabled":false, "running":false, "state":"stopped"}));
    }
    let mut data = records::document(&root.join("input-share.state"), 4096)
        .context("暂无键鼠共享状态，请稍后重试")?;
    ensure!(
        data["trayPid"].as_u64() == Some(pid) && data["enabled"] == true,
        "键鼠共享状态已过期"
    );
    data.as_object_mut()
        .context("键鼠共享状态无效")?
        .retain(|key, _| {
            matches!(
                key.as_str(),
                "trayPid"
                    | "available"
                    | "enabled"
                    | "running"
                    | "state"
                    | "deviceId"
                    | "latencyMs"
                    | "peerIp"
                    | "followDisplay"
                    | "message"
            )
        });
    Ok(data)
}

fn action(op: &str) -> Result<()> {
    ensure!(running()?, "请先在桌面启动 LANHub");
    let wait = matches!(op, "start" | "stop" | "quit" | "reconnect");
    if wait {
        let _ = fs::remove_file("tray.ack");
    }
    config::put("tray.action", op)?;
    config::wake();
    if wait {
        let start = Instant::now();
        loop {
            if let Ok(status) = fs::read_to_string("tray.ack") {
                ensure!(status == "ok", "{status}");
                break;
            }
            ensure!(
                start.elapsed() < Duration::from_secs(30),
                "等待托盘响应超时"
            );
            thread::sleep(Duration::from_millis(80));
        }
    }
    Ok(())
}

fn target<'a>(cfg: &'a Value, label: &str) -> Result<&'a Value> {
    let mut candidates = cfg["devices"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["id"] == label || d["host"] == label || d["name"] == label);
    let device = candidates.next().context("请先添加目标设备")?;
    ensure!(candidates.next().is_none(), "名称重复，请使用设备编号");
    ensure!(device["send"] == true, "设备未授权发送");
    Ok(device)
}

fn cli(args: &[String]) -> Result<()> {
    #[cfg(target_os = "linux")]
    if args[0] == "smb-mount-dialog" {
        return mounts::smb::helper(args);
    }
    #[cfg(windows)]
    if args.len() == 2 && args[0] == "mount-release" {
        return mount_platform::release(&args[1]);
    }
    if matches!(args[0].as_str(), "menus" | "integrate") {
        ensure!(!config::portable(), "便携版不注册系统菜单");
    }
    if args.len() == 2 && args[0] == "ssh-authorize" {
        return ssh_setup::authorize(&args[1]);
    }
    if args.len() == 1 && args[0] == "input-status" {
        println!("{}", input_status(Path::new("."), running()?)?);
        return Ok(());
    }
    let cfg = config::load()?;
    match args[0].as_str() {
        "status" => {
            let text = fs::read_to_string("tray.state").unwrap_or_default();
            let fields: Vec<_> = text.lines().collect();
            let tray = running()?;
            let clipboard = if cfg!(target_os = "linux") || tray {
                records::status(Path::new("."))
            } else {
                None
            };
            let jobs = if tray {
                fields
                    .get(2)
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or_default()
            } else {
                0
            };
            println!(
                "{}",
                json!({
                    "clipboard":clipboard.as_deref().unwrap_or("stopped"),
                    "enabled":cfg["enabled"],"jobs":jobs,
                    "last":fields.get(4).unwrap_or(&""),"tray":tray
                })
            );
        }
        "start" | "stop" | "quit" | "reconnect" | "tasks" | "settings" | "inbox" => {
            action(&args[0])?
        }
        "inboxes" => println!("{}", json!(inbox::locations(&cfg)?)),
        "hosts" => {
            for d in cfg["devices"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| d["send"] == true)
            {
                println!(
                    "{}\t{}\t{}\t{}",
                    d["id"].as_str().unwrap(),
                    d["name"].as_str().unwrap(),
                    d["host"].as_str().unwrap_or_default(),
                    d["folder"].as_str().unwrap_or_default()
                );
            }
        }
        "probe" if args.len() == 2 => println!("{}", sftp::probe(target(&cfg, &args[1])?)?),
        "send" if args.len() > 2 => {
            let device = target(&cfg, &args[1])?;
            let (delivery, saved) =
                jobs::upload_and_record(device, &args[2..], &mut |_, _, _| {}, &|| false)?;
            println!(
                "{}",
                json!({"paths":delivery.paths,"warning":delivery.warning})
            );
            ensure!(!delivery.incomplete, "{}", delivery.warning);
            if !saved {
                eprintln!("{}", delivery.warning);
            }
        }
        "menus" => integration::menus(&cfg)?,
        "integrate" => {
            integration::launcher()?;
            integration::menus(&cfg)?;
        }
        _ => bail!(
            "lanhub-worker status|input-status|start|stop|quit|reconnect|settings|tasks|inbox|inboxes|hosts|probe HOST|send HOST PATH…|menus|integrate"
        ),
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "send") {
        for arg in args.iter_mut().skip(2) {
            *arg = std::path::absolute(&*arg)?
                .to_str()
                .context("本机路径无效")?
                .to_owned();
        }
    }
    #[cfg(target_os = "macos")]
    let root = macos_home::profile()?;
    #[cfg(not(target_os = "macos"))]
    let exe = env::current_exe()?;
    #[cfg(not(target_os = "macos"))]
    let root = env::var_os("LANHUB_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| exe.parent().unwrap().to_owned());
    env::set_current_dir(root)?;
    if args.is_empty() {
        operations::run()
    } else {
        cli(&args)
    }
}

#[cfg(test)]
mod input_status_tests {
    use super::*;

    #[test]
    fn stale_input_reports_are_not_live() -> Result<()> {
        let root = env::temp_dir().join(format!("lanhub-state-{}", config::random_id()?));
        fs::create_dir(&root)?;
        fs::write(root.join("native.pid"), "9")?;
        fs::write(root.join("input-share.json"), "{}")?;
        fs::write(
            root.join("input-share.state"),
            r#"{"trayPid":8,"enabled":true,"state":"ready","cert":"redact"}"#,
        )?;
        assert!(input_status(&root, true).is_err());
        fs::write(root.join("native.pid"), "8")?;
        assert!(input_status(&root, false).is_err());
        let live = input_status(&root, true)?;
        assert!(live["state"] == "ready" && live.get("cert").is_none());
        fs::remove_file(root.join("input-share.json"))?;
        assert!(input_status(&root, true)?["enabled"] == false);
        fs::remove_dir_all(&root)?;
        Ok(())
    }
}
