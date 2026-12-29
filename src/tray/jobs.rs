//! Background uploads, cooperative pause/resume, and serialized delivery history.
use crate::{config, records, transfer};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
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
    rows.truncate(MAX_RECORDS - 1);
    rows.insert(0, item);
    let bytes = serde_json::to_vec(&rows)?;
    ensure!(bytes.len() as u64 <= MAX_BYTES, "发送记录过大");
    config::put(path, bytes)
}

pub fn record_sent(device: &Value, paths: &[String], warning: &str) -> Result<()> {
    append(Path::new("."), device, paths, warning)
}

struct Task {
    index: u32,
    device: Value,
    paths: Vec<String>,
    menu: bool,
    stop: Arc<AtomicBool>,
    pausing: bool,
    state: &'static str,
    detail: String,
    percent: u64,
    warning: String,
}

impl Task {
    fn can_pause(&self) -> bool {
        self.state == "传输中" && self.paths.len() == 1 && !self.stop.load(Ordering::Relaxed)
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
    Done(u32, Result<(Vec<String>, String)>, bool),
}

/// Blocking SFTP and persistence happen outside the controller thread.
fn worker(
    index: u32,
    device: Value,
    paths: Vec<String>,
    stop: Arc<AtomicBool>,
    tx: &Sender<Event>,
    wake: &dyn Fn(),
) {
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
    let mut result = transfer::upload(&device, &paths, &mut report, &|| {
        stop.load(Ordering::Relaxed)
    });
    let mut saved = false;
    if let Ok((targets, warning)) = &mut result {
        match record_sent(&device, targets, warning) {
            Ok(()) => saved = true,
            Err(error) => {
                if !warning.is_empty() {
                    warning.push_str(" · ");
                }
                let _ = write!(warning, "发送记录未保存：{error}");
            }
        }
    }
    let _ = tx.send(Event::Done(index, result, saved));
}

pub struct Jobs {
    rows: Vec<Task>,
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
            tx,
            rx,
            next: None,
            notices: Vec::new(),
            last: String::new(),
        }
    }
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
            if row.state != "传输中" {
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
            }
        }
    }

    pub fn active(&self) -> usize {
        self.rows.iter().filter(|t| t.state == "传输中").count()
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
    ) -> Result<()> {
        ensure!(
            device["send"] == true && (!menu || device["menu"] == true),
            "目标权限已撤销"
        );
        let index = if let Some(row) = resume {
            let old = &self.rows[row];
            ensure!(old.state == "已暂停", "任务未暂停");
            ensure!(
                ["host", "user", "port", "folder"]
                    .iter()
                    .all(|&k| old.device[k] == device[k]),
                "目标主机或接收目录已变更，请重新选择发送目标"
            );
            old.index
        } else {
            self.allocate()?
        };
        let task = Task {
            index,
            device: device.clone(),
            paths: paths.clone(),
            menu,
            stop: Arc::new(AtomicBool::new(false)),
            pausing: false,
            state: "传输中",
            percent: 0,
            detail: if resume.is_some() {
                "正在检查续传进度…"
            } else {
                "正在连接…"
            }
            .into(),
            warning: String::new(),
        };
        let stop = task.stop.clone();
        let tx = self.tx.clone();
        let wake = self.wake.clone();
        thread::Builder::new().spawn(move || {
            // A failed transfer thread must not leave a permanently busy tray.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                worker(index, device, paths, stop, &tx, &*wake)
            }));
            if result.is_err() {
                let _ = tx.send(Event::Done(
                    index,
                    Err(anyhow::anyhow!("文件发送线程意外退出")),
                    false,
                ));
            }
            wake();
        })?;
        if let Some(row) = resume {
            self.rows[row] = task;
        } else {
            self.rows.push(task);
        }
        self.last.clear();
        Ok(())
    }

    /// Resolve persisted grants at dispatch time, including on every resume.
    pub fn request(&mut self, req: &Value) -> Result<()> {
        let op = req["op"].as_str().context("无效的任务操作")?;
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
            return self.start(device, paths, op == "send-id", None);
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
                } else if row.state == "已暂停" {
                    row.state = "已取消";
                    row.detail = "可重新选择原文件或文件夹继续发送".into();
                    row.percent = 0;
                    self.last = row.state.into();
                    self.notices.push(row.notice());
                }
            }
            "resume" => {
                let device = config::find(&config::load()?, &row.device["id"])?.clone();
                let (paths, menu) = (row.paths.clone(), row.menu);
                return self.start(device, paths, menu, Some(pos));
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
            let Event::Done(_, result, saved) = event else {
                if let Event::Progress(_, percent, label) = event {
                    row.percent = percent;
                    row.detail = label;
                }
                continue;
            };
            match result {
                Ok((paths, warning)) => {
                    row.state = "完成";
                    row.percent = 100;
                    row.detail = paths.join(" · ");
                    row.warning = warning;
                }
                Err(_) if row.pausing => {
                    row.state = "已暂停";
                    row.detail = format!("{} · 继续时将校验已传内容", row.paths[0]);
                }
                Err(_) if row.stop.load(Ordering::Relaxed) => {
                    row.state = "已取消";
                    row.percent = 0;
                    row.detail = "重新发送原文件或文件夹到同一目录可续传未完成的项目".into();
                }
                Err(error) => {
                    row.state = "失败";
                    row.percent = 0;
                    row.detail = error.to_string();
                }
            }
            self.last = row.state.into();
            notices.push(row.notice());
            if saved {
                self.rows.remove(pos);
            }
        }
        notices
    }

    pub fn snapshot(&self) -> Value {
        Value::Array(self.rows.iter().rev().map(|t| {
            let mut row = json!({
                "index":t.index, "direction":"out", "target":t.device["name"], "progress":t.percent,
                "canPause":t.can_pause(), "detail":t.detail, "state":t.state
            });
            if !t.warning.is_empty() {
                row["warning"] = json!(t.warning);
            }
            row
        }).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        cfg["devices"][0]["send"] = json!(false);
        jobs.enforce_permissions(&cfg);
        assert!(jobs.rows[1].stop.load(Ordering::Relaxed));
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
            .send(Event::Done(first, Err(anyhow::anyhow!("stop")), false))
            .unwrap();
        jobs.tx
            .send(Event::Done(
                second,
                Ok((vec!["/result".into()], String::new())),
                true,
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
            assert!(jobs.start(device, vec!["a".into()], true, Some(0)).is_err());
            assert!(jobs.paused());
        }
        jobs.request(&json!({"op":"cancel","index":first}))?;
        assert_eq!(jobs.poll().len(), 1);
        assert!(!jobs.paused());
        assert_eq!(jobs.last, "已取消");
        Ok(())
    }
}
