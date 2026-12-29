//! Private, per-batch recovery journal. A process holds the lease while it
//! owns a queued, active or paused batch. Only a confirmed request can adopt
//! a released lease. No SSH credentials are serialized.
#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;

use crate::recovery_format::{META_LIMIT, Manifest, Phase, open_lock};
use crate::{
    config, records, sftp,
    transfer::{self, Checkpoint},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{self, Sender},
    },
    thread,
};

const SOURCE_LIMIT: u64 = 64 * 1024 * 1024;

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn grant(device: &Value, menu: bool) -> String {
    digest(
        json!([
            device["id"],
            device["host"],
            device["user"],
            device["port"],
            device["folder"],
            device["receipt_dir"],
            device["send"],
            menu,
            menu && device["menu"] == true
        ])
        .to_string()
        .as_bytes(),
    )
}

fn authorized(manifest: &Manifest, device: &Value) -> bool {
    device["send"] == true
        && (!manifest.menu || device["menu"] == true)
        && manifest.grant == grant(device, manifest.menu)
}

fn validate_paths(paths: &[String]) -> Result<()> {
    ensure!(
        !paths.is_empty()
            && paths.iter().all(|s| {
                let path = Path::new(s);
                path.is_absolute() && !s.contains('\0') && path.file_name().is_some()
            }),
        "本机源路径无效"
    );
    Ok(())
}

pub(super) struct Journal {
    pub id: String,
    dir: PathBuf,
    lock: File,
    state: Mutex<Manifest>,
    resolving: Mutex<()>,
    preparing: AtomicBool,
    removed: AtomicBool,
}

impl Drop for Journal {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
        if self.removed.load(Relaxed) {
            let _ = fs::remove_file(self.path("lock"));
        }
    }
}

impl Journal {
    fn path(&self, suffix: &str) -> PathBuf {
        self.dir.join(format!("{}.{suffix}", self.id))
    }

