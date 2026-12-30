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
            Some(
                "sshCheck"
                    | "sshServerStatus"
                    | "sshMountStatus"
                    | "sshMountOpen"
                    | "sshMountInspect"
            )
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
fn clear_clipboard_profile() {
    for path in ["peer.der", "profile", "endpoint"] {
        let _ = fs::remove_file(path);
    }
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
    status_retry: Option<Instant>,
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
            status_retry: None,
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
            // Even a stale view can stop the owned agent. Do not overwrite
            // newer device edits when persisting the disabled state.
            if cfg!(any(windows, target_os = "macos")) || active(&self.cfg).is_some() {
                config::stop()?;
            }
            return self.record_disabled();
        }
        if active(&self.cfg).is_none() {
            self.record_disabled()?;
            emit(json!({"event":"show","page":"devices"}))?;
            bail!("请先配对，再选择要同步的设备")
        }
        self.activate(&self.cfg["active"].clone())
    }

    /// The pairing prompt, device menu and switch share one consent transaction.
    fn activate(&mut self, id: &Value) -> Result<()> {
        ensure!(!self.standalone, "请从托盘管理剪贴板");
        ensure!(
            config::load()? == self.cfg,
            "设备配置已变化，请重新打开设置"
        );
        ensure!(find(&self.cfg, id)?["cert"] != "", "请先配对");
        let mut next = self.cfg.clone();
        next["active"] = id.clone();
        next["enabled"] = json!(true);
        self.apply_sync(&next)?;
        self.cfg = next;
        Ok(())
    }

    fn record_disabled(&mut self) -> Result<()> {
        clear_clipboard_profile();
        let mut latest = config::load()?;
        if latest["enabled"] == true {
            latest["enabled"] = json!(false);
            config::save(&latest).context("无法保存剪贴板同步停用状态")?;
        }
        self.jobs.enforce_permissions(&latest);
        self.cfg = latest;
        Ok(())
    }

    /// Only commit a new target after its agent is ready. An explicit enable
    /// for the already selected native peer records consent before launch.
    fn apply_sync(&mut self, next: &Value) -> Result<()> {
        let start = next["enabled"] == true;
        let was_enabled = self.cfg["enabled"] == true;
        if (start || active(&self.cfg).is_some())
            && let Err(error) = config::stop()
        {
            // A removed GNOME extension can also fail the initial disable.
            if crate::records::status(Path::new(".")).is_none() {
                self.record_disabled()?;
            }
            return Err(error);
        }
        let result = (|| -> Result<()> {
            ensure!(
                config::load()? == self.cfg,
                "设备配置已变化，请重新打开设置"
            );
            let consent = cfg!(any(windows, target_os = "macos"))
                && start
                && !was_enabled
                && self.cfg["active"] == next["active"]
                && self.cfg["devices"] == next["devices"];
            if consent {
                config::save(next)?;
            }
            if start {
                config::start_stopped(active(next).context("请先选择配对设备")?)?;
                // Agent startup can take several seconds. Never clobber newer edits.
                let expected = if consent { next } else { &self.cfg };
                ensure!(
                    &config::load()? == expected,
                    "设备配置已变化，请重新打开设置"
                );
            }
            if !consent && next != &self.cfg {
                config::save(next)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            // A timed-out launch may still have left an agent running. Never
            // leave auto-start enabled because the tray failed to acknowledge.
            let stopped = if start { config::stop() } else { Ok(()) };
            self.record_disabled()?;
            stopped.context("切换失败，无法确认剪贴板进程已停止")?;
            return if was_enabled {
                Err(error.context("切换失败，剪贴板同步已停止，请手动重新启用"))
            } else {
                Err(error)
            };
        }
        if !start {
            clear_clipboard_profile();
        }
        Ok(())
    }

    fn persist(&mut self, next: Value, restart: bool) -> Result<()> {
        ensure!(!self.standalone, "请从托盘打开设置");
        ensure!(
            config::load()? == self.cfg,
            "设备配置已变化，请重新打开设置"
        );
        if restart {
            self.apply_sync(&next)?;
        } else {
            config::save(&next)?;
        }
        self.jobs.enforce_permissions(&next);
        self.cfg = next;
        self.publisher.schedule(&self.cfg);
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
        let device = if req["op"] == "inspectInbox" {
            let current = config::load()?;
            let d = find(&current, &req["deviceId"])?;
            ensure!(
                d["send"] == true && find(&self.cfg, &req["deviceId"])? == d,
                "授权或设备配置已变化，请重新选择"
            );
            d.clone()
        } else if req["op"] == "remote" {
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
                Some("inspectInbox") => sftp::inspect_inbox(&device),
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
                    self.enable(true)?;
                } else if cfg!(target_os = "linux") && active(&self.cfg).is_some() {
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
                if self.jobs.active() > 0 || self.jobs.paused() {
                    emit(json!({"event":"show","page":"tasks"}))?;
                    if self.jobs.paused() {
                        bail!("仍有暂停的任务，请在「传输任务」中继续或取消后再退出")
                    }
                    bail!("还有传输任务，请先取消或等待完成")
                }
                if req["checkWindow"] == true {
                    return Ok(Value::Null);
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
            "send" | "send-id" | "pause" | "resume" | "cancel" | "recoverTransfer"
            | "forgetTransfer" => {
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
        if self.standalone || self.status_retry.is_some_and(|when| when > Instant::now()) {
            return Ok(());
        }
        // A full disk or a sharing violation in a status file must never
        // tear down active SFTP workers. Try both projections independently.
        let completion = tx.clone();
        let inbox = self.publisher.tick(&self.cfg, move |success| {
            let _ = completion.send(Event::Published(success));
        });
        let tray = self.publish_tray();
        if let Err(error) = inbox.and(tray) {
            if self.status_retry.is_none() {
                notify(&error.context("暂时无法更新托盘或接收目录状态，将自动重试"))?;
            }
            self.status_retry = Some(Instant::now() + Duration::from_secs(1));
        } else {
            self.status_retry = None;
        }
        Ok(())
    }

    fn publish_tray(&mut self) -> Result<()> {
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
    } else if req["op"] == "quit" && req["checkWindow"] == true {
        // The window owns remote browser transfers and disk cleanup. Only
        // its normal close path can acknowledge that those jobs are done.
        return emit(json!({"event":"request-close"}));
    }
    if matches!(
        req["op"].as_str(),
        Some("start" | "stop" | "reconnect" | "quit")
    ) {
        let status = match &result {
            Ok(_) => "ok".to_owned(),
            Err(e) => format!("{e:#}"),
        };
        if req["op"] == "quit" {
            if result.is_ok() {
                if let Err(error) = config::put("tray.exit", "quit") {
                    let _ = fs::remove_file("tray.closing");
                    notify(&error.context("无法退出托盘，请稍后重试"))?;
                    let _ = config::put("tray.ack", "无法退出托盘");
                    return Ok(());
                }
                config::wake();
            } else {
                let _ = fs::remove_file("tray.closing");
            }
        }
        if let Err(error) = config::put("tray.ack", status) {
            notify(&error.context("无法写入操作回执"))?;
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
        let wait = [
            idle.map(|since| since + IDLE),
            ops.pairing.deadline(),
            ops.status_retry,
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|when| when.saturating_duration_since(Instant::now()));
        let event = match wait {
            Some(wait) => rx.recv_timeout(wait).ok(),
            None => Some(rx.recv()?),
        };
        if event.is_none() && idle.is_some_and(|since| since.elapsed() >= IDLE) {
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
                    Some("resolve" | "probe" | "browse" | "remote" | "inspectInbox")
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
                // A status retry must not revoke a still-valid pairing.
                if ops
                    .pairing
                    .deadline()
                    .is_some_and(|when| when <= Instant::now())
                {
                    ops.pairing.close();
                }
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
