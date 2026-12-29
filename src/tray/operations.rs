//! Single owner of device grants, job state and pairing. Slow SSH lookups
//! operate on a detached copy and never hold the tray or UI thread.
use crate::{
    config::{self, active, find},
    inbox::{self, Publisher},
    integration,
    jobs::{self, Jobs},
    pair::{Paired, Pairing},
    sftp, ssh_config, ssh_server, ssh_setup, viewer,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, BufRead, Read, Write},
    path::Path,
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

const LIMIT: usize = 2 * 1024 * 1024;

fn exclusive_ssh(req: &Value) -> bool {
    matches!(
        req["op"].as_str(),
        Some(
            "sshEnroll"
                | "sshServerInstall"
                | "sshMount"
                | "sshRemount"
                | "sshMountForget"
                | "sshUnmount"
        )
    )
}

fn ssh_lookup(req: &Value) -> bool {
    exclusive_ssh(req)
        || matches!(
            req["op"].as_str(),
            Some("sshCheck" | "sshServerStatus" | "sshMountStatus" | "sshMountOpen")
        )
}

fn emit(msg: Value) -> Result<()> {
    let mut body = serde_json::to_vec(&msg)?;
    if body.len() >= LIMIT {
        body = serde_json::to_vec(
            &json!({"id":msg["id"],"_session":msg["_session"],"error":"数据过大，请缩小选择范围"}),
        )?;
    }
    body.push(b'\n');
    let mut out = io::stdout().lock();
    out.write_all(&body)?;
    out.flush()?;
    Ok(())
}
fn notify(err: &anyhow::Error) -> Result<()> {
    emit(json!({"event":"notify","message":format!("{err:#}"),"error":true}))
}

enum Event {
    Request(Value),
    Done(Value, Result<Value>),
    Jobs,
    Published(bool),
    Closed,
}

struct Operations {
    cfg: Value,
    jobs: Jobs,
    pairing: Pairing,
    publisher: Publisher,
    standalone: bool,
    detached: bool,
    pending: usize,
    maintenance: bool,
    auto: bool,
    last: String,
    last_tasks: Value,
    last_state: String,
}

impl Operations {
    fn new() -> Result<Self> {
        let state = fs::read_to_string("tray.state").unwrap_or_default();
        Ok(Self {
            cfg: config::load()?,
            jobs: Jobs::default(),
            pairing: Pairing::default(),
            publisher: Publisher::default(),
            standalone: env::var("LANHUB_STANDALONE").as_deref() == Ok("1"),
            detached: false,
            pending: 0,
            maintenance: false,
            auto: !config::portable() && integration::auto(),
            last: state.lines().nth(4).unwrap_or_default().to_owned(),
            last_tasks: Value::Null,
            last_state: state,
        })
    }

    fn busy(&self) -> bool {
        self.pending != 0
            || self.pairing.busy()
            || self.jobs.active() != 0
            || (self.jobs.paused() && !(self.standalone && self.detached))
            || self.publisher.busy()
    }

    fn enable(&mut self, enabled: bool) -> Result<()> {
        ensure!(!self.standalone, "请从托盘管理剪贴板");
        if !enabled {
            // Always let the user stop the owned agent, including when the
            // view has gone stale. Preserve newer device edits on disk.
            if cfg!(any(windows, target_os = "macos")) || active(&self.cfg).is_some() {
                config::stop()?;
            }
            let mut latest = config::load()?;
            latest["enabled"] = json!(false);
            config::save(&latest)?;
            self.cfg = latest;
            return Ok(());
        }

        if active(&self.cfg).is_none() {
            emit(json!({"event":"show","page":"devices"}))?;
            bail!("请先配对，再选择要同步的设备")
        }
        self.activate(&self.cfg["active"].clone())
    }

