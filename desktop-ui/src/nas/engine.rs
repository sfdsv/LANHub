//! One producer walks the tree once. A bounded queue keeps metadata lookahead
//! independent of the number of files. Each worker owns one streaming buffer.
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsString,
    fs::{self, Metadata, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const BLOCK: usize = 1024 * 1024;
const UPDATE: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Progress {
    pub files: u64,
    pub bytes: u64,
    pub total_files: u64,
    pub total_bytes: u64,
    pub scanning: bool,
}

struct Transfer<'a> {
    stop: &'a AtomicBool,
    failed: AtomicBool,
    error: Mutex<Option<anyhow::Error>>,
    meter: Mutex<(Progress, Instant)>,
    notify: &'a (dyn Fn(Progress) + Sync),
}

impl Transfer<'_> {
    fn check(&self) -> Result<()> {
        ensure!(
            !self.stop.load(Relaxed) && !self.failed.load(Relaxed),
            "已取消"
        );
        Ok(())
    }

    fn fail(&self, error: anyhow::Error) {
        if !self.failed.swap(true, Relaxed) {
            *self.error.lock().unwrap() = Some(error);
        }
    }

    fn update(&self, force: bool, change: impl FnOnce(&mut Progress)) -> Progress {
        let mut meter = self.meter.lock().unwrap();
        change(&mut meter.0);
        if force || meter.1.elapsed() >= UPDATE {
            meter.1 = Instant::now();
            (self.notify)(meter.0);
        }
        meter.0
    }
}

fn plain(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    meta.is_file() || meta.is_dir()
}

fn inspect(path: &Path) -> Result<Metadata> {
    let meta = path
        .symlink_metadata()
        .with_context(|| format!("无法读取 {}", path.display()))?;
    ensure!(plain(&meta), "不能复制链接或特殊文件：{}", path.display());
    Ok(meta)
}

fn checked_path(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute() && !path.components().any(|p| p == Component::ParentDir),
        "请选择绝对路径且不包含上级目录"
    );
    for part in path.ancestors() {
        inspect(part)?;
    }
    path.canonicalize().context("无法确认所选路径")
}

fn same_object(a: &Metadata, b: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        a.creation_time() == b.creation_time()
    }
}

fn unchanged(before: &Metadata, now: &Metadata) -> bool {
    plain(now)
        && now.is_file()
        && same_object(before, now)
        && before.len() == now.len()
        && before.modified().ok() == now.modified().ok()
}

struct Target {
    path: PathBuf,
    meta: Metadata,
}

impl Target {
    fn new(path: PathBuf) -> Result<Arc<Self>> {
        let meta = inspect(&path)?;
        ensure!(meta.is_dir(), "目标不是文件夹：{}", path.display());
        Ok(Arc::new(Self { path, meta }))
    }

    fn validate(&self) -> Result<()> {
        let current = inspect(&self.path)?;
        ensure!(
            current.is_dir() && same_object(&self.meta, &current),
            "目标目录已变化，请重新选择"
        );
        Ok(())
    }

    // Reserve the name at creation. GVfs may not support hard links or
    // renameat2(RENAME_NOREPLACE), and a check followed by rename can overwrite.
    fn reserve<T>(
        &self,
        source: &Path,
        directory: bool,
        transfer: &Transfer<'_>,
        create: impl Fn(&Path) -> io::Result<T>,
    ) -> Result<(PathBuf, T)> {
        self.validate()?;
        let base = source.file_name().context("无法复制磁盘根目录")?;
        for n in 0..10000 {
            transfer.check()?;
            let mut name = OsString::from(base);
            if n != 0 {
                if !directory && let Some(stem) = source.file_stem() {
                    name = stem.into();
                }
                name.push(format!(" ({n})"));
                if !directory && let Some(ext) = source.extension() {
                    name.push(".");
                    name.push(ext);
                }
            }
            let path = self.path.join(name);
            match create(&path) {
                Ok(output) => return Ok((path, output)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("无法创建 {}", path.display())),
            }
        }
        bail!("同名项目过多：{}", source.display())
    }
}

struct Job {
    path: PathBuf,
    before: Metadata,
    target: Arc<Target>,
}