    fn state(&self) -> Result<std::sync::MutexGuard<'_, Manifest>> {
        self.state
            .lock()
            .map_err(|_| anyhow::anyhow!("恢复记录不可用"))
    }

    fn save(&self, row: &Manifest) -> Result<()> {
        let bytes = serde_json::to_vec(row)?;
        ensure!(bytes.len() as u64 <= META_LIMIT, "恢复记录过大");
        let path = self.path("json");
        config::put(&path, bytes).context("无法保存传输恢复记录")?;
        // Make the uncertainty marker durable before requesting RENAME.
        // Losing a later success update can then only require manual review.
        if row.phase == Phase::Publishing {
            let mut options = fs::OpenOptions::new();
            options.write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.custom_flags(0x0020_0000);
            }
            options.open(path)?.sync_all().context("无法同步发布记录")?;
            #[cfg(unix)]
            File::open(&self.dir)?
                .sync_all()
                .context("无法同步恢复目录")?;
        }
        Ok(())
    }

    fn update(&self, f: impl FnOnce(&mut Manifest) -> Result<()>) -> Result<()> {
        let mut current = self.state()?;
        ensure!(!self.removed.load(Relaxed), "恢复记录已移除");
        let mut next = current.clone();
        f(&mut next)?;
        next.generation = config::random_id()?;
        self.save(&next)?;
        *current = next;
        Ok(())
    }

    pub fn create(root: &Path, device: &Value, paths: &[String], menu: bool) -> Result<Arc<Self>> {
        validate_paths(paths)?;
        let id = config::random_id()?;
        let dir = root.join("pending");
        let sources = serde_json::to_vec(paths)?;
        ensure!(sources.len() as u64 <= SOURCE_LIMIT, "源路径列表过大");
        let device_id = device["id"]
            .as_str()
            .filter(|s| records::identifier(s))
            .context("设备编号无效")?;
        let state = Manifest {
            version: 1,
            device: device_id.into(),
            target: device["name"].as_str().unwrap_or("").to_owned(),
            folder: device["folder"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("~/LANHub")
                .to_owned(),
            menu,
            grant: grant(device, menu),
            effective: String::new(),
            selection: digest(&sources),
            stamp: String::new(),
            first: paths[0].clone(),
            total: paths.len(),
            completed: 0,
            phase: Phase::Queued,
            publishing: String::new(),
            last_published: String::new(),
            generation: config::random_id()?,
        };
        ensure!(authorized(&state, device), "目标权限已撤销");
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&dir)?;
        let lock = open_lock(&dir, &id, true)?;
        lock.try_lock().context("恢复记录正忙")?;
        let task = Arc::new(Self {
            id,
            dir,
            lock,
            state: Mutex::new(state),
            resolving: Mutex::new(()),
            preparing: AtomicBool::new(true),
            removed: AtomicBool::new(false),
        });
        config::put(task.path("sources"), sources)
            .inspect_err(|_| task.removed.store(true, Relaxed))?;
        if let Err(error) = task.save(&*task.state()?) {
            let _ = fs::remove_file(task.path("sources"));
            task.removed.store(true, Relaxed);
            return Err(error);
        }
        Ok(task)
    }

    /// The only caller-provided data used to find a journal is a checked ID.
    /// A stale confirmation cannot authorize a later attempt on the same ID.
    pub fn claim(root: &Path, req: &Value) -> Result<Arc<Self>> {
        ensure!(req["confirmed"] == true, "请先确认处理此任务");
        let id = req["recoveryId"]
            .as_str()
            .filter(|s| records::identifier(s))
            .context("无效的恢复编号")?;
        let dir = root.join("pending");
        ensure!(
            dir.join(format!("{id}.json")).symlink_metadata().is_ok(),
            "恢复记录已不存在，请刷新后重试"
        );
        let lock = open_lock(&dir, id, true)?;
        lock.try_lock()
            .context("任务正在其他窗口处理，请刷新后重试")?;
        let row = (|| -> Result<Manifest> {
            let row = Manifest::read(&dir, id)?;
            ensure!(
                req["revision"] == row.revision()?,
                "恢复记录已变化，请刷新后重新确认"
            );
            Ok(row)
        })()
        .inspect_err(|_| {
            // Also release stale claims before any concurrent child execs.
            let _ = lock.unlock();
        })?;
        Ok(Arc::new(Self {
            id: id.into(),
            dir,
            lock,
            state: Mutex::new(row),
            resolving: Mutex::new(()),
            preparing: AtomicBool::new(false),
            removed: AtomicBool::new(false),
        }))
    }

    fn load_paths(&self) -> Result<Vec<String>> {
        let selected = records::document(&self.path("sources"), SOURCE_LIMIT)?;
        let mut paths: Vec<String> = serde_json::from_value(selected)?;
        let row = self.state()?;
        ensure!(
            paths.len() == row.total && digest(&serde_json::to_vec(&paths)?) == row.selection,
            "本机来源清单已变化，请核对并重新选择"
        );
        validate_paths(&paths)?;
        ensure!(
            paths.get(row.completed).is_some_and(|p| p == &row.first
                || transfer::normalized_path(p).is_ok_and(|path| path == Path::new(&row.first))),
            "恢复位置不匹配，请重新选择"
        );
        paths.drain(..row.completed);
        Ok(paths)
    }

    pub fn restore(&self, cfg: &Value) -> Result<(Value, Vec<String>, bool)> {
        let row = self.state()?.clone();
        if let Some(reason) = row.blocked() {
            bail!(reason);
        }
        let device = config::find(cfg, &json!(row.device))
            .inspect_err(|_| {
                let _ = self.changed();
            })?
            .clone();
        if !authorized(&row, &device) {
            self.changed()?;
            bail!("目标授权或接收目录已变化，请核对并重新选择");
        }
        let paths = self.load_paths().inspect_err(|_| {
            let _ = self.changed();
        })?;
        Ok((device, paths, row.menu))
    }

    pub fn remove(&self) -> Result<()> {
        let _guard = self.state()?;
        self.preparing.store(false, Relaxed);
        for suffix in ["sources", "json"] {
            if let Err(error) = fs::remove_file(self.path(suffix))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error).context("无法移除本机恢复记录");
            }
        }
        self.removed.store(true, Relaxed);
        Ok(())
    }

    pub fn changed(&self) -> Result<()> {
        self.mark(Phase::Changed)
    }

    pub fn cancel(&self) -> Result<()> {
        ensure!(
            self.state()?.phase != Phase::Publishing,
            "改名结果未知，已保留记录，请核对接收目录"
        );
        self.remove()
    }

    fn mark(&self, phase: Phase) -> Result<()> {
        self.update(|row| {
            if !matches!(
                row.phase,
                Phase::Publishing | Phase::Complete | Phase::Changed
            ) {
                row.phase = phase;
            }
            Ok(())
        })
    }

    pub fn interrupted(&self, paused: bool) -> Result<()> {
        self.mark(if paused { Phase::Paused } else { Phase::Failed })?;
        ensure!(
            self.state()?.phase != Phase::Publishing,
            "改名结果未知，已保留记录，请核对接收目录"
        );
        Ok(())
    }

    pub fn begin(&self) -> Result<()> {
        self.preparing.store(false, Relaxed);
        self.update(|row| {
            ensure!(
                !matches!(
                    row.phase,
                    Phase::Publishing | Phase::Complete | Phase::Changed
                ),
                "上次发布状态不明或来源已变化，请先核对接收目录"
            );
            row.phase = Phase::Running;
            Ok(())
        })
    }

    /// Commit the first effective endpoint before scanning a large directory.
    /// A dispatch racing the preparer waits only for this resolution, never
    /// for the scan. The endpoint is compared again immediately before SSH.
    pub fn pin(
        &self,
        device: &Value,
        resolve: impl FnOnce(&Value) -> Result<String>,
    ) -> Result<Option<String>> {
        let _guard = self
            .resolving
            .lock()
            .map_err(|_| anyhow::anyhow!("SSH 目标校验已中断"))?;
        if !self.state()?.effective.is_empty() {
            return Ok(None);
        }
        let endpoint = resolve(device)?;
        ensure!(!endpoint.is_empty(), "无法确定 SSH 实际目标");
        self.update(|row| {
            ensure!(
                matches!(row.phase, Phase::Queued | Phase::Running) && authorized(row, device),
                "目标授权或接收目录已变化"
            );
            row.effective = digest(endpoint.as_bytes());
            Ok(())
        })?;
        Ok(Some(endpoint))
    }

    fn bind(&self, device: &Value, endpoint: &str, stamp: &[u8; 32], queued: bool) -> Result<()> {
        let effective = digest(endpoint.as_bytes());
        let signature = digest(stamp);
        let mut mismatch = false;
        self.update(|row| {
            ensure!(!queued || self.preparing.load(Relaxed), "已结束排队");
            ensure!(
                matches!(row.phase, Phase::Queued | Phase::Running),
                "请核对本机来源与传输目标"
            );
            mismatch = !authorized(row, device)
                || endpoint.is_empty()
                || (!row.effective.is_empty() && row.effective != effective)
                || (!row.stamp.is_empty() && row.stamp != signature);
            if mismatch {
                row.phase = Phase::Changed;
            } else {
                row.effective = effective;
                row.stamp = signature;
            }
            Ok(())
        })?;
        ensure!(
            !mismatch,
            "源文件、授权或 SSH 实际目标已变化，已阻止发送，请核对后重新选择"
        );
        Ok(())
    }

    fn current_device(&self) -> Result<Value> {
        let row = self.state()?.clone();
        let device = config::find(&config::load()?, &json!(row.device))?.clone();
        if !authorized(&row, &device) {
            self.changed()?;
            bail!("目标权限已撤销或接收目录已变化");
        }
        Ok(device)
    }
}

