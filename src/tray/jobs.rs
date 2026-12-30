//! Background uploads, cooperative pause/resume, and serialized delivery history.
#[path = "jobs/recovery.rs"]
mod recovery;
use crate::{
    config, records,
    transfer::{self, Delivery},
};
use anyhow::{Context, Result, bail, ensure};
use recovery::Journal;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::{self, OpenOptions, TryLockError},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

const MAX_RECORDS: usize = 100;
const MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RUNNING: usize = 3;
const MAX_WAITING: usize = 100;
const MAX_FINISHED: usize = 24;
const MAX_SELECTION_BYTES: usize = 16 * 1024 * 1024;

/// Keep the newest complete rows under both limits. A full history should
/// rotate old records, never prevent every subsequent delivery being logged.
fn encode_history(rows: &[Value], limit: u64) -> Result<Vec<u8>> {
    let mut bytes = vec![b'['];
    for (i, row) in rows.iter().take(MAX_RECORDS).enumerate() {
        let start = bytes.len();
        if i != 0 {
            bytes.push(b',');
        }
        serde_json::to_writer(&mut bytes, row)?;
        if bytes.len() as u64 >= limit {
            ensure!(i != 0, "发送记录过大");
            bytes.truncate(start);
            break;
        }
    }
    bytes.push(b']');
    Ok(bytes)
}

/// Retain the original Python json.dumps([host, user, port]) fingerprint so
/// existing history cannot be redirected by changing a saved SSH destination.
pub fn destination(device: &Value) -> String {
    let fields = format!(
        "[{}, {}, {}]",
        device["host"],
        device.get("user").unwrap_or(&json!("")),
        device.get("port").unwrap_or(&json!(0))
    );
    let mut text = String::with_capacity(fields.len());
    for unit in fields.encode_utf16() {
        if unit < 127 {
            text.push(unit as u8 as char);
        } else {
            write!(text, "\\u{unit:04x}").unwrap();
        }
    }
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// Never replace a corrupt or redirected history with a single new item.
fn read_sent(path: &Path) -> Result<Vec<Value>> {
    if let Err(error) = path.symlink_metadata() {
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(Vec::new());
        }
        return Err(error.into());
    }
    records::document(path, MAX_BYTES)?
        .as_array()
        .context("发送记录无效")?
        .iter()
        .take(MAX_RECORDS)
        .map(|row| {
            let mut item = records::outgoing(row).context("发送记录无效")?;
            if row["destination"].is_string() {
                item["destination"] = row["destination"].clone();
            }
            Ok(item)
        })
        .collect()
}

/// Includes the private destination fingerprint for the worker's remote browser.
pub fn sent() -> Result<Vec<Value>> {
    read_sent(Path::new("sent.json"))
}

/// Share a stable kernel lock with CLI and shell uploads. Closing the handle
/// releases ownership on every exit path, including a crashed writer.
fn append(root: &Path, device: &Value, paths: &[String], warning: &str) -> Result<()> {
    let label = device["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| device["host"].as_str())
        .context("没有目标设备")?;
    ensure!(
        device["id"].is_string() && !paths.is_empty() && paths.iter().all(|s| !s.is_empty()),
        "发送记录无效"
    );
    let locks = root.join("locks");
    fs::create_dir_all(&locks)?;
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join("sent"))?;
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::Error(error)) => return Err(error.into()),
            Err(TryLockError::WouldBlock) => {
                ensure!(start.elapsed() < Duration::from_secs(5), "发送记录正忙");
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    // Use the same local-time conversion as received batches on each OS.
    lock.set_modified(SystemTime::now())?;
    let when = records::local_time(&lock.metadata()?).context("无法读取本机时间")?;
    let mut item = json!({
        "id":config::random_id()?, "deviceId":device["id"], "target":label,
        "destination":destination(device), "when":when, "paths":paths,
        "direction":"out", "state":"完成", "progress":100
    });
    if !warning.is_empty() {
        item["warning"] = json!(warning);
    }
    let path = root.join("sent.json");
    let mut rows = read_sent(&path)?;
    rows.insert(0, item);
    config::put(path, encode_history(&rows, MAX_BYTES)?)
}