    /// The post-pairing prompt, device menu and clipboard switch must all
    /// use the same consent transaction, including when switching peers.
    fn activate(&mut self, id: &Value) -> Result<()> {
        ensure!(!self.standalone, "请从托盘管理剪贴板");
        ensure!(
            config::load()? == self.cfg,
            "设备配置已变化，请重新打开设置"
        );
        let device = find(&self.cfg, id)?;
        ensure!(device["cert"] != "", "请先配对");
        let was_enabled = self.cfg["enabled"] == true;
        if was_enabled {
            if &self.cfg["active"] == id {
                return config::start(device);
            }
            // Never send to the old peer after committing a change of target.
            config::stop()?;
        }
        let mut next = self.cfg.clone();
        next["active"] = id.clone();
        next["enabled"] = json!(true);
        config::save(&next)?;
        if let Err(error) = config::start(device) {
            let stopped = config::stop();
            if config::load()? == next {
                // Keep the old selection but do not silently resume sending to it.
                let mut fallback = self.cfg.clone();
                fallback["enabled"] = json!(false);
                config::save(&fallback).context("启动失败，无法还原剪贴板同步设置")?;
                self.cfg = fallback;
            }
            stopped?;
            if was_enabled {
                return Err(error).context("切换失败，剪贴板同步已停止，请手动重新启用");
            }
            return Err(error);
        }
        self.cfg = next;
        Ok(())
    }

    fn persist(&mut self, next: Value, restart: bool) -> Result<()> {
        ensure!(!self.standalone, "请从托盘打开设置");
        ensure!(
            config::load()? == self.cfg,
            "设备配置已变化，请重新打开设置"
        );
        if restart {
            config::stop()?;
        }
        config::save(&next)?;
        self.jobs.enforce_permissions(&next);
        self.cfg = next;
        if restart && active(&self.cfg).is_none() {
            for path in ["peer.der", "profile"] {
                let _ = fs::remove_file(path);
            }
        }
        self.publisher.schedule(&self.cfg);
        if restart && self.cfg["enabled"] == true {
            config::start(active(&self.cfg).context("未选择设备")?)?;
        }
        if !config::portable() {
            integration::menus(&self.cfg).context("设备已保存，更新右键菜单失败")?;
        }
        Ok(())
    }

    fn save_pair(&mut self, p: Paired) -> Result<Value> {
        let mut next = self.cfg.clone();
        let mut d = if let Some(selected) = p.selected {
            ensure!(
                find(&next, &selected["id"])? == &selected,
                "设备已被修改，请重新配对"
            );
            selected
        } else {
            let mut d = config::new_device(&p.ip)?;
            d["name"] = json!(p.name);
            d
        };
        let devices = next["devices"].as_array_mut().unwrap();
        ensure!(
            !devices
                .iter()
                .any(|item| item["id"] != d["id"] && item["cert"] == p.cert),
            "该证书已经与其他条目关联"
        );
        viewer::receipts(true)?;
        d["cert"] = json!(p.cert);
        d["role"] = json!(if p.hosting { "listen" } else { "connect" });
        d["endpoint"] = json!(format!("{}:47521", p.address));
        if d.get("receipt_dir").is_none() {
            d["receipt_dir"] = json!("~/LANHub/.receipts");
        }
        let restart = active(&self.cfg).is_some_and(|old| {
            old["id"] == d["id"] && ["cert", "role", "endpoint"].iter().any(|&k| old[k] != d[k])
        });
        let id = d["id"].clone();
        if let Some(old) = devices.iter_mut().find(|v| v["id"] == id) {
            *old = d;
        } else {
            devices.push(d);
        }
        if restart {
            next["active"] = json!("");
            next["enabled"] = json!(false);
        }
        self.persist(next, restart)?;
        Ok(id)
    }

