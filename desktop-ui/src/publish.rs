//! Blocking, additive directory publishing. A preview grants no write by
//! itself. The GUI submits row indices from one plan on a separate worker.
use crate::{
    file_io::{self, BLOCK, check},
    ftp,
    sftp::Sftp,
    sites::Site,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, Metadata, OpenOptions},
    io::{Read, Seek},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant, SystemTime},
};

mod preview;
pub use preview::preview;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    New,
    Same,
    Unverified,
    Conflict,
    Skipped,
    RemoteOnly,
}

#[derive(Clone)]
pub struct Row {
    pub path: String,
    pub bytes: u64,
    pub kind: Kind,
    pub detail: String,
}

#[derive(Clone)]
pub struct Plan {
    pub local: PathBuf,
    pub remote: String,
    pub rows: Vec<Row>,
    pub writable: bool,
    pub notice: String,
    binding: Arc<Binding>,
}

// Neither passwords nor open connections survive the preview. Keep the
// original grant separate from display fields the UI can filter and sort.
struct Binding {
    site: Site,
    endpoint: String,
    local: PathBuf,
    remote: String,
    allowed: HashMap<usize, Source>,
    missing_dirs: HashSet<String>,
}

struct Source {
    relative: String,
    stamp: Stamp,
}

#[derive(Clone, Default)]
pub struct Progress {
    pub checked: usize,
    pub committed: usize,
    pub skipped: usize,
    pub bytes: u64,
    pub current: String,
}

#[derive(Clone)]
pub struct Outcome {
    pub committed: usize,
    pub skipped: usize,
    pub cancelled: bool,
    pub incomplete: bool,
    pub message: String,
}

struct Reporter<'a> {
    state: Progress,
    last: Instant,
    notify: &'a mut dyn FnMut(Progress),
}

impl<'a> Reporter<'a> {
    fn new(notify: &'a mut dyn FnMut(Progress)) -> Self {
        Self {
            state: Progress::default(),
            last: Instant::now(),
            notify,
        }
    }

    fn emit(&mut self) {
        self.last = Instant::now();
        (self.notify)(self.state.clone());
    }

    fn advance(&mut self, bytes: usize) {
        self.state.bytes += bytes as u64;
        if self.last.elapsed() >= Duration::from_millis(120) {
            self.emit();
        }
    }
}

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Skip junctions, other reparse points and offline placeholders.
        if meta.file_attributes() & (0x400 | 0x1000) != 0 {
            return true;
        }
    }
    meta.is_symlink()
}

fn local_directory(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "请选择本机绝对目录");
    let mut current = PathBuf::new();
    for part in path.components() {
        ensure!(
            !matches!(part, Component::ParentDir),
            "本机路径包含上级目录"
        );
        current.push(part.as_os_str());
        if matches!(part, Component::Prefix(_)) {
            continue;
        }
        let meta = current.symlink_metadata().context("无法读取本机目录")?;
        ensure!(
            meta.is_dir() && !is_link(&meta),
            "本机路径包含链接或不是目录"
        );
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    created: SystemTime,
}

impl Stamp {
    fn read(meta: &Metadata) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        ensure!(meta.is_file() && !is_link(meta), "不是本机普通文件");
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
            #[cfg(windows)]
            created: meta.created()?,
        })
    }

    fn verify(&self, path: &Path, file: &File) -> Result<()> {
        ensure!(
            self == &Self::read(&file.metadata()?)?
                && self == &Self::read(&path.symlink_metadata()?)?,
            "预览后本机文件已变化"
        );
        Ok(())
    }

    fn open(&self, path: &Path) -> Result<File> {
        local_directory(path.parent().context("本机目录无效")?)?;
        ensure!(
            self == &Self::read(&path.symlink_metadata()?)?,
            "预览后本机文件已变化"
        );
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            const NOFOLLOW_NONBLOCK: i32 = 0o400000 | 0o4000;
            options.custom_flags(NOFOLLOW_NONBLOCK);
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const OPEN_REPARSE_POINT: u32 = 0x00200000;
            options.custom_flags(OPEN_REPARSE_POINT);
        }
        let file = options.open(path)?;
        self.verify(path, &file)?;
        Ok(file)
    }
}