/// Both the tray and CLI persist the confirmed prefix before reporting the
/// result. A local history failure must never turn into a second upload.
pub fn upload_and_record(
    device: &Value,
    paths: &[String],
    report: &mut dyn FnMut(u64, u64, &str),
    cancelled: &dyn Fn() -> bool,
) -> Result<(Delivery, bool)> {
    let journal = Journal::create(Path::new("."), device, paths, false)?;
    let result = run_upload(device, paths, report, cancelled, &journal);
    if !matches!(&result, Ok((delivery, _)) if !delivery.incomplete) {
        journal.interrupted(false)?;
    }
    result
}

fn run_upload(
    device: &Value,
    paths: &[String],
    report: &mut dyn FnMut(u64, u64, &str),
    cancelled: &dyn Fn() -> bool,
    journal: &Journal,
) -> Result<(Delivery, bool)> {
    journal.begin()?;
    journal.pin(device, crate::sftp::resolve)?;
    let mut delivery = transfer::upload(device, paths, report, cancelled, Some(journal))?;
    if let Err(error) = append(Path::new("."), device, &delivery.paths, &delivery.warning) {
        delivery.warn(&format!("发送记录未保存：{error}"));
        return Ok((delivery, false));
    }
    if !delivery.incomplete
        && let Err(error) = journal.remove()
    {
        delivery.warn(&format!("已送达，恢复记录未清除：{error}"));
        return Ok((delivery, false));
    }
    Ok((delivery, true))
}

struct Task {
    index: u32,
    device: Value,
    paths: Vec<String>,
    journal: Option<Arc<Journal>>,
    recovery_id: Option<String>,
    menu: bool,
    stop: Arc<AtomicBool>,
    pausing: bool,
    state: &'static str,
    detail: String,
    percent: u64,
    warning: String,
}

impl Task {
    fn live(&self) -> bool {
        matches!(self.state, "传输中" | "已暂停" | "排队中")
    }

    fn can_pause(&self) -> bool {
        self.state == "传输中" && !self.stop.load(Ordering::Relaxed)
    }

    fn validate_destination(&self, device: &Value) -> Result<()> {
        ensure!(
            ["id", "host", "user", "port", "folder"]
                .iter()
                .all(|&k| self.device[k] == device[k]),
            "目标主机或接收目录已变更，请重新选择发送目标"
        );
        ensure!(
            device["send"] == true && (!self.menu || device["menu"] == true),
            "目标权限已撤销"
        );
        Ok(())
    }

    fn run(&mut self, tx: Sender<Event>, wake: Arc<dyn Fn() + Send + Sync>) -> Result<()> {
        let journal = self.journal.clone().context("缺少传输恢复记录")?;
        let (index, device, paths, stop) = (
            self.index,
            self.device.clone(),
            self.paths.clone(),
            self.stop.clone(),
        );
        thread::Builder::new().spawn(move || {
            // A failed transfer thread must not leave a permanently busy tray.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                worker(index, device, paths, stop, &tx, &*wake, &journal)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("文件发送线程意外退出")));
            let _ = tx.send(Event::Done(index, result));
            wake();
        })?;
        self.state = "传输中";
        Ok(())
    }

    fn interrupted(&mut self, error: String) {
        if self.pausing {
            self.state = "已暂停";
            self.detail = format!(
                "待发 {} 项 · 继续时校验并从「{}」续传",
                self.paths.len(),
                self.paths[0]
            );
        } else if self.stop.load(Ordering::Relaxed) {
            self.state = "已取消";
            self.percent = 0;
            self.detail = format!(
                "重新选择未完成的 {} 项发送到同一目录可续传",
                self.paths.len()
            );
        } else {
            self.state = "失败";
            self.percent = 0;
            self.detail = error;
        }
    }

    fn notice(&self) -> String {
        let text = if self.warning.is_empty() {
            &self.detail
        } else {
            &self.warning
        };
        format!(
            "LANHub · {} · {} · {}",
            self.state,
            self.device["name"].as_str().unwrap_or(""),
            text.chars().take(140).collect::<String>()
        )
    }
}

enum Event {
    Progress(u32, u64, String),
    Done(u32, Result<(Delivery, bool)>),
}