    fn lookup(&mut self, req: &Value, tx: SyncSender<Event>) -> Result<()> {
        ensure!(self.pending < 3, "请等待当前连接测试完成");
        if ssh_lookup(req) {
            let exclusive = exclusive_ssh(req);
            ensure!(!exclusive || !self.maintenance, "请等待当前 SSH 配置完成");
            let request = req.clone();
            thread::Builder::new().spawn(move || {
                let result = match request["op"].as_str() {
                    Some("sshCheck") => ssh_setup::check(&request).map(Value::String),
                    Some("sshEnroll") => ssh_setup::enroll(&request).map(Value::String),
                    Some("sshServerStatus") => ssh_server::status(),
                    Some("sshServerInstall") => ssh_server::install(&request),
                    _ => crate::mounts::request(&request),
                };
                let _ = tx.send(Event::Done(request, result));
            })?;
            self.pending += 1;
            self.maintenance |= exclusive;
            return Ok(());
        }
        let device = if req["op"] == "remote" {
            let record = jobs::sent()?
                .into_iter()
                .find(|r| r["id"] == req["record"])
                .context("找不到发送记录")?;
            // A long-running transfer may keep this worker's old config in memory.
            let current = config::load()?;
            let d = find(&current, &record["deviceId"])?;
            ensure!(
                d["send"] == true && record["destination"] == jobs::destination(d),
                "文件权限已撤销或原 SSH 目标已更改"
            );
            let mut copy = d.clone();
            let path = req["path"].as_str().context("远程目录无效")?;
            ensure!(path.starts_with('/'), "远程目录无效");
            copy["folder"] = json!(path);
            copy
        } else {
            config::draft(&self.cfg, &req["device"])?
        };
        let req = req.clone();
        thread::Builder::new().spawn(move || {
            let result = match req["op"].as_str() {
                Some("resolve") => sftp::resolve(&device).map(Value::String),
                Some("probe") => sftp::probe(&device).map(Value::String),
                _ => sftp::browse(&device, req["op"] == "remote"),
            };
            let _ = tx.send(Event::Done(req, result));
        })?;
        self.pending += 1;
        Ok(())
    }

    fn open_inbox(&self, id: &Value) -> Result<()> {
        let entries = inbox::locations(&self.cfg)?;
        if id.is_null() && entries.len() > 1 {
            return emit(json!({"event":"show","page":"inbox"}));
        }
        let item = entries
            .iter()
            .find(|v| id.is_null() || v["deviceId"] == *id)
            .context("接收目录已变更，请重新选择")?;
        let path = Path::new(item["path"].as_str().context("接收目录不可用")?);
        if item["deviceId"] == "" && !path.try_exists()? {
            fs::create_dir(path)?;
        }
        viewer::open_dir(path)
    }