impl Job {
    fn run(&self, buffer: &mut [u8], transfer: &Transfer<'_>) -> Result<()> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
        }
        transfer.check()?;
        let mut input = options.open(&self.path)?;
        ensure!(unchanged(&self.before, &input.metadata()?), "源文件已变化");
        let mut create = OpenOptions::new();
        create.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            create.share_mode(0);
        }
        let (path, mut output) = self
            .target
            .reserve(&self.path, false, transfer, |p| create.open(p))?;
        let result = (|| -> Result<()> {
            let mut left = self.before.len();
            while left > 0 {
                transfer.check()?;
                let count = left.min(buffer.len() as u64) as usize;
                let chunk = &mut buffer[..count];
                input.read_exact(chunk)?;
                transfer.check()?;
                output.write_all(chunk)?;
                left -= count as u64;
                transfer.update(false, |p| p.bytes += count as u64);
            }
            transfer.check()?;
            output.flush()?;
            // Surface deferred SMB write failures before reporting completion.
            if let Err(e) = output.sync_data()
                && e.kind() != io::ErrorKind::Unsupported
            {
                return Err(e.into());
            }
            ensure!(
                unchanged(&self.before, &input.metadata()?)
                    && unchanged(&self.before, &inspect(&self.path)?),
                "复制期间源文件已变化"
            );
            transfer.check()
        })();
        if let Err(error) = result {
            let stamp = output.metadata();
            drop(output);
            if let Ok(stamp) = stamp
                && self.target.validate().is_ok()
                && let Ok(now) = inspect(&path)
                && now.is_file()
                && same_object(&stamp, &now)
            {
                fs::remove_file(&path)
                    .with_context(|| format!("未完成的文件无法移除：{}", path.display()))?;
            } else {
                bail!("{error:#}，无法确认未完成文件的归属：{}", path.display());
            }
            return Err(error);
        }
        drop(output);
        transfer.update(false, |p| p.files += 1);
        Ok(())
    }
}

fn enqueue(
    source: PathBuf,
    target: &Arc<Target>,
    depth: usize,
    tx: &mpsc::SyncSender<Job>,
    transfer: &Transfer<'_>,
) -> Result<()> {
    transfer.check()?;
    let before = inspect(&source)?;
    if before.is_file() {
        transfer.update(false, |p| {
            p.total_files += 1;
            p.total_bytes = p.total_bytes.saturating_add(before.len());
        });
        tx.send(Job {
            path: source,
            before,
            target: target.clone(),
        })
        .map_err(|_| anyhow::anyhow!("复制任务已停止"))?;
    } else {
        ensure!(depth < 128, "目录层级过深：{}", source.display());
        let entries =
            fs::read_dir(&source).with_context(|| format!("无法枚举 {}", source.display()))?;
        let (path, ()) = target.reserve(&source, true, transfer, |p| fs::create_dir(p))?;
        let nested = Target::new(path)?;
        for entry in entries {
            transfer.check()?;
            enqueue(entry?.path(), &nested, depth + 1, tx, transfer)?;
        }
        let now = inspect(&source)?;
        ensure!(
            same_object(&before, &now) && before.modified().ok() == now.modified().ok(),
            "复制期间目录已变化：{}",
            source.display()
        );
    }
    Ok(())
}