impl Checkpoint for Journal {
    fn invalid_source(&self) {
        let _ = self.changed();
    }

    fn ready(&self, stamp: &[u8; 32]) -> Result<String> {
        let device = self.current_device()?;
        let endpoint = sftp::resolve(&device)?;
        self.bind(&device, &endpoint, stamp, false)?;
        Ok(endpoint)
    }

    fn publishing(&self, path: &str) -> Result<()> {
        self.update(|row| {
            ensure!(row.phase == Phase::Running, "任务状态已变化");
            row.phase = Phase::Publishing;
            row.publishing = path.to_owned();
            Ok(())
        })
    }

    fn rejected(&self) -> Result<()> {
        self.update(|row| {
            ensure!(row.phase == Phase::Publishing, "任务状态已变化");
            row.phase = Phase::Running;
            row.publishing.clear();
            Ok(())
        })
    }

    fn published(&self, next: Option<(&Path, &[u8; 32])>) -> Result<()> {
        self.update(|row| {
            ensure!(row.phase == Phase::Publishing, "任务状态已变化");
            row.completed += 1;
            row.last_published = std::mem::take(&mut row.publishing);
            if let Some((path, stamp)) = next {
                row.first = path.to_str().context("本机路径无效")?.into();
                row.stamp = digest(stamp);
                row.phase = Phase::Running;
            } else {
                ensure!(row.completed == row.total);
                row.phase = Phase::Complete;
            }
            Ok(())
        })
    }
}

/// One background preparer per worker captures the identity of queued
/// selections without blocking the controller or starting an SFTP connection.
pub(super) fn preparer() -> Result<Sender<Weak<Journal>>> {
    let (send, receive) = mpsc::channel::<Weak<Journal>>();
    thread::Builder::new()
        .name("transfer-preflight".into())
        .spawn(move || {
            for journal in receive {
                let Some(task) = journal.upgrade() else {
                    continue;
                };
                let stopped = || !task.preparing.load(Relaxed);
                if stopped() {
                    continue;
                }
                let _ = (|| -> Result<()> {
                    let device = task.current_device()?;
                    let Some(endpoint) = task.pin(&device, sftp::resolve)? else {
                        return Ok(());
                    };
                    let stamp = transfer::selection_stamp(&task.load_paths()?, &stopped)?;
                    task.bind(&device, &endpoint, &stamp, true)
                })();
            }
        })?;
    Ok(send)
}