/// Blocking SFTP and persistence happen outside the controller thread.
fn worker(
    index: u32,
    device: Value,
    paths: Vec<String>,
    stop: Arc<AtomicBool>,
    tx: &Sender<Event>,
    wake: &dyn Fn(),
    journal: &Journal,
) -> Result<(Delivery, bool)> {
    let started = Instant::now();
    let mut last: Option<Instant> = None;
    let mut report = |done: u64, total: u64, name: &str| {
        let now = Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < Duration::from_millis(150)) {
            return;
        }
        last = Some(now);
        let pct = ((done as u128 * 100) / total.max(1) as u128).min(99) as u64;
        let mib = done as f64 / 1048576.;
        let speed = mib / now.duration_since(started).as_secs_f64().max(0.001);
        let text = format!(
            "{name}  ·  {mib:.1}/{:.1} MiB  ·  {speed:.1} MiB/s",
            total as f64 / 1048576.
        );
        let _ = tx.send(Event::Progress(index, pct, text));
        wake();
    };
    run_upload(
        &device,
        &paths,
        &mut report,
        &|| stop.load(Ordering::Relaxed),
        journal,
    )
}

pub struct Jobs {
    rows: Vec<Task>,
    waiting: VecDeque<u32>,
    preparer: Option<Sender<std::sync::Weak<Journal>>>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
    next: Option<u32>,
    notices: Vec<String>,
    pub last: String,
}

impl Default for Jobs {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            rows: Vec::new(),
            wake: Arc::new(|| ()),
            waiting: VecDeque::new(),
            preparer: None,
            tx,
            rx,
            next: None,
            notices: Vec::new(),
            last: String::new(),
        }
    }
}

/// Compare the confirmation dialog's scalar fields against the persisted grant.
/// Snapshot defaults must agree with older device files that omitted a field.
fn matches_expected(device: &Value, expected: &Value) -> bool {
    ["host", "user", "folder"]
        .iter()
        .all(|key| expected[*key].as_str() == Some(device[*key].as_str().unwrap_or("")))
        && expected["port"].as_u64() == Some(device["port"].as_u64().unwrap_or(0))
}

impl Jobs {
    /// Deliver progress to the owner without polling or coupling jobs to its IPC.
    pub fn on_change(&mut self, wake: impl Fn() + Send + Sync + 'static) {
        self.wake = Arc::new(wake);
    }

    /// Existing uploads must also honor explicit revocation. A changed folder
    /// applies to later batches, whereas changing the SSH target revokes this one.
    pub fn enforce_permissions(&mut self, cfg: &Value) {
        for row in &mut self.rows {
            if !matches!(row.state, "传输中" | "排队中") {
                continue;
            }
            let authorized = config::find(cfg, &row.device["id"]).is_ok_and(|d| {
                d["send"] == true
                    && (!row.menu || d["menu"] == true)
                    && ["host", "port", "user"]
                        .iter()
                        .all(|&field| row.device[field] == d[field])
            });
            if !authorized {
                row.pausing = false;
                row.stop.store(true, Ordering::Relaxed);
                // Re-enabling a grant before this slot opens must not send an
                // old selection. Remove queued work just like a user cancel.
                if row.state == "排队中" {
                    self.waiting.retain(|&index| index != row.index);
                    row.state = "已取消";
                    row.detail = "目标权限已撤销，请重新选择发送目标".into();
                    if let Some(journal) = &row.journal
                        && let Err(error) = journal.cancel()
                    {
                        row.warning = format!("任务已取消，恢复记录未清除：{error}");
                    }
                    self.last = row.state.into();
                    self.notices.push(row.notice());
                }
            }
        }
    }

    /// A paused upload can hold the worker open indefinitely. Keep all live
    /// selections, but release terminal batches and cap transient messages.
    fn compact(&mut self) {
        let mut discard = self
            .rows
            .iter()
            .filter(|r| !r.live())
            .count()
            .saturating_sub(MAX_FINISHED);
        self.rows.retain_mut(|row| {
            if row.live() {
                return true;
            }
            if discard > 0 {
                discard -= 1;
                return false;
            }
            row.paths = Vec::new();
            row.journal = None;
            true
        });
    }

    pub fn active(&self) -> usize {
        self.rows
            .iter()
            .filter(|t| matches!(t.state, "传输中" | "排队中"))
            .count()
    }

    pub fn paused(&self) -> bool {
        self.rows.iter().any(|t| t.state == "已暂停")
    }

    /// Never derive a task index from the current row count. A stale button
    /// from a previous worker must not predict the new worker's first index.
    fn allocate(&mut self) -> Result<u32> {
        let index = match self.next {
            Some(i) => i,
            None => u32::from_str_radix(&config::random_id()?[..8], 16)? & i32::MAX as u32,
        };
        self.next = Some((index + 1) & i32::MAX as u32);
        Ok(index)
    }