    fn dispatch(&mut self, req: &Value) -> Result<Value> {
        let op = req["op"].as_str().context("缺少操作")?;
        let id = &req["deviceId"];
        let boolean = || req["value"].as_bool().context("需要布尔选项");
        match op {
            "bootstrap" => {
                if self.cfg["devices"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|d| d["cert"] != "")
                    && let Err(e) = viewer::receipts(true)
                {
                    notify(&e)?;
                }
                self.publisher.schedule(&self.cfg);
                if self.cfg["enabled"] == true {
                    config::start(active(&self.cfg).context("请先选择配对设备")?)?;
                } else if cfg!(unix) && active(&self.cfg).is_some() {
                    config::stop()?;
                }
                if self.cfg["devices"].as_array().unwrap().is_empty() {
                    emit(json!({"event":"show","page":"devices"}))?;
                }
            }
            "retry-sync" => self.publisher.schedule(&self.cfg),
            "refresh-meta" => self.publisher.refresh(),
            "closed" => {
                self.detached = true;
                self.pairing.close();
            }
            "quit" => {
                ensure!(!self.maintenance, "SSH 配置正在进行，请稍后退出");
                if self.jobs.active() > 0 {
                    emit(json!({"event":"show","page":"tasks"}))?;
                    bail!("还有传输任务，请先取消或等待完成")
                }
                self.pairing.close();
                if self.cfg["enabled"] == true {
                    config::stop()?;
                }
            }
            "enable" | "start" | "stop" | "toggle" | "reconnect" => self.enable(match op {
                "enable" => boolean()?,
                "toggle" => self.cfg["enabled"] != true,
                "reconnect" => {
                    ensure!(
                        self.cfg["enabled"] == true,
                        "剪贴板同步已关闭，请先手动启用"
                    );
                    true
                }
                _ => op != "stop",
            })?,
            "auto" | "toggle-auto" => {
                ensure!(!config::portable(), "便携版不注册登录自启");
                integration::set_auto(if op == "auto" { boolean()? } else { !self.auto })?;
                self.auto = integration::auto();
            }
            "aliases" => return Ok(json!(sftp::aliases()?)),
            "sshList" => return ssh_config::list(),
            "sshSave" | "sshRemove" => {
                ensure!(!self.maintenance, "请等待当前 SSH 配置完成");
                if op == "sshSave" {
                    return ssh_config::save(req);
                }
                ssh_config::remove(req["alias"].as_str().context("未选择 SSH 主机")?)?;
            }
            "inbox" => self.open_inbox(id)?,
            "openReceived" => return viewer::open_received(req),
            "send" | "send-id" | "pause" | "resume" | "cancel" => {
                self.jobs.request(req)?;
                if op == "send-id" {
                    emit(json!({"event":"show","page":"tasks"}))?;
                }
            }
            "pairBegin" | "pairStart" | "pairStatus" | "pairConfirm" | "pairCancel" => {
                let (mut result, paired) = self.pairing.request(req, &self.cfg)?;
                if let Some(p) = paired {
                    result["deviceId"] = self.save_pair(p)?;
                }
                return Ok(result);
            }
            "save" | "trust" => {
                let d = config::draft(&self.cfg, &req["device"])?;
                if op == "trust" {
                    sftp::trust(&d)?;
                    return Ok(Value::Null);
                }
                let restart = active(&self.cfg).is_some_and(|old| {
                    old["id"] == d["id"]
                        && ["direction", "text", "image", "reconnect"]
                            .iter()
                            .any(|&k| old[k] != d[k])
                });
                let mut next = self.cfg.clone();
                let devices = next["devices"].as_array_mut().unwrap();
                if let Some(old) = devices.iter_mut().find(|old| old["id"] == d["id"]) {
                    *old = d;
                } else {
                    devices.push(d);
                }
                self.persist(next, restart)?;
            }
            "activate" => self.activate(id)?,
            "remove" | "unpair" => {
                let d = find(&self.cfg, id)?;
                let mut next = self.cfg.clone();
                let restart = &next["active"] == id;
                if restart {
                    next["enabled"] = json!(false);
                    next["active"] = json!("");
                }
                let devices = next["devices"].as_array_mut().unwrap();
                let index = devices.iter().position(|old| old == d).unwrap();
                if op == "remove" {
                    devices.remove(index);
                } else {
                    devices[index]["cert"] = json!("");
                }
                self.persist(next, restart)?;
            }
            _ => bail!("未知操作"),
        }
        Ok(Value::Null)
    }

    fn tick(&mut self, tx: &SyncSender<Event>) -> Result<()> {
        for note in self.jobs.poll() {
            emit(json!({"event":"notify","message":note}))?;
        }
        let tasks = self.jobs.snapshot();
        if tasks != self.last_tasks {
            emit(json!({"event":"tasks","tasks":tasks}))?;
            self.last_tasks = tasks;
        }
        if self.standalone {
            return Ok(());
        }
        let notify = tx.clone();
        self.publisher.tick(&self.cfg, move |success| {
            let _ = notify.send(Event::Published(success));
        })?;
        let label = active(&self.cfg)
            .and_then(|d| d["name"].as_str())
            .unwrap_or_default()
            .replace(['\r', '\n'], " ");
        let last = if self.jobs.last.is_empty() {
            &self.last
        } else {
            &self.jobs.last
        };
        let state = format!(
            "{}\n{}\n{}\n{label}\n{last}",
            u8::from(self.cfg["enabled"] == true),
            u8::from(self.auto),
            self.jobs.active()
        );
        if state != self.last_state {
            config::put("tray.state", &state)?;
            self.last_state = state;
        }
        Ok(())
    }
}