fn destination(root: &str, relative: &str) -> String {
    if relative.is_empty() {
        root.to_owned()
    } else {
        format!("{}/{relative}", root.trim_end_matches('/'))
    }
}

/// Compare directly in fixed-size batches, including short SFTP reads.
/// A matching length alone never produces a verified match.
fn same_content(
    ssh: &mut Sftp,
    remote: &str,
    local: &mut File,
    size: u64,
    cancel: &AtomicBool,
    mut advance: impl FnMut(usize),
) -> Result<bool> {
    check(cancel)?;
    local.rewind()?;
    let mut buf = vec![0; size.min(BLOCK as u64) as usize];
    let handle = ssh.open_read(remote)?;
    let matched = (|| -> Result<bool> {
        let mut offset = 0;
        while offset < size {
            check(cancel)?;
            let n = (size - offset).min(BLOCK as u64) as usize;
            let bytes = ssh.read(&handle, offset, n)?;
            ensure!(!bytes.is_empty(), "远端文件已变化");
            let chunk = &mut buf[..bytes.len()];
            local.read_exact(chunk)?;
            advance(bytes.len());
            if chunk != bytes.as_slice() {
                return Ok(false);
            }
            offset += bytes.len() as u64;
        }
        Ok(true)
    })();
    let close = ssh.close(&handle);
    let equal = matched?;
    close?;
    check(cancel)?;
    file_io::verify_size(ssh, remote, size)?;
    Ok(equal)
}

fn authorize<'a>(
    site: &Site,
    remote: &str,
    plan: &'a Plan,
    selected: &[usize],
) -> Result<Vec<&'a Source>> {
    let bound = &plan.binding;
    ensure!(site.protocol == "sftp" && plan.writable, "该预览不支持发布");
    ensure!(
        site == &bound.site
            && remote == bound.remote
            && plan.remote == remote
            && plan.local == bound.local,
        "站点或目录已变化，请重新预览"
    );
    ensure!(
        !selected.is_empty() && selected.len() <= bound.allowed.len(),
        "请选择新增文件"
    );
    let mut seen = HashSet::new();
    selected
        .iter()
        .map(|&i| {
            ensure!(seen.insert(i), "选择中有重复项");
            let source = bound
                .allowed
                .get(&i)
                .context("仅可发布本次预览的新增文件")?;
            ensure!(
                plan.rows.get(i).is_some_and(|row| row.kind == Kind::New
                    && row.path == source.relative
                    && row.bytes == source.stamp.len),
                "预览项已变化，请重新预览"
            );
            Ok(source)
        })
        .collect()
}

pub fn apply(
    site: &Site,
    remote: &str,
    plan: &Plan,
    selected: &[usize],
    cancel: &AtomicBool,
    notify: impl FnMut(Progress),
) -> Result<Outcome> {
    // Writers must receive the server's rename acknowledgement even when
    // cancellation is requested. Only preview uses the interruptible stream.
    apply_with(site, remote, plan, selected, cancel, notify, || {
        let device = device(site);
        let endpoint = crate::sftp::resolve(&device)?;
        ensure!(
            endpoint == plan.binding.endpoint,
            "SSH 地址或账户已变化，请重新预览"
        );
        check(cancel)?;
        Sftp::connect_pinned(&device, &endpoint, None).context("无法连接已预览的 SFTP 站点")
    })
}

fn device(site: &Site) -> serde_json::Value {
    serde_json::json!({"host":site.host, "port":site.port, "user":site.user})
}

/// mkdirs on the full destination could recreate a missing site root.
/// Only create descendants that were absent in the approved preview.
fn prepare_parents(
    ssh: &mut Sftp,
    binding: &Binding,
    relative: &str,
    cancel: &AtomicBool,
    created: &mut usize,
) -> Result<()> {
    let Some((parent, _)) = relative.rsplit_once('/') else {
        return Ok(());
    };
    ssh.require_dir(&binding.remote)?;
    let mut path = String::new();
    for name in parent.split('/') {
        check(cancel)?;
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(name);
        let dir = destination(&binding.remote, &path);
        if let Some(attrs) = ssh.lstat(&dir)? {
            ensure!(attrs.is_dir(), "远端子目录已变为文件或链接");
        } else {
            ensure!(
                binding.missing_dirs.contains(&path),
                "远端原有目录已消失，请重新预览"
            );
            check(cancel)?;
            ssh.mkdir(&dir).context("无法创建远端子目录")?;
            *created += 1;
            check(cancel)?;
            ssh.require_dir(&dir)?;
        }
    }
    Ok(())
}