    fn start(
        &mut self,
        device: Value,
        paths: Vec<String>,
        menu: bool,
        resume: Option<usize>,
        journal: Option<Arc<Journal>>,
    ) -> Result<()> {
        ensure!(
            device["send"] == true && (!menu || device["menu"] == true),
            "目标权限已撤销"
        );
        let index = if let Some(row) = resume {
            let old = &self.rows[row];
            ensure!(old.state == "已暂停", "任务未暂停");
            old.validate_destination(&device)?;
            old.index
        } else {
            let live = self.rows.iter().filter(|r| r.live());
            ensure!(
                live.clone().count() < MAX_RUNNING + MAX_WAITING,
                "队列已满，请完成或取消已有任务"
            );
            let selected = live
                .flat_map(|t| &t.paths)
                .chain(&paths)
                .map(|p| p.len() + std::mem::size_of::<String>())
                .sum::<usize>();
            ensure!(
                selected <= MAX_SELECTION_BYTES,
                "待发路径列表过大，请分批发送或直接选择目录"
            );
            self.allocate()?
        };
        let mut task = Task {
            index,
            device,
            paths,
            recovery_id: journal.as_ref().map(|j| j.id.clone()),
            journal,
            menu,
            stop: Arc::new(AtomicBool::new(false)),
            pausing: false,
            state: "排队中",
            percent: 0,
            detail: if resume.is_some() {
                "正在检查续传进度…"
            } else {
                "正在连接…"
            }
            .into(),
            warning: String::new(),
        };
        if self.active() < MAX_RUNNING && self.waiting.is_empty() {
            task.run(self.tx.clone(), self.wake.clone())?;
        } else {
            ensure!(self.waiting.len() < MAX_WAITING, "队列已满，请稍后发送");
            if let Some(journal) = task.journal.as_ref() {
                if self.preparer.is_none() {
                    self.preparer = Some(recovery::preparer()?);
                }
                self.preparer
                    .as_ref()
                    .unwrap()
                    .send(Arc::downgrade(journal))
                    .map_err(|_| anyhow::anyhow!("无法准备排队任务"))?;
            }
            self.waiting.push_back(index);
        }
        if let Some(row) = resume {
            self.rows[row] = task;
        } else {
            self.rows.push(task);
        }
        self.last.clear();
        Ok(())
    }

    /// A queued task can outlive a settings edit. Resolve grants again before
    /// opening SSH, and never silently retarget an already selected batch.
    fn dispatch(&mut self, notices: &mut Vec<String>) {
        if self.waiting.is_empty() {
            return;
        }
        let mut running = self.rows.iter().filter(|row| row.state == "传输中").count();
        while running < MAX_RUNNING {
            let Some(index) = self.waiting.pop_front() else {
                break;
            };
            let Some(task) = self
                .rows
                .iter_mut()
                .find(|t| t.index == index && t.state == "排队中")
            else {
                continue;
            };
            let result = (|| -> Result<()> {
                let device = config::find(&config::load()?, &task.device["id"])?.clone();
                task.validate_destination(&device)?;
                task.device = device;
                task.run(self.tx.clone(), self.wake.clone())
            })();
            if let Err(error) = result {
                if let Some(journal) = task.journal.as_ref() {
                    let _ = journal.changed();
                }
                task.interrupted(error.to_string());
                self.last = task.state.into();
                notices.push(task.notice());
            } else {
                running += 1;
            }
        }
    }