fn answer(req: &Value, result: Result<Value>) -> Result<()> {
    if req["_session"].as_u64().unwrap_or(0) > 0 {
        let mut reply = json!({"_session":req["_session"],"id":req["id"]});
        match result {
            Ok(v) => reply["result"] = v,
            Err(e) => reply["error"] = json!(format!("{e:#}")),
        }
        return emit(reply);
    }
    if let Err(e) = &result {
        notify(e)?;
    }
    if matches!(
        req["op"].as_str(),
        Some("start" | "stop" | "reconnect" | "quit")
    ) {
        let status = match &result {
            Ok(_) => "ok".to_owned(),
            Err(e) => format!("{e:#}"),
        };
        config::put("tray.ack", status)?;
        if req["op"] == "quit" && result.is_ok() {
            config::put("tray.exit", "quit")?;
            config::wake();
        }
    }
    Ok(())
}

fn reader(tx: SyncSender<Event>) {
    let mut input = io::stdin().lock();
    loop {
        let mut data = Vec::new();
        let Ok(n) = input
            .by_ref()
            .take(LIMIT as u64)
            .read_until(b'\n', &mut data)
        else {
            break;
        };
        if n == 0 || data.last() != Some(&b'\n') {
            break;
        }
        let Ok(req) = serde_json::from_slice(&data) else {
            break;
        };
        if tx.send(Event::Request(req)).is_err() {
            return;
        }
    }
    let _ = tx.send(Event::Closed);
}

/// Retire only after the tray acknowledges the sequence by closing stdin.
/// A newer request may already be in transit when the idle event is emitted.
pub fn run() -> Result<()> {
    let mut ops = Operations::new()?;
    let (tx, rx) = mpsc::sync_channel(64);
    let input = tx.clone();
    let wake = tx.clone();
    ops.jobs.on_change(move || {
        // A full queue already guarantees that tick() will drain the jobs.
        let _ = wake.try_send(Event::Jobs);
    });
    thread::spawn(move || reader(input));
    const IDLE: Duration = Duration::from_millis(1250);
    let mut last_seq = 0;
    let mut idle: Option<Instant> = None;
    loop {
        // SSH results and transfer progress wake the owner directly. Paused
        // jobs and a ready pairing dialog can wait indefinitely for input.
        let wait = if let Some(since) = idle {
            Some(IDLE.saturating_sub(since.elapsed()))
        } else {
            ops.pairing
                .deadline()
                .map(|t| t.saturating_duration_since(Instant::now()))
        };
        let event = match wait {
            Some(wait) => rx.recv_timeout(wait).ok(),
            None => Some(rx.recv()?),
        };
        if event.is_none() && idle.is_some() {
            emit(json!({"event":"idle","_seq":last_seq}))?;
            idle = None;
            continue;
        }
        let reply = match event {
            Some(Event::Closed) => {
                ops.pairing.close();
                return Ok(());
            }
            Some(Event::Done(req, result)) => {
                ops.pending -= 1;
                if exclusive_ssh(&req) {
                    ops.maintenance = false;
                }
                Some((req, result))
            }
            Some(Event::Request(req)) => {
                idle = None;
                last_seq = req["_seq"].as_u64().context("缺少请求序号")?;
                if matches!(
                    req["op"].as_str(),
                    Some("resolve" | "probe" | "browse" | "remote")
                ) || ssh_lookup(&req)
                {
                    match ops.lookup(&req, tx.clone()) {
                        Ok(()) => None,
                        Err(e) => Some((req, Err(e))),
                    }
                } else {
                    let result = ops.dispatch(&req);
                    Some((req, result))
                }
            }
            Some(Event::Published(success)) => {
                ops.publisher.completed(&ops.cfg, success);
                None
            }
            None => {
                // The only remaining timer is pairing expiry. Release it
                // even when an unrelated paused job keeps the worker alive.
                ops.pairing.close();
                None
            }
            Some(Event::Jobs) => None,
        };
        ops.tick(&tx)?;
        if let Some((req, result)) = reply {
            answer(&req, result)?;
        }
        if ops.busy() {
            idle = None;
        } else if idle.is_none() {
            idle = Some(Instant::now());
        }
    }
}