fn apply_with<'a>(
    site: &Site,
    remote: &str,
    plan: &Plan,
    selected: &[usize],
    cancel: &AtomicBool,
    mut notify: impl FnMut(Progress),
    connect: impl FnOnce() -> Result<Sftp<'a>>,
) -> Result<Outcome> {
    let sources = authorize(site, remote, plan, selected)?;
    let mut progress = Reporter::new(&mut notify);
    progress.emit();
    let mut issue = String::new();
    let mut created = 0;
    let result = (|| -> Result<()> {
        check(cancel)?;
        local_directory(&plan.local)?;
        let mut ssh = connect()?;
        check(cancel)?;
        ssh.require_dir(remote)
            .context("目标目录不可用或包含链接")?;
        for source in sources {
            check(cancel)?;
            let relative = &source.relative;
            progress.state.current.clone_from(relative);
            progress.advance(0);
            let local = plan.local.join(relative);
            let target = destination(remote, relative);
            let Ok(mut file) = source.stamp.open(&local) else {
                progress.state.skipped += 1;
                progress.state.checked += 1;
                issue = format!("本机文件已变化或不可读，已跳过 {relative}");
                continue;
            };
            check(cancel)?;
            prepare_parents(&mut ssh, &plan.binding, relative, cancel, &mut created)?;
            // The two callbacks run sequentially. Keep verified bytes separate
            // from the user's uploaded-byte count, including during readback.
            let reporter = std::cell::RefCell::new(&mut progress);
            let committed = file_io::upload_open(
                &mut ssh,
                &target,
                &mut file,
                cancel,
                |n| reporter.borrow_mut().advance(n),
                |ssh, tmp, file| {
                    let mut progress = reporter.borrow_mut();
                    let mut verified = 0_u64;
                    let same = same_content(ssh, tmp, file, source.stamp.len, cancel, |n| {
                        verified += n as u64;
                        if progress.last.elapsed() >= Duration::from_millis(120) {
                            progress.state.current = format!(
                                "正在核对 {:.1}% · {relative}",
                                verified as f64 * 100. / source.stamp.len as f64
                            );
                            progress.emit();
                        }
                    });
                    progress.state.current.clone_from(relative);
                    ensure!(same?, "上传内容核对失败，未发布该文件");
                    local_directory(local.parent().context("本机路径无效")?)?;
                    source.stamp.verify(&local, file)
                },
            )?;
            progress.state.checked += 1;
            if !committed {
                progress.state.skipped += 1;
                issue = format!("目标已存在，已跳过 {relative}");
                continue;
            }
            progress.state.committed += 1;
            if progress.state.committed == 1 {
                progress.emit();
            }
        }
        Ok(())
    })();
    progress.emit();
    let Progress {
        committed,
        skipped,
        checked,
        current,
        ..
    } = progress.state;
    let cancelled = result.is_err() && cancel.load(Relaxed);
    let mut message = format!("已发布 {committed} 项，跳过 {skipped} 项");
    if let Err(error) = result {
        let remaining = selected.len() - checked;
        let cause = if cancelled {
            format!("已请求取消 {current}")
        } else {
            format!("操作中断 {current}，{error}")
        };
        message = format!("{cause}。{message}，{remaining} 项未确认发布，请重新预览。");
        if created > 0 {
            message.push_str(&format!("本次新建的 {created} 个目录已保留。"));
        }
    } else if !issue.is_empty() {
        message.push_str(&format!("。{issue}"));
    }
    Ok(Outcome {
        committed,
        skipped,
        cancelled,
        incomplete: committed < selected.len(),
        message,
    })
}

#[cfg(test)]
mod tests;