    /// Resolve persisted grants at dispatch time, including on every resume.
    pub fn request(&mut self, req: &Value) -> Result<()> {
        let op = req["op"].as_str().context("无效的任务操作")?;
        if matches!(op, "recoverTransfer" | "forgetTransfer") {
            let journal = Journal::claim(Path::new("."), req)?;
            if op == "forgetTransfer" {
                journal.remove()?;
                self.rows
                    .retain(|r| r.recovery_id.as_ref() != Some(&journal.id));
                return Ok(());
            }
            let (device, paths, menu) = journal.restore(&config::load()?)?;
            let id = journal.id.clone();
            self.start(device, paths, menu, None, Some(journal))?;
            self.rows
                .retain(|r| r.live() || r.recovery_id.as_ref() != Some(&id));
            return Ok(());
        }
        if matches!(op, "send" | "send-id") {
            let paths: Vec<String> =
                serde_json::from_value(req["paths"].clone()).context("本地路径无效")?;
            ensure!(
                !paths.is_empty()
                    && paths
                        .iter()
                        .all(|s| Path::new(s).is_absolute() && !s.contains('\0')),
                "请选择本机绝对路径"
            );
            let device = config::find(&config::load()?, &req["deviceId"])?.clone();
            if let Some(expected) = req.get("expected") {
                ensure!(
                    matches_expected(&device, expected),
                    "目标配置已变化，请重新选择并确认发送"
                );
            }
            let menu = op == "send-id";
            let journal = Journal::create(Path::new("."), &device, &paths, menu)?;
            let result = self.start(device, paths, menu, None, Some(journal.clone()));
            if result.is_err() {
                journal.remove()?;
            }
            return result;
        }
        let id = req["index"].as_u64().context("任务不存在")?;
        let pos = self
            .rows
            .iter()
            .position(|t| t.index as u64 == id)
            .context("任务不存在")?;
        let row = &mut self.rows[pos];
        match op {
            "pause" => {
                ensure!(row.can_pause(), "当前任务无法暂停");
                row.pausing = true;
                row.stop.store(true, Ordering::Relaxed);
            }
            "cancel" => {
                row.pausing = false;
                if row.state == "传输中" {
                    row.stop.store(true, Ordering::Relaxed);
                } else if matches!(row.state, "已暂停" | "排队中") {
                    if let Some(journal) = &row.journal {
                        journal.cancel()?;
                    }
                    self.waiting.retain(|&index| index != row.index);
                    row.state = "已取消";
                    row.detail = "可重新选择未完成的文件或文件夹继续发送".into();
                    row.percent = 0;
                    self.last = row.state.into();
                    self.notices.push(row.notice());
                }
            }
            "resume" => {
                let device = config::find(&config::load()?, &row.device["id"])?.clone();
                let (paths, menu) = (row.paths.clone(), row.menu);
                let journal = row.journal.clone();
                return self.start(device, paths, menu, Some(pos), journal);
            }
            _ => bail!("无效的任务操作"),
        }
        Ok(())
    }

    /// Consume terminal events exactly once. A successful rename always wins
    /// over a late cancellation. Only durable rows disappear into history.
    pub fn poll(&mut self) -> Vec<String> {
        let mut notices = std::mem::take(&mut self.notices);
        for event in self.rx.try_iter() {
            let index = match event {
                Event::Progress(i, ..) | Event::Done(i, ..) => i,
            };
            let Some(pos) = self.rows.iter().position(|t| t.index == index) else {
                continue;
            };
            let row = &mut self.rows[pos];
            let Event::Done(_, result) = event else {
                if let Event::Progress(_, percent, label) = event {
                    row.percent = percent;
                    row.detail = label;
                }
                continue;
            };
            let mut in_history = false;
            match result {
                Ok((delivery, _)) if delivery.incomplete => {
                    row.paths.drain(..delivery.paths.len());
                    row.warning = delivery.warning;
                    row.interrupted(format!(
                        "未完成 {} 项，从「{}」开始",
                        row.paths.len(),
                        row.paths[0]
                    ));
                }
                Ok((delivery, saved)) => {
                    in_history = saved;
                    row.state = "完成";
                    row.percent = 100;
                    row.detail = if delivery.paths.len() == 1 {
                        delivery.paths[0].clone()
                    } else {
                        format!("已送达 {} 项", delivery.paths.len())
                    };
                    row.warning = delivery.warning;
                }
                Err(error) => row.interrupted(error.to_string()),
            }
            if row.state != "完成"
                && let Some(journal) = &row.journal
            {
                let status = if row.state == "已取消" {
                    journal.cancel()
                } else {
                    journal.interrupted(row.state == "已暂停")
                };
                if let Err(error) = status {
                    // An outstanding RENAME takes precedence over a later
                    // pause/cancel and any lengthy partial-delivery warning.
                    row.state = "需核对";
                    row.detail = "请先核对接收目录，避免重复发送。".into();
                    row.warning = format!("{error} · {}", row.warning);
                }
            }
            self.last = row.state.into();
            notices.push(row.notice());
            if in_history {
                self.rows.remove(pos);
            }
        }
        self.dispatch(&mut notices);
        self.compact();
        notices
    }