pub(super) fn copy(
    sources: Vec<PathBuf>,
    destination: PathBuf,
    workers: usize,
    stop: Arc<AtomicBool>,
    progress: impl Fn(Progress) + Send + Sync,
) -> Result<Progress> {
    ensure!(!sources.is_empty(), "请选择要复制的文件或文件夹");
    let transfer = Transfer {
        stop: &stop,
        failed: AtomicBool::new(false),
        error: Mutex::default(),
        meter: Mutex::new((Progress::default(), Instant::now())),
        notify: &progress,
    };
    transfer.check()?;
    transfer.update(true, |p| p.scanning = true);
    let target = Target::new(checked_path(&destination)?)?;
    let mut roots = Vec::with_capacity(sources.len());
    for path in sources {
        transfer.check()?;
        let root = checked_path(&path)?;
        ensure!(
            root.file_name().is_some()
                && !target.path.starts_with(&root)
                && root.parent() != Some(target.path.as_path()),
            "不能复制到自身或其子目录：{}",
            path.display()
        );
        roots.push(root);
    }
    let workers = workers.clamp(1, 8);
    thread::scope(|scope| -> Result<()> {
        let (tx, rx) = mpsc::sync_channel::<Job>(workers * 4);
        let shared = Arc::new(Mutex::new(rx));
        for i in 0..workers {
            let inbox = shared.clone();
            let state = &transfer;
            thread::Builder::new()
                .name(format!("nas-copy-{i}"))
                .spawn_scoped(scope, move || {
                    let mut buffer = vec![0; BLOCK];
                    loop {
                        // Release the receiver lock before doing any file I/O.
                        let next = inbox.lock().unwrap().recv();
                        let Ok(job) = next else {
                            break;
                        };
                        if let Err(error) = job.run(&mut buffer, state) {
                            state.fail(anyhow::anyhow!(
                                "复制 {} 失败：{error:#}",
                                job.path.display()
                            ));
                            break;
                        }
                    }
                })?;
        }
        // An error in the last worker must also wake a blocked producer.
        drop(shared);
        for root in roots {
            if let Err(error) = enqueue(root, &target, 0, &tx, &transfer) {
                transfer.fail(error);
                break;
            }
        }
        drop(tx);
        transfer.update(true, |p| p.scanning = false);
        Ok(())
    })?;
    let done = transfer.update(true, |_| {});
    if let Some(error) = transfer.error.lock().unwrap().take() {
        return Err(error);
    }
    transfer.check()?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);

    impl Tree {
        fn new() -> Result<Self> {
            let mut bytes = [0; 16];
            getrandom::getrandom(&mut bytes).map_err(|_| anyhow::anyhow!("test id"))?;
            let path = std::env::temp_dir()
                .canonicalize()?
                .join(format!("lanhub-nas-{:032x}", u128::from_ne_bytes(bytes)));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }
        fn folder(&self, name: &str) -> Result<PathBuf> {
            let p = self.0.join(name);
            fs::create_dir(&p)?;
            Ok(p)
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn stop() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    #[test]
    fn recursive_copy_keeps_empty_directories_and_never_overwrites() -> Result<()> {
        let tree = Tree::new()?;
        let src = tree.folder("项目 1.0")?;
        let dst = tree.folder("dst")?;
        fs::create_dir(src.join("空目录"))?;
        fs::write(src.join("说明.txt"), "测试")?;
        fs::write(src.join("empty"), [])?;
        fs::write(dst.join("项目 1.0"), "existing")?;
        let reports = Mutex::new(Vec::new());
        let p = copy(vec![src], dst.clone(), 4, stop(), |p| {
            reports.lock().unwrap().push(p)
        })?;
        assert_eq!(
            (p.files, p.total_files, p.bytes, p.total_bytes),
            (2, 2, 6, 6)
        );
        assert!(!p.scanning);
        let reports = reports.into_inner().unwrap();
        assert!(reports[0].scanning);
        assert!(
            reports
                .windows(2)
                .all(|pair| pair[0].bytes <= pair[1].bytes)
        );
        assert_eq!(fs::read_to_string(dst.join("项目 1.0"))?, "existing");
        assert_eq!(
            fs::read_to_string(dst.join("项目 1.0 (1)/说明.txt"))?,
            "测试"
        );
        assert!(dst.join("项目 1.0 (1)/空目录").is_dir());
        Ok(())
    }

    #[test]
    fn parallel_name_collisions_reserve_distinct_files() -> Result<()> {
        let tree = Tree::new()?;
        let dst = tree.folder("dst")?;
        fs::write(dst.join("same.bin"), [255])?;
        let mut files = vec![];
        for i in 0..16u8 {
            let p = tree.folder(&i.to_string())?.join("same.bin");
            fs::write(&p, [i])?;
            files.push(p);
        }
        assert_eq!(copy(files, dst.clone(), 100, stop(), |_| {})?.files, 16);
        assert_eq!(fs::read(dst.join("same.bin"))?, [255]);
        let mut copied = Vec::new();
        for n in 1..=16 {
            copied.extend(fs::read(dst.join(format!("same ({n}).bin")))?);
        }
        copied.sort_unstable();
        assert_eq!(copied, (0..16u8).collect::<Vec<_>>());
        Ok(())
    }

    #[test]
    fn self_copy_and_precancel_do_not_write() -> Result<()> {
        let tree = Tree::new()?;
        let src = tree.folder("source")?;
        let dst = tree.folder("dst")?;
        let nested = src.join("child");
        fs::create_dir(&nested)?;
        for out in [&src, &nested, &tree.0] {
            assert!(copy(vec![src.clone()], out.clone(), 1, stop(), |_| {}).is_err());
        }
        let cancelled = stop();
        cancelled.store(true, Relaxed);
        assert!(copy(vec![src], dst.clone(), 0, cancelled, |_| {}).is_err());
        assert_eq!(fs::read_dir(dst)?.count(), 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn no_link_traversal_or_writing_through_an_existing_link() -> Result<()> {
        use std::os::unix::fs::symlink;
        let tree = Tree::new()?;
        let src = tree.folder("source")?;
        let dst = tree.folder("dst")?;
        let other = tree.folder("other")?;
        symlink(&other, src.join("linked"))?;
        let f = other.join("data");
        fs::write(&f, b"abc")?;
        assert!(
            copy(
                vec![src.join("linked/data")],
                dst.clone(),
                4,
                stop(),
                |_| {}
            )
            .is_err()
        );
        assert!(copy(vec![src], dst.clone(), 4, stop(), |_| {}).is_err());
        symlink(&f, dst.join("data"))?;
        copy(vec![f.clone()], dst.clone(), 4, stop(), |_| {})?;
        assert_eq!(fs::read(dst.join("data (1)"))?, b"abc");
        assert_eq!(fs::read(f)?, b"abc");
        Ok(())
    }

    #[test]
    fn abort_mid_stream_removes_only_the_partial_output() -> Result<()> {
        let tree = Tree::new()?;
        let path = tree.0.join("data");
        fs::write(&path, [9; 64])?;
        let dst = tree.folder("dst")?;
        fs::write(dst.join("data"), [1])?;
        let job = Job {
            before: inspect(&path)?,
            path: path.clone(),
            target: Target::new(dst.clone())?,
        };
        let cancel = stop();
        let transfer = Transfer {
            stop: &cancel,
            failed: AtomicBool::new(false),
            error: Mutex::default(),
            meter: Mutex::new((Progress::default(), Instant::now() - UPDATE)),
            notify: &|_| cancel.store(true, Relaxed),
        };
        assert!(job.run(&mut [0; 16], &transfer).is_err());
        assert!(cancel.load(Relaxed));
        assert_eq!(fs::read_dir(&dst)?.count(), 1);
        assert_eq!(fs::read(dst.join("data"))?, [1]);
        fs::write(path, [3; 32])?;
        cancel.store(false, Relaxed);
        assert!(job.run(&mut [0; 16], &transfer).is_err());
        assert_eq!(fs::read_dir(dst)?.count(), 1);
        Ok(())
    }

    #[test]
    #[ignore = "isolated local copy throughput, no network access"]
    fn benchmark() -> Result<()> {
        for (count, bytes) in [(512, 4096), (4, 8 * BLOCK)] {
            let tree = Tree::new()?;
            let src = tree.folder("src")?;
            let data = vec![0xab; bytes];
            for i in 0..count {
                fs::write(src.join(i.to_string()), &data)?;
            }
            for n in [1, 4, 8] {
                let dst = tree.folder(&format!("out-{n}"))?;
                let start = Instant::now();
                let p = copy(vec![src.clone()], dst.clone(), n, stop(), |_| {})?;
                let elapsed = start.elapsed().as_secs_f64();
                assert_eq!(p.bytes, (count * bytes) as u64);
                eprintln!(
                    "{count} x {bytes} B, {n} workers: {elapsed:.4}s, {:.1} MiB/s",
                    p.bytes as f64 / BLOCK as f64 / elapsed
                );
                for i in 0..count {
                    assert_eq!(fs::read(dst.join("src").join(i.to_string()))?, data);
                }
            }
        }
        Ok(())
    }
}