    pub fn snapshot(&self) -> Value {
        Value::Array(self.rows.iter().rev().map(|t| {
            let mut row = json!({
                "index":t.index, "direction":"out", "target":t.device["name"], "deviceId":t.device["id"], "progress":t.percent,
                "canPause":t.can_pause(), "detail":t.detail.chars().take(400).collect::<String>(), "state":t.state
            });
            if !t.warning.is_empty() {
                row["warning"] = json!(t.warning.chars().take(400).collect::<String>());
            }
            if let Some(id) = &t.recovery_id {
                row["recoveryId"] = json!(id);
            }
            let first = t.paths.first().and_then(|p| Path::new(p).file_name())
                .map(|s| s.to_string_lossy().chars().take(110).collect::<String>()).unwrap_or_default();
            row["itemCount"] = json!(t.paths.len());
            row["firstName"] = json!(first);
            if let Some(position) = self.waiting.iter().position(|&index| index == t.index) {
                row["detail"] = json!(format!("队列第 {} 位 · 最多同时发送 {MAX_RUNNING} 个任务", position + 1));
            }
            row
        }).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_confirmation_cannot_follow_a_changed_destination() {
        let expected = json!({"host":"lab","user":"","folder":"~/LANHub","port":0});
        let device = json!({"host":"lab","folder":"~/LANHub"});
        assert!(matches_expected(&device, &expected));
        for key in ["host", "user", "folder", "port"] {
            let mut changed = device.clone();
            changed[key] = if key == "port" {
                json!(2222)
            } else {
                json!("changed")
            };
            assert!(!matches_expected(&changed, &expected));
        }
    }

    #[test]
    fn compatible_destination() {
        assert_eq!(
            destination(&json!({"host":"example"})),
            "1d559953f322a348c3f8a114cc65d871fa8518f173973e997fc904b2eb697db1"
        );
        assert_eq!(
            destination(&json!({"host":"电脑 乙","user":"it","port":22,"name":"测试"})),
            "9177591b5d71333e522b58b9881d834c75245e9567c8a8f0120cc4a4cec67db0"
        );
    }

    #[test]
    fn concurrent_history_writers() -> Result<()> {
        let root = std::env::temp_dir().join(format!("lanhub-history-{}", config::random_id()?));
        fs::create_dir(&root)?;
        let device = json!({"host":"host","id":"target","cert":"secret"});
        let path = root.join("sent.json");
        thread::scope(|scope| {
            for i in 0..4 {
                let root = &root;
                let device = &device;
                scope.spawn(move || {
                    for k in 0..6 {
                        append(root, device, &[format!("/file-{i}-{k}")], "").unwrap();
                    }
                });
            }
        });
        let rows = read_sent(&path)?;
        assert_eq!(rows.len(), 24);
        assert!(
            rows.iter()
                .all(|d| d["destination"] == destination(&device) && d.get("cert").is_none())
        );
        fs::write(&path, b"broken")?;
        assert!(append(&root, &device, &["/new".into()], "").is_err());
        assert_eq!(fs::read(path)?, b"broken");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    fn fake_task(jobs: &mut Jobs) -> u32 {
        let index = jobs.allocate().unwrap();
        jobs.rows.push(Task {
            index,
            device: json!({"host":"host","name":"test","cert":"secret","send":true,"menu":true}),
            paths: vec!["a".into()],
            journal: None,
            recovery_id: None,
            menu: true,
            stop: Arc::new(AtomicBool::new(false)),
            pausing: false,
            state: "传输中",
            detail: String::new(),
            percent: 0,
            warning: String::new(),
        });
        index
    }

    #[test]
    fn active_jobs_honor_current_device_and_menu_grants() {
        let mut jobs = Jobs::default();
        fake_task(&mut jobs);
        fake_task(&mut jobs);
        let queued = fake_task(&mut jobs);
        jobs.rows[2].state = "排队中";
        jobs.waiting.push_back(queued);
        for job in &mut jobs.rows {
            job.device["id"] = json!("sample");
        }
        jobs.rows[1].menu = false;
        let mut cfg = json!({"devices":[jobs.rows[0].device]});
        cfg["devices"][0]["folder"] = json!("~/new");
        jobs.enforce_permissions(&cfg);
        assert!(jobs.rows.iter().all(|r| !r.stop.load(Ordering::Relaxed)));
        cfg["devices"][0]["menu"] = json!(false);
        jobs.enforce_permissions(&cfg);
        assert!(jobs.rows[0].stop.load(Ordering::Relaxed));
        assert!(!jobs.rows[1].stop.load(Ordering::Relaxed));
        assert!(jobs.waiting.is_empty());
        assert_eq!(jobs.rows[2].state, "已取消");
        cfg["devices"][0]["menu"] = json!(true);
        jobs.enforce_permissions(&cfg);
        assert_eq!(jobs.poll().len(), 1);
        assert_eq!(jobs.active(), 2);
        cfg["devices"][0]["send"] = json!(false);
        jobs.enforce_permissions(&cfg);
        assert!(jobs.rows[1].stop.load(Ordering::Relaxed));
    }

    #[test]
    fn rotates_oldest_history_under_size_and_count_limits() -> Result<()> {
        let rows = (0..120)
            .map(|i| json!({"id":i, "path":"中文"}))
            .collect::<Vec<_>>();
        let newest = serde_json::to_vec(&rows[..3])?;
        assert_eq!(encode_history(&rows, newest.len() as u64)?, newest);
        assert_eq!(
            encode_history(&rows, MAX_BYTES)?,
            serde_json::to_vec(&rows[..MAX_RECORDS])?
        );
        assert!(encode_history(&rows, 2).is_err());
        Ok(())
    }

    #[test]
    fn paused_batch_only_requeues_unpublished_items_and_can_cancel_in_queue() -> Result<()> {
        let mut jobs = Jobs::default();
        let id = fake_task(&mut jobs);
        jobs.rows[0].paths = vec!["a".into(), "b".into(), "c".into()];
        assert_eq!(jobs.snapshot()[0]["canPause"], true);
        jobs.request(&json!({"op":"pause", "index":id}))?;
        let partial = Delivery {
            paths: vec!["/a (1)".into()],
            incomplete: true,
            warning: "部分送达 1/3 项".into(),
        };
        jobs.tx.send(Event::Done(id, Ok((partial, true)))).unwrap();
        assert!(jobs.poll()[0].contains("部分送达 1/3"));
        assert_eq!(jobs.rows[0].paths, ["b", "c"]);
        assert_eq!(jobs.snapshot()[0]["state"], "已暂停");
        for _ in 0..MAX_RUNNING {
            fake_task(&mut jobs);
        }
        let device = jobs.rows[0].device.clone();
        let paths = jobs.rows[0].paths.clone();
        jobs.start(device.clone(), paths, true, Some(0), None)?;
        assert_eq!(jobs.rows[0].paths, ["b", "c"]);
        assert_eq!(jobs.rows[0].state, "排队中");
        assert_eq!(jobs.active(), MAX_RUNNING + 1);
        assert_eq!(jobs.waiting.front(), Some(&id));
        jobs.start(device.clone(), vec!["other".into()], true, None, None)?;
        assert!(
            jobs.snapshot()[0]["detail"]
                .as_str()
                .unwrap()
                .contains("第 2 位")
        );
        for revoked in ["send", "menu", "folder", "id", "user", "host", "port"] {
            let mut stale = device.clone();
            stale[revoked] = json!(false);
            assert!(jobs.rows[0].validate_destination(&stale).is_err());
        }
        jobs.request(&json!({"op":"cancel", "index":id}))?;
        assert_eq!(jobs.waiting.len(), 1);
        assert_eq!(jobs.rows[0].state, "已取消");
        assert!(
            jobs.snapshot()[0]["detail"]
                .as_str()
                .unwrap()
                .contains("第 1 位")
        );
        assert_eq!(jobs.poll().len(), 1);
        Ok(())
    }

    #[test]
    fn partial_history_does_not_hide_failure_or_cancellation() -> Result<()> {
        for cancelled in [false, true] {
            let mut jobs = Jobs::default();
            let id = fake_task(&mut jobs);
            jobs.rows[0].paths.push("b".into());
            if cancelled {
                jobs.request(&json!({"op":"cancel","index":id}))?;
            }
            let partial = Delivery {
                paths: vec!["/a".into()],
                incomplete: true,
                warning: "仅重发未完成的 1 项".into(),
            };
            jobs.tx.send(Event::Done(id, Ok((partial, true)))).unwrap();
            assert!(jobs.poll()[0].contains("仅重发未完成"));
            assert_eq!(
                jobs.snapshot()[0]["state"],
                if cancelled { "已取消" } else { "失败" }
            );
            assert!(jobs.rows[0].paths.is_empty());
            if !cancelled {
                assert!(jobs.rows[0].detail.contains("「b」"));
            }
            assert_eq!(jobs.active(), 0);
        }
        Ok(())
    }

    #[test]
    fn long_lived_pause_never_accumulates_finished_selections() {
        let mut jobs = Jobs::default();
        let paused = fake_task(&mut jobs);
        jobs.rows[0].state = "已暂停";
        for _ in 0..130 {
            fake_task(&mut jobs);
            jobs.rows.last_mut().unwrap().state = "失败";
        }
        jobs.poll();
        assert_eq!(jobs.rows.len(), MAX_FINISHED + 1);
        assert_eq!(jobs.rows[0].index, paused);
        assert_eq!(jobs.rows[0].paths, ["a"]);
        assert!(jobs.rows[1..].iter().all(|r| r.paths.is_empty()));
    }

    #[test]
    fn cancelled_ambiguous_rename_prioritizes_manual_review() -> Result<()> {
        use crate::transfer::Checkpoint;
        let mut jobs = Jobs::default();
        let id = fake_task(&mut jobs);
        let root = std::env::temp_dir().join(format!("lanhub-publish-{}", config::random_id()?));
        fs::create_dir(&root)?;
        let row = &mut jobs.rows[0];
        row.device["id"] = json!(config::random_id()?);
        row.paths = vec![
            root.join("first").to_str().unwrap().into(),
            root.join("next").to_str().unwrap().into(),
        ];
        let j = Journal::create(&root, &row.device, &row.paths, true)?;
        j.begin()?;
        j.publishing("/inbox/next")?;
        row.journal = Some(j);
        jobs.request(&json!({"op":"cancel","index":id}))?;
        let partial = Delivery {
            incomplete: true,
            paths: vec!["/inbox/first".into()],
            warning: "x".repeat(800),
        };
        jobs.tx.send(Event::Done(id, Ok((partial, true)))).unwrap();
        assert!(jobs.poll()[0].contains("改名结果未知"));
        let summary = jobs.snapshot();
        assert_eq!(summary[0]["state"], "需核对");
        assert!(!summary[0]["detail"].as_str().unwrap().contains("重新选择"));
        assert!(
            summary[0]["warning"]
                .as_str()
                .unwrap()
                .starts_with("改名结果未知")
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn stable_indices_and_grants() -> Result<()> {
        let mut jobs = Jobs::default();
        let first = fake_task(&mut jobs);
        let second = fake_task(&mut jobs);
        assert_ne!(first, second);
        assert!(i32::try_from(first).is_ok());
        assert_eq!(jobs.active(), 2);
        assert!(!jobs.snapshot().to_string().contains("secret"));
        jobs.request(&json!({"op":"pause","index":first}))?;
        assert!(jobs.request(&json!({"op":"pause","index":first})).is_err());
        jobs.tx
            .send(Event::Progress(first, 62, "progress".into()))
            .unwrap();
        jobs.tx
            .send(Event::Done(first, Err(anyhow::anyhow!("stop"))))
            .unwrap();
        jobs.tx
            .send(Event::Done(
                second,
                Ok((
                    Delivery {
                        paths: vec!["/result".into()],
                        ..Delivery::default()
                    },
                    true,
                )),
            ))
            .unwrap();
        assert_eq!(jobs.poll().len(), 2);
        assert!(jobs.poll().is_empty());
        assert!(jobs.paused());
        assert_eq!(jobs.active(), 0);
        assert_eq!(jobs.snapshot()[0]["progress"], 62);
        assert!(
            jobs.request(&json!({"op":"cancel","index":second}))
                .is_err()
        );
        for field in ["host", "user", "folder", "port", "send", "menu"] {
            let mut device = jobs.rows[0].device.clone();
            device[field] = json!(false);
            assert!(
                jobs.start(device, vec!["a".into()], true, Some(0), None)
                    .is_err()
            );
            assert!(jobs.paused());
        }
        jobs.request(&json!({"op":"cancel","index":first}))?;
        assert_eq!(jobs.poll().len(), 1);
        assert!(!jobs.paused());
        assert_eq!(jobs.last, "已取消");
        Ok(())
    }
}
