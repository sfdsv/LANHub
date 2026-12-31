//! Read-only disk accounting for a dedicated background thread. Directory
//! cursors are streamed, never collected into an in-memory copy of the tree.
use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, HashSet},
    ffi::{OsStr, OsString},
    hash::{DefaultHasher, Hash, Hasher},
    io,
    path::{Component, Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc::{SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

mod share;

const CHILDREN: usize = 1024;
const TOP: usize = 100;
const MAX_DEPTH: usize = 192;
pub(crate) const MAX_IDS: usize = 524_288;
// The Windows directory listing has file IDs but no link count. Account
// for every regular file there, without increasing the cleanup budget.
const SCAN_IDS: usize = if cfg!(windows) { MAX_IDS * 2 } else { MAX_IDS };
const INTERVAL: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, Default)]
pub struct Volume {
    pub total: u64,
    pub available: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Progress {
    pub bytes: u64,
    pub apparent: u64,
    pub files: u64,
    pub dirs: u64,
    pub skipped: u64,
    duplicates: u64,
    pub errors: u64,
    /// Files for which the scan could not guarantee hard-link deduplication.
    pub untracked: u64,
    mark: u64,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    pub bytes: u64,
    pub apparent: u64,
    pub files: u64,
    pub dirs: u64,
    pub is_dir: bool,
    pub skipped: u64,
    pub errors: u64,
    pub kind: CacheKind,
    pub approximate: bool,
    stamp: Stamp,
    own: (u64, u64),
    mark: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Hash)]
struct Stamp {
    device: u64,
    inode: u64,
    modified: [u64; 2],
}

impl Entry {
    /// Cache key for a *preview*. Descendant edits can leave a directory's
    /// own timestamps unchanged, so cached totals never authorize cleanup.
    pub fn cache_stamp(&self) -> (u64, u64, [u64; 2]) {
        (self.stamp.device, self.stamp.inode, self.stamp.modified)
    }

    /// Revalidate the selected item immediately before a user-confirmed action.
    /// A directory timestamp cannot identify changes deep within its contents.
    pub fn unchanged(&self) -> bool {
        self.stamp.inode != 0 && check_local(&self.path).is_ok() && platform::same(self)
    }

    // A scan rooted at this directory counts descendants only. Keep the
    // directory's own allocation when replacing a preview or a previous scan.
    pub fn measure(&mut self, summary: &Summary) {
        let p = summary.progress;
        self.bytes = p.bytes.saturating_add(self.own.0);
        self.apparent = p.apparent.saturating_add(self.own.1);
        self.files = p.files;
        self.dirs = p.dirs.saturating_add(1);
        self.errors = p.errors;
        self.skipped = p.skipped;
        self.approximate = p.untracked > 0;
        self.mark = p.mark;
        #[cfg(windows)]
        {
            if (self.stamp.device, self.stamp.inode)
                == (summary.root_stamp.device, summary.root_stamp.inode)
            {
                self.stamp = summary.root_stamp;
            } else {
                self.approximate = true;
            }
        }
    }

    pub fn matches_tree(&self, summary: &Summary) -> bool {
        let p = summary.progress;
        self.is_dir
            && self.path == summary.root
            && self.skipped == 0
            && p.skipped == 0
            && p.errors == 0
            && p.untracked == 0
            && self.files == p.files
            && self.dirs == p.dirs.saturating_add(1)
            && self.bytes == p.bytes.saturating_add(self.own.0)
            && self.apparent == p.apparent.saturating_add(self.own.1)
            && self.mark == p.mark
    }
}

#[derive(Debug, Clone)]
pub struct Summary {
    pub root: PathBuf,
    #[cfg(windows)]
    root_stamp: Stamp,
    pub volume: Volume,
    pub progress: Progress,
    pub children: Vec<Entry>,
    pub largest: Vec<Entry>,
    pub caches: Vec<Entry>,
    pub omitted: u64,
}

impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.bytes
            .cmp(&other.bytes)
            .then_with(|| self.apparent.cmp(&other.apparent))
            .then_with(|| other.path.cmp(&self.path))
            .then_with(|| self.files.cmp(&other.files))
            .then_with(|| self.dirs.cmp(&other.dirs))
            .then_with(|| self.is_dir.cmp(&other.is_dir))
            .then_with(|| self.skipped.cmp(&other.skipped))
            .then_with(|| self.errors.cmp(&other.errors))
            .then_with(|| self.kind.cmp(&other.kind))
            .then_with(|| self.approximate.cmp(&other.approximate))
            .then_with(|| self.stamp.cmp(&other.stamp))
            .then_with(|| self.own.cmp(&other.own))
            .then_with(|| self.mark.cmp(&other.mark))
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Default)]
struct Ranking<const N: usize> {
    heap: BinaryHeap<Reverse<Entry>>,
    count: u64,
}

impl<const N: usize> Ranking<N> {
    fn accepts(&self, bytes: u64, apparent: u64) -> bool {
        self.heap.len() < N
            || self
                .heap
                .peek()
                .is_some_and(|e| (bytes, apparent) > (e.0.bytes, e.0.apparent))
    }

    fn insert(&mut self, entry: Entry) {
        self.count += 1;
        if self.heap.len() < N {
            self.heap.push(Reverse(entry));
        } else if let Some(mut smallest) = self.heap.peek_mut()
            && entry > smallest.0
        {
            *smallest = Reverse(entry);
        }
    }

    fn merge(&mut self, other: Self) {
        self.count += other.count - other.heap.len() as u64;
        for Reverse(entry) in other.heap {
            self.insert(entry);
        }
    }

    fn finish(self) -> Vec<Entry> {
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|v| v.0)
            .collect()
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn absolute(path: &Path) -> io::Result<()> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(invalid("请选择不含上级跳转的本机绝对路径"));
    }
    Ok(())
}

/// Check existing components before inspection. This does not authorize any
/// future mutation: cleanup must re-check the selected object's identity.
pub fn check_local(path: &Path) -> io::Result<()> {
    absolute(path)?;
    platform::check(path)
}

#[cfg(windows)]
pub(crate) fn directory_identity(path: &Path) -> io::Result<(u64, u64)> {
    check_local(path)?;
    platform::identity(path)
}

pub fn volume(path: &Path) -> io::Result<Volume> {
    check_local(path)?;
    platform::volume(path)
}

/// Only for an already mounted share, from a separate, timed worker.
/// Includes network mounts which may block in a filesystem driver.
pub fn mounted_volume(path: &Path) -> io::Result<Volume> {
    absolute(path)?;
    #[cfg(target_os = "macos")]
    return platform::mounted_volume(path);
    #[cfg(not(target_os = "macos"))]
    platform::volume(path)
}

struct Item {
    name: OsString,
    dir: bool,
    #[cfg(windows)]
    sparse: bool,
    bytes: u64,
    apparent: u64,
    key: Option<u64>,
    stamp: Stamp,
}

enum Next {
    Item(Item),
    Skip,
    Error,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Ord, PartialOrd)]
pub enum CacheKind {
    None,
    CargoBuild,
    Bytecode,
    Thumbnails,
    Shaders,
    Pip,
    CargoRegistry,
}

fn classify(path: &Path) -> CacheKind {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return CacheKind::None;
    };
    match name {
        "target" => CacheKind::CargoBuild,
        "__pycache__" => CacheKind::Bytecode,
        "thumbnails" if path.ends_with(".cache/thumbnails") => CacheKind::Thumbnails,
        "mesa_shader_cache" | "mesa_shader_cache_db" | "mesa_shader_cache_sf"
            if path.parent().and_then(Path::file_name) == Some(OsStr::new(".cache")) =>
        {
            CacheKind::Shaders
        }
        "wheels" | "http" | "http-v2"
            if path.parent().is_some_and(|p| {
                p.ends_with(".cache/pip") || p.ends_with("AppData/Local/pip/Cache")
            }) =>
        {
            CacheKind::Pip
        }
        "cache" if path.ends_with(".cargo/registry/cache") => CacheKind::CargoRegistry,
        _ => CacheKind::None,
    }
}

fn environment(name: &OsStr) -> bool {
    matches!(
        name.as_encoded_bytes(),
        b".venv"
            | b"venv"
            | b"site-packages"
            | b"envs"
            | b"conda-meta"
            | b".git"
            | b".hg"
            | b"node_modules"
    )
}

struct Frame {
    cursor: platform::Cursor,
    before: Progress,
    candidate: CacheKind,
    cargo_tag: bool,
    protected: bool,
    stamp: Stamp,
    own: (u64, u64),
}

impl Frame {
    fn new(
        cursor: platform::Cursor,
        path: &Path,
        before: Progress,
        protected: bool,
        stamp: Stamp,
        own: (u64, u64),
    ) -> Self {
        // NTFS may retain an older directory timestamp in its parent's
        // enumeration cache. Use the opened directory's own file record.
        #[cfg(windows)]
        let stamp = if stamp.inode == cursor.stamp.inode {
            cursor.stamp
        } else {
            Stamp::default()
        };
        Self {
            cursor,
            before,
            candidate: if protected {
                CacheKind::None
            } else {
                classify(path)
            },
            cargo_tag: false,
            protected,
            stamp,
            own,
        }
    }

    fn inspect(&mut self, item: &Item) {
        if self.candidate == CacheKind::None {
            return;
        }
        if self.candidate == CacheKind::Bytecode
            && (item.dir || !item.name.as_encoded_bytes().ends_with(b".pyc"))
        {
            self.candidate = CacheKind::None;
            return;
        }
        match item.name.as_encoded_bytes() {
            b"Cargo.toml" | b"package.json" | b".git" | b".hg" | b"pyproject.toml"
            | b"pyvenv.cfg" | b"conda-meta" | b".venv" | b"venv" | b"site-packages" => {
                self.candidate = CacheKind::None
            }
            b".rustc_info.json" if !item.dir => self.cargo_tag = true,
            _ => (),
        }
    }

    fn kind(&self, path: &Path, now: Progress) -> CacheKind {
        if self.before.errors != now.errors
            || self.before.skipped != now.skipped
            || self.before.untracked != now.untracked
        {
            return CacheKind::None;
        }
        if self.candidate == CacheKind::CargoBuild
            && !(self.cargo_tag
                && path.parent().is_some_and(|dir| {
                    dir.join("Cargo.toml")
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file())
                }))
        {
            return CacheKind::None;
        }
        self.candidate
    }
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "扫描已取消")
}

impl Progress {
    // Sum per-item metadata hashes so traversal order and reader handoffs do
    // not matter. Directory stamps come from the opened cursor on Windows.
    fn record(&mut self, item: &Item, stamp: Stamp) {
        let mut hasher = DefaultHasher::new();
        (&item.name, stamp, item.dir, item.bytes, item.apparent).hash(&mut hasher);
        self.mark = self.mark.wrapping_add(hasher.finish());
    }

    fn add(&mut self, p: Self) {
        self.bytes = self.bytes.saturating_add(p.bytes);
        self.apparent = self.apparent.saturating_add(p.apparent);
        self.files += p.files;
        self.dirs += p.dirs;
        self.skipped += p.skipped;
        self.errors += p.errors;
        self.untracked += p.untracked;
        self.mark = self.mark.wrapping_add(p.mark);
    }
}

#[derive(Default)]
struct Tally {
    progress: Progress,
    children: Ranking<CHILDREN>,
    largest: Ranking<TOP>,
    caches: Ranking<TOP>,
}

impl Tally {
    fn merge(&mut self, other: Self) {
        self.progress.add(other.progress);
        self.children.merge(other.children);
        self.largest.merge(other.largest);
        self.caches.merge(other.caches);
    }
}

// Readers share the root cursor and hard-link identities. Each worker
// streams a subtree depth first and keeps its own bounded heaps and counters.
const SHARDS: usize = 32;
struct Walk {
    root: PathBuf,
    #[cfg(windows)]
    root_stamp: Stamp,
    volume: Volume,
    tree: platform::Tree,
    cursor: Mutex<Option<platform::Cursor>>,
    ids: [Mutex<HashSet<u64>>; SHARDS],
}

enum Event {
    Snapshot(usize, Progress),
    Directory(Entry),
}

type Inspect<'a> = dyn Fn(&Path, &OsStr, bool, u64) -> io::Result<()> + Sync + 'a;

impl Walk {
    fn new(path: &Path) -> io::Result<Self> {
        let volume = volume(path)?;
        let root: PathBuf = path.components().collect();
        let tree = platform::Tree::new(&root)?;
        let cursor = tree.open(&root)?;
        Ok(Self {
            root,
            #[cfg(windows)]
            root_stamp: cursor.stamp,
            volume,
            tree,
            cursor: Mutex::new(Some(cursor)),
            ids: Default::default(),
        })
    }

    // Once readers start accepting subtrees we must never reopen the root
    // stream, even if another process appends entries after EOF.
    fn next_root(&self) -> Next {
        let mut root = self.cursor.lock().unwrap();
        let next = root.as_mut().map_or(Next::End, platform::Cursor::next);
        if matches!(next, Next::End) {
            *root = None;
        }
        next
    }

    fn duplicate(&self, id: u64, progress: &mut Progress) -> bool {
        if id == 0 {
            progress.untracked += 1;
            return false;
        }
        // Shard sequential inode numbers evenly. Even after the cap, keep
        // filtering known IDs without allocating memory for unseen ones.
        let index = id.wrapping_mul(0x9e3779b97f4a7c15) >> (64 - SHARDS.ilog2());
        let mut ids = self.ids[index as usize].lock().unwrap();
        if ids.len() < SCAN_IDS / SHARDS {
            !ids.insert(id)
        } else if ids.contains(&id) {
            true
        } else {
            progress.untracked += 1;
            false
        }
    }

    fn finish(self, tally: Tally) -> Summary {
        let mut summary = Summary {
            root: self.root,
            #[cfg(windows)]
            root_stamp: self.root_stamp,
            volume: self.volume,
            progress: tally.progress,
            omitted: tally.children.count.saturating_sub(CHILDREN as u64),
            children: tally.children.finish(),
            largest: tally.largest.finish(),
            caches: tally.caches.finish(),
        };
        if summary.progress.untracked > 0 {
            for e in summary
                .children
                .iter_mut()
                .chain(&mut summary.largest)
                .chain(&mut summary.caches)
            {
                e.approximate = true;
            }
        }
        summary
    }

    // A preview takes the same path through all exclusions as a full scan,
    // but never opens or classifies any child directory.
    fn read(
        &self,
        cancel: &AtomicBool,
        worker: Option<(usize, &SyncSender<Event>)>,
        mut sharing: Option<share::Reader>,
        inspect: Option<&Inspect<'_>>,
    ) -> io::Result<Tally> {
        let mut tally = Tally::default();
        let mut now = Progress::default();
        let mut dir = self.root.clone();
        let protected_root = dir.iter().any(environment);
        let mut stack = Vec::<Frame>::new();
        let mut next_report = Instant::now() + INTERVAL;
        loop {
            if cancel.load(Relaxed) {
                return Err(interrupted());
            }
            if let Some((index, tx)) = worker
                && Instant::now() >= next_report
            {
                tx.send(Event::Snapshot(
                    index,
                    Progress {
                        skipped: now.skipped + now.duplicates,
                        ..now
                    },
                ))
                .map_err(|_| interrupted())?;
                next_report = Instant::now() + INTERVAL;
            }
            let next = match stack.last_mut() {
                None if sharing.as_ref().is_some_and(|r| r.depth != 0) => Next::End,
                None => self.next_root(),
                Some(frame) => frame.cursor.next(),
            };
            let item = match next {
                Next::Error => {
                    now.errors += 1;
                    continue;
                }
                Next::Skip => {
                    now.skipped += 1;
                    continue;
                }
                Next::End => {
                    let Some(frame) = stack.pop() else {
                        if let Some(reader) = &mut sharing
                            && let Some(frame) = reader.take(&mut dir, now)
                        {
                            stack.push(frame);
                            continue;
                        }
                        break;
                    };
                    let kind = frame.kind(&dir, now);
                    if stack.is_empty() || kind != CacheKind::None {
                        let entry = Entry {
                            path: dir.clone(),
                            is_dir: true,
                            errors: now.errors - frame.before.errors,
                            skipped: (now.skipped - frame.before.skipped)
                                + (now.duplicates - frame.before.duplicates),
                            kind,
                            approximate: now.untracked != frame.before.untracked,
                            stamp: frame.stamp,
                            own: frame.own,
                            mark: now.mark.wrapping_sub(frame.before.mark),
                            bytes: now.bytes - frame.before.bytes,
                            apparent: now.apparent - frame.before.apparent,
                            files: now.files - frame.before.files,
                            dirs: now.dirs - frame.before.dirs,
                        };
                        if kind != CacheKind::None && entry.bytes > 0 {
                            tally.caches.insert(entry.clone());
                        }
                        if stack.is_empty()
                            && let Some((_, tx)) = worker
                        {
                            let entry = match &mut sharing {
                                Some(reader) => reader.finish(entry),
                                None => Some(entry),
                            };
                            if let Some(entry) = entry {
                                tx.send(Event::Directory(entry))
                                    .map_err(|_| interrupted())?;
                            }
                        }
                    }
                    dir.pop();
                    continue;
                }
                Next::Item(item) => item,
            };
            #[cfg(windows)]
            let item = if item.sparse {
                let mut item = item;
                match platform::sparse_bytes(&dir.join(&item.name), item.stamp) {
                    Ok(n) => item.bytes = n,
                    Err(_) => now.errors += 1,
                }
                item
            } else {
                item
            };
            if let Some(inspect) = inspect {
                inspect(&dir, &item.name, item.dir, item.bytes)?;
            }
            if let Some(frame) = stack.last_mut() {
                frame.inspect(&item);
            }
            if item.key.is_some_and(|id| self.duplicate(id, &mut now)) {
                now.duplicates += 1;
                continue;
            }
            if item.dir && worker.is_none() {
                now.dirs += 1;
                tally.children.insert(Entry {
                    path: dir.join(item.name),
                    stamp: item.stamp,
                    own: (item.bytes, item.apparent),
                    mark: 0,
                    bytes: 0,
                    apparent: 0,
                    files: 0,
                    dirs: 1,
                    is_dir: true,
                    skipped: 0,
                    errors: 0,
                    kind: CacheKind::None,
                    approximate: false,
                });
                continue;
            }
            let before = now;
            now.bytes = now.bytes.saturating_add(item.bytes);
            now.apparent = now.apparent.saturating_add(item.apparent);
            if item.dir {
                now.dirs += 1;
                if sharing.as_ref().map_or(0, |s| s.depth) + stack.len() + 1 >= MAX_DEPTH {
                    now.skipped += 1;
                    continue;
                }
                let protected =
                    stack.last().map_or(protected_root, |f| f.protected) || environment(&item.name);
                dir.push(&item.name);
                match self.tree.open(&dir) {
                    Ok(cursor) => {
                        let mut frame = Frame::new(
                            cursor,
                            &dir,
                            before,
                            protected,
                            item.stamp,
                            (item.bytes, item.apparent),
                        );
                        now.record(&item, frame.stamp);
                        // The mark includes descendants only. A checked scan
                        // rooted at this directory never visits its own name.
                        frame.before.mark = now.mark;
                        let frame = match &mut sharing {
                            Some(reader) => reader.offer(&dir, &stack, frame),
                            None => Some(frame),
                        };
                        if let Some(frame) = frame {
                            stack.push(frame)
                        } else {
                            dir.pop();
                        }
                    }
                    Err(_) => {
                        now.errors += 1;
                        dir.pop();
                    }
                }
            } else {
                now.record(&item, item.stamp);
                now.files += 1;
                if stack.is_empty() || tally.largest.accepts(item.bytes, item.apparent) {
                    let entry = Entry {
                        path: dir.join(item.name),
                        stamp: item.stamp,
                        own: (0, 0),
                        mark: 0,
                        bytes: item.bytes,
                        apparent: item.apparent,
                        files: 1,
                        dirs: 0,
                        is_dir: false,
                        skipped: 0,
                        errors: 0,
                        kind: CacheKind::None,
                        approximate: false,
                    };
                    if stack.is_empty() {
                        tally.children.insert(entry.clone());
                    }
                    tally.largest.insert(entry);
                }
            }
        }
        now.skipped += now.duplicates;
        if let Some((index, tx)) = worker {
            let _ = tx.send(Event::Snapshot(index, now));
        }
        tally.progress = now;
        Ok(tally)
    }
}

/// List only the selected directory. Child directories are placeholders
/// (bytes = files = 0, dirs = 1) and never reported as cache candidates.
#[allow(dead_code)]
pub fn shallow(path: &Path) -> io::Result<Summary> {
    shallow_cancel(path, &AtomicBool::new(false))
}

/// Allow an interactive preview to stop even in a very wide directory.
pub fn shallow_cancel(path: &Path, cancel: &AtomicBool) -> io::Result<Summary> {
    if cancel.load(Relaxed) {
        return Err(interrupted());
    }
    let walk = Walk::new(path)?;
    let tally = walk.read(cancel, None, None, None)?;
    Ok(walk.finish(tally))
}

/// Run from a background thread. Completed immediate subdirectories and
/// throttled progress are delivered on the caller's thread. Workers never
/// rescan a subtree, and a bounded event queue limits UI backpressure.
pub fn scan_layered(
    path: &Path,
    cancel: &AtomicBool,
    report: impl FnMut(Progress),
    layer: impl FnMut(Entry),
) -> io::Result<Summary> {
    scan_inner(path, cancel, report, layer, None)
}

/// Recheck every descendant before cleanup, including duplicate names
/// for a hard-linked file that accounting would otherwise omit. The last
/// argument is allocated bytes from the same metadata read as the scan.
pub fn scan_checked(
    path: &Path,
    cancel: &AtomicBool,
    inspect: &Inspect<'_>,
) -> io::Result<Summary> {
    scan_inner(path, cancel, |_| {}, |_| {}, Some(inspect))
}

fn scan_inner(
    path: &Path,
    cancel: &AtomicBool,
    mut report: impl FnMut(Progress),
    mut layer: impl FnMut(Entry),
    inspect: Option<&Inspect<'_>>,
) -> io::Result<Summary> {
    if cancel.load(Relaxed) {
        return Err(interrupted());
    }
    let walk = Walk::new(path)?;
    report(Progress::default());
    if cancel.load(Relaxed) {
        return Err(interrupted());
    }
    #[cfg(target_os = "linux")]
    let limit = platform::reader_limit();
    #[cfg(not(target_os = "linux"))]
    let limit = if cfg!(windows) { 8 } else { 4 };
    let workers =
        thread::available_parallelism().map_or(2, |n| n.get().saturating_sub(1).clamp(1, limit));
    let tally = thread::scope(|scope| -> io::Result<Tally> {
        let walk = &walk;
        let (tx, rx) = sync_channel(32);
        let mut readers = Vec::new();
        for (index, sharing) in share::readers(workers).enumerate() {
            let tx = tx.clone();
            readers.push(
                thread::Builder::new()
                    .name(format!("disk-reader-{index}"))
                    .spawn_scoped(scope, move || {
                        #[cfg(windows)]
                        platform::background();
                        walk.read(cancel, Some((index, &tx)), sharing, inspect)
                    })?,
            );
        }
        drop(tx);
        let mut tally = Tally::default();
        let mut snapshots = vec![Progress::default(); workers];
        let mut next_report = Instant::now() + INTERVAL;
        for event in rx {
            if cancel.load(Relaxed) {
                break;
            }
            match event {
                Event::Directory(entry) => {
                    tally.children.insert(entry.clone());
                    layer(entry);
                }
                Event::Snapshot(index, progress) => {
                    snapshots[index] = progress;
                    if Instant::now() >= next_report {
                        let mut total = Progress::default();
                        for snapshot in &snapshots {
                            total.add(*snapshot);
                        }
                        report(total);
                        next_report = Instant::now() + INTERVAL;
                    }
                }
            }
        }
        for reader in readers {
            tally.merge(
                reader
                    .join()
                    .map_err(|_| io::Error::other("磁盘读取线程异常退出"))??,
            );
        }
        Ok(tally)
    })?;
    if cancel.load(Relaxed) {
        return Err(interrupted());
    }
    report(tally.progress);
    Ok(walk.finish(tally))
}

/// The non-streaming entry point for command-line tools and tests.
pub fn scan(path: &Path, cancel: &AtomicBool, report: impl FnMut(Progress)) -> io::Result<Summary> {
    scan_layered(path, cancel, report, |_| {})
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use rustix::fs::{self as unix, AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags};
    use std::{
        collections::HashMap,
        fs::{self, File},
        os::unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::MetadataExt,
        },
    };

    pub(super) fn reader_limit() -> usize {
        use rustix::process::{Resource, getrlimit};
        // One open directory per stack frame. Reserve descriptors for the UI.
        let fds = getrlimit(Resource::Nofile).current.unwrap_or(u64::MAX);
        (fds.saturating_sub(128) / MAX_DEPTH as u64).clamp(1, 8) as usize
    }

    pub(super) fn volume(path: &Path) -> io::Result<Volume> {
        let info = unix::statvfs(path)?;
        let unit = if info.f_frsize == 0 {
            info.f_bsize
        } else {
            info.f_frsize
        };
        Ok(Volume {
            total: unit.saturating_mul(info.f_blocks),
            available: unit.saturating_mul(info.f_bavail),
        })
    }

    fn decode(raw: &[u8]) -> PathBuf {
        let mut bytes = Vec::with_capacity(raw.len());
        let mut p = 0;
        while p < raw.len() {
            if raw[p] == b'\\'
                && let Some(octal) = raw.get(p + 1..p + 4)
                && let Some(ch) = match octal {
                    b"040" => Some(b' '),
                    b"011" => Some(b'\t'),
                    b"012" => Some(b'\n'),
                    b"134" => Some(b'\\'),
                    _ => None,
                }
            {
                bytes.push(ch);
                p += 4;
            } else {
                bytes.push(raw[p]);
                p += 1;
            }
        }
        OsString::from_vec(bytes).into()
    }

    type Boundaries = HashMap<PathBuf, HashSet<OsString>>;

    // Inspect the mount table before touching any selected path: stat on a
    // disconnected SSHFS or GVFS mount can otherwise block indefinitely.
    fn boundaries(path: &Path, raw: &[u8]) -> io::Result<Boundaries> {
        let mut children = Boundaries::new();
        let mut local = false;
        let mut depth = 0;
        for line in raw.split(|&b| b == b'\n').filter(|line| !line.is_empty()) {
            let mut cols = line.split(|&b| b == b' ');
            let mount = decode(cols.nth(4).ok_or_else(|| invalid("无法解析挂载表"))?);
            if path.starts_with(&mount) && mount.as_os_str().len() >= depth {
                depth = mount.as_os_str().len();
                let fs = cols
                    .skip_while(|&col| col != b"-")
                    .nth(1)
                    .ok_or_else(|| invalid("挂载类型缺失"))?;
                local = matches!(
                    fs,
                    b"ext2"
                        | b"ext3"
                        | b"ext4"
                        | b"btrfs"
                        | b"zfs"
                        | b"xfs"
                        | b"f2fs"
                        | b"overlay"
                        | b"vfat"
                        | b"msdos"
                        | b"exfat"
                        | b"ntfs"
                        | b"ntfs3"
                        | b"fuseblk"
                        | b"tmpfs"
                        | b"bcachefs"
                        | b"ramfs"
                        | b"erofs"
                        | b"squashfs"
                );
            }
            if mount.starts_with(path)
                && mount != path
                && let (Some(parent), Some(name)) = (mount.parent(), mount.file_name())
            {
                children
                    .entry(parent.to_owned())
                    .or_default()
                    .insert(name.to_owned());
            }
        }
        if !local {
            return Err(invalid("仅支持本地存储，不扫描网络盘或系统虚拟文件系统"));
        }
        Ok(children)
    }

    fn mounts(path: &Path) -> io::Result<Boundaries> {
        boundaries(path, &fs::read("/proc/self/mountinfo")?)
    }

    fn stamp(meta: &fs::Metadata) -> Stamp {
        Stamp {
            device: meta.dev(),
            inode: meta.ino(),
            modified: [meta.ctime() as u64, meta.ctime_nsec() as u64],
        }
    }

    pub(super) fn same(entry: &Entry) -> bool {
        // A bind mount can appear deep below a directory without changing
        // its own timestamps. Do not qualify such a tree for cleanup.
        if entry.is_dir && !mounts(&entry.path).is_ok_and(|children| children.is_empty()) {
            return false;
        }
        entry.path.symlink_metadata().is_ok_and(|m| {
            stamp(&m) == entry.stamp
                && m.is_dir() == entry.is_dir
                && (entry.is_dir || (m.is_file() && m.len() == entry.apparent))
        })
    }

    pub(super) fn check(path: &Path) -> io::Result<()> {
        mounts(path)?;
        for component in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
            let m = component.symlink_metadata()?;
            if !m.is_dir() && !m.is_file() {
                return Err(invalid("不支持符号链接或特殊文件"));
            }
        }
        Ok(())
    }

    // openat2 pins each cursor below the selected root. Even a replaced
    // component or a newly created bind mount cannot redirect traversal.
    const DIRECTORY: OFlags = OFlags::CLOEXEC.union(OFlags::DIRECTORY);

    pub(super) struct Tree {
        root: PathBuf,
        handle: File,
        device: u64,
        boundaries: Boundaries,
    }

    impl Tree {
        pub(super) fn new(path: &Path) -> io::Result<Self> {
            let boundaries = mounts(path)?;
            let handle = File::from(unix::openat2(
                unix::CWD,
                path,
                DIRECTORY,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )?);
            let device = handle.metadata()?.dev();
            Ok(Self {
                root: path.to_owned(),
                handle,
                device,
                boundaries,
            })
        }

        pub(super) fn open(&self, path: &Path) -> io::Result<Cursor> {
            let relative = path
                .strip_prefix(&self.root)
                .map_err(|_| invalid("路径超出扫描根目录"))?;
            // The root handle is only used as a base for openat2. Give the
            // reader ownership of each new fd, without reopening via procfs.
            let entries = if relative.as_os_str().is_empty() {
                Dir::new(self.handle.try_clone()?)?
            } else {
                Dir::new(unix::openat2(
                    &self.handle,
                    relative,
                    DIRECTORY,
                    Mode::empty(),
                    ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV | ResolveFlags::BENEATH,
                )?)?
            };
            Ok(Cursor {
                entries,
                device: self.device,
                excluded: self.boundaries.get(path).cloned(),
            })
        }
    }

    pub(super) struct Cursor {
        entries: Dir,
        device: u64,
        excluded: Option<HashSet<OsString>>,
    }
    impl Cursor {
        pub(super) fn next(&mut self) -> Next {
            let entry = loop {
                match self.entries.next() {
                    None => return Next::End,
                    Some(Err(_)) => return Next::Error,
                    Some(Ok(entry)) if matches!(entry.file_name().to_bytes(), b"." | b"..") => {
                        continue;
                    }
                    Some(Ok(entry)) => break entry,
                }
            };
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if !matches!(
                entry.file_type(),
                FileType::RegularFile | FileType::Directory | FileType::Unknown
            ) || self.excluded.as_ref().is_some_and(|set| set.contains(name))
            {
                return Next::Skip;
            }
            let Ok(meta) = self.entries.fd().and_then(|dir| {
                unix::statat(
                    dir,
                    entry.file_name(),
                    AtFlags::SYMLINK_NOFOLLOW | AtFlags::NO_AUTOMOUNT,
                )
            }) else {
                return Next::Error;
            };
            if meta.st_dev != self.device {
                return Next::Skip;
            }
            let dir = match FileType::from_raw_mode(meta.st_mode) {
                FileType::Directory => true,
                FileType::RegularFile => false,
                _ => return Next::Skip,
            };
            Next::Item(Item {
                name: name.to_owned(),
                stamp: Stamp {
                    device: meta.st_dev,
                    inode: meta.st_ino,
                    modified: [meta.st_ctime as u64, meta.st_ctime_nsec],
                },
                dir,
                bytes: (meta.st_blocks as u64).saturating_mul(512),
                apparent: meta.st_size as u64,
                key: (!dir && meta.st_nlink > 1).then_some(meta.st_ino),
            })
        }
    }

    #[cfg(test)]
    #[test]
    fn reject_network_before_any_io_and_skip_same_volume_bind_mounts() {
        let table = br"1 1 8:1 / / rw - ext4 /dev/root rw
2 1 0:51 / /home/u/net\040drive rw - fuse.sshfs user@remote rw
3 1 8:1 /secrets /home/u/attached rw - ext4 /dev/root rw
";
        assert!(boundaries(Path::new("/home/u/net drive/path"), table).is_err());
        let list = boundaries(Path::new("/home/u"), table).unwrap();
        assert!(list[Path::new("/home/u")].contains(OsStr::new("attached")));
        assert!(list[Path::new("/home/u")].contains(OsStr::new("net drive")));
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::{
        ffi::c_void,
        fs::{File, OpenOptions},
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, OpenOptionsExt},
            io::AsRawHandle,
        },
        path::Prefix,
    };

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
        fn GetFileInformationByHandle(handle: *mut c_void, info: *mut u32) -> i32;
        fn GetDiskFreeSpaceExW(
            dir: *const u16,
            available: *mut u64,
            total: *mut u64,
            free: *mut u64,
        ) -> i32;
        fn GetFileInformationByHandleEx(
            handle: *mut c_void,
            class: i32,
            out: *mut c_void,
            bytes: u32,
        ) -> i32;
    }

    fn terminated(path: &Path) -> io::Result<Vec<u16>> {
        let mut chars: Vec<u16> = path.as_os_str().encode_wide().collect();
        if chars.contains(&0) {
            return Err(invalid("路径包含非法字符"));
        }
        chars.push(0);
        Ok(chars)
    }

    const REPARSE_POINT: u32 = 0x400;
    const OFFLINE: u32 = 0x1000;
    pub(super) fn check(path: &Path) -> io::Result<()> {
        let Some(Component::Prefix(prefix)) = path.components().next() else {
            return Err(invalid("请选择本机盘符下的目录"));
        };
        let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
            return Err(invalid("不能扫描网络共享或设备路径"));
        };
        let drive = [letter as u16, 58, 92, 0];
        // SAFETY: drive is a NUL-terminated drive root.
        if !matches!(unsafe { GetDriveTypeW(drive.as_ptr()) }, 2 | 3 | 6) {
            return Err(invalid("不能扫描映射盘或不可用磁盘"));
        }
        let mut prefix = PathBuf::new();
        for component in path.components() {
            prefix.push(component);
            let Component::Normal(name) = component else {
                continue;
            };
            if name.as_encoded_bytes().contains(&b':') {
                return Err(invalid("不支持备用数据流"));
            }
            let attrs = prefix.symlink_metadata()?.file_attributes();
            if attrs & (REPARSE_POINT | OFFLINE) != 0 {
                return Err(invalid("不能扫描链接、挂载点或离线内容"));
            }
        }
        Ok(())
    }

    pub(super) fn volume(path: &Path) -> io::Result<Volume> {
        let dir = if path.symlink_metadata()?.is_file() {
            path.parent().ok_or_else(|| invalid("文件没有父目录"))?
        } else {
            path
        };
        let wide = terminated(dir)?;
        let mut result = Volume::default();
        // SAFETY: Result fields are valid non-overlapping u64 outputs.
        if unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut result.available,
                &mut result.total,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(result)
    }

    // BY_HANDLE_FILE_INFORMATION has thirteen DWORDs including three FILETIMEs.
    fn info(file: &File) -> io::Result<[u32; 13]> {
        let mut fields = [0; 13];
        // SAFETY: The handle is borrowed; the buffer holds the entire result.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), fields.as_mut_ptr()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(fields)
    }

    pub(super) fn background() {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> *mut c_void;
            fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
        }
        // Keep CPU priority below the UI without assigning every directory
        // query the lowest I/O priority on a busy system drive.
        const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
        // SAFETY: This thread is owned by the current scan.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }

    pub(super) fn identity(path: &Path) -> io::Result<(u64, u64)> {
        let fields = attributes(path)?;
        let id = stamp(&fields);
        if fields[0] & (REPARSE_POINT | OFFLINE) != 0 || fields[0] & 0x10 == 0 || id.inode == 0 {
            return Err(invalid("不是本地目录"));
        }
        Ok((id.device, id.inode))
    }

    fn metadata_handle(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .access_mode(0x80)
            .custom_flags(0x02000000 | 0x00200000)
            .open(path)
    }

    fn attributes(path: &Path) -> io::Result<[u32; 13]> {
        info(&metadata_handle(path)?)
    }

    // NTFS enumeration can return zero allocation for nonempty sparse
    // files. Query only those entries, keeping ordinary reads batched.
    pub(super) fn sparse_bytes(path: &Path, expected: Stamp) -> io::Result<u64> {
        let file = metadata_handle(path)?;
        let fields = info(&file)?;
        if fields[0] & (REPARSE_POINT | OFFLINE | 0x10) != 0 || stamp(&fields) != expected {
            return Err(invalid("文件已变化"));
        }
        const FILE_COMPRESSION_INFO: i32 = 8;
        let mut data = [0u64; 2];
        // SAFETY: file stays open and the aligned buffer covers the entire
        // 16-byte FILE_COMPRESSION_INFO. Its first member is a LARGE_INTEGER.
        if unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FILE_COMPRESSION_INFO,
                data.as_mut_ptr().cast(),
                std::mem::size_of_val(&data) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(data[0])
    }

    fn high_low(hi: u32, lo: u32) -> u64 {
        (hi as u64) << 32 | lo as u64
    }
    fn stamp(fields: &[u32; 13]) -> Stamp {
        Stamp {
            device: fields[7] as u64,
            inode: high_low(fields[11], fields[12]),
            modified: [
                high_low(fields[6], fields[5]),
                high_low(fields[2], fields[1]),
            ],
        }
    }

    pub(super) fn same(entry: &Entry) -> bool {
        let Ok(fields) = attributes(&entry.path) else {
            return false;
        };
        fields[0] & (REPARSE_POINT | OFFLINE) == 0
            && (fields[0] & 0x10 != 0) == entry.is_dir
            && stamp(&fields) == entry.stamp
            && (entry.is_dir || high_low(fields[8], fields[9]) == entry.apparent)
    }

    pub(super) struct Tree {
        device: u64,
    }
    impl Tree {
        pub(super) fn new(path: &Path) -> io::Result<Self> {
            Ok(Self {
                device: attributes(path)?[7] as u64,
            })
        }
        pub(super) fn open(&self, path: &Path) -> io::Result<Cursor> {
            const BACKUP_SEMANTICS: u32 = 0x02000000;
            const OPEN_REPARSE_POINT: u32 = 0x00200000;
            const LIST_AND_READ_ATTRIBUTES: u32 = 0x81;
            let handle = OpenOptions::new()
                .access_mode(LIST_AND_READ_ATTRIBUTES)
                .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
                .open(path)?;
            let fields = info(&handle)?;
            if fields[0] & (REPARSE_POINT | OFFLINE) != 0
                || fields[0] & 0x10 == 0
                || fields[7] as u64 != self.device
            {
                return Err(invalid("不是本地目录"));
            }
            Ok(Cursor {
                handle,
                stamp: stamp(&fields),
                buf: vec![0u64; 4096],
                offset: None,
                ended: false,
            })
        }
    }

    // One batched directory query gives file IDs, lengths and allocation
    // sizes. Avoid a separate CreateFileW on every file and cloud placeholder.
    pub(super) struct Cursor {
        handle: File,
        pub(super) stamp: Stamp,
        buf: Vec<u64>,
        offset: Option<usize>,
        ended: bool,
    }
    impl Cursor {
        pub(super) fn next(&mut self) -> Next {
            const FILE_ID_BOTH_DIRECTORY_INFO: i32 = 10;
            const ERROR_NO_MORE_FILES: i32 = 18;
            const DIRECTORY: u32 = 0x10;
            const HEADER: usize = 104;
            if self.ended {
                return Next::End;
            }
            loop {
                let offset = if let Some(offset) = self.offset {
                    offset
                } else {
                    // SAFETY: Buffer is u64-aligned and writable over exactly
                    // the supplied byte count. The handle is held by self.
                    let ok = unsafe {
                        GetFileInformationByHandleEx(
                            self.handle.as_raw_handle(),
                            FILE_ID_BOTH_DIRECTORY_INFO,
                            self.buf.as_mut_ptr().cast(),
                            (self.buf.len() * 8) as u32,
                        )
                    };
                    if ok == 0 {
                        self.ended = true;
                        return if io::Error::last_os_error().raw_os_error()
                            == Some(ERROR_NO_MORE_FILES)
                        {
                            Next::End
                        } else {
                            Next::Error
                        };
                    }
                    0
                };
                // FILE_ID_BOTH_DIR_INFO on x64 has a variable UTF-16 name
                // after 104 bytes. Decode integers without unaligned loads.
                let fields = &self.buf[offset / 8..];
                let next = fields[0] as u32 as usize;
                let attrs = fields[7] as u32;
                let len = (fields[7] >> 32) as usize;
                let remaining = fields.len() * 8;
                if (next != 0
                    && (!next.is_multiple_of(8) || next < HEADER || next > remaining - HEADER))
                    || len < 2
                    || !len.is_multiple_of(2)
                    || len > remaining - HEADER
                    || (next != 0 && len > next - HEADER)
                {
                    self.ended = true;
                    return Next::Error;
                }
                self.offset = (next != 0).then_some(offset + next);
                if attrs & (REPARSE_POINT | OFFLINE) != 0 {
                    return Next::Skip;
                }
                // SAFETY: Bounds, length and alignment are established above.
                let chars = unsafe {
                    std::slice::from_raw_parts(fields[HEADER / 8..].as_ptr().cast::<u16>(), len / 2)
                };
                if chars == [46] || chars == [46, 46] {
                    continue;
                }
                if chars.iter().any(|c| matches!(c, 0 | 47 | 58 | 92)) {
                    return Next::Skip;
                }
                let dir = attrs & DIRECTORY != 0;
                let key = fields[12];
                return Next::Item(Item {
                    name: OsString::from_wide(chars),
                    sparse: !dir && attrs & 0x200 != 0 && fields[5] > 0,
                    stamp: Stamp {
                        device: self.stamp.device,
                        inode: key,
                        modified: [fields[3], fields[1]],
                    },
                    dir,
                    bytes: fields[6],
                    apparent: fields[5],
                    key: (!dir).then_some(key),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            static SERIAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let path = (if cfg!(target_os = "macos") {
                std::env::temp_dir().canonicalize().unwrap()
            } else {
                std::env::temp_dir()
            })
            .join(format!(
                "lanhub-usage-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn scan(&self) -> Summary {
            scan(&self.0, &AtomicBool::new(false), |_| {}).unwrap()
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn duplicate_limit_and_missing_ids_mark_all_rows_as_estimates() {
        let temp = Temp::new();
        fs::write(temp.0.join("item"), vec![1; 8192]).unwrap();
        let walk = Walk::new(&temp.0).unwrap();
        let mut tally = walk
            .read(&AtomicBool::new(false), None, None, None)
            .unwrap();
        let mut progress = Progress::default();
        assert!(!walk.duplicate(0, &mut progress));
        let id = u64::MAX;
        let index = id.wrapping_mul(0x9e3779b97f4a7c15) >> (64 - SHARDS.ilog2());
        walk.ids[index as usize]
            .lock()
            .unwrap()
            .extend(1..=(SCAN_IDS / SHARDS) as u64);
        assert!(!walk.duplicate(id, &mut progress));
        assert_eq!(progress.untracked, 2);
        tally.progress.add(progress);
        let summary = walk.finish(tally);
        assert!(summary.children[0].approximate && summary.largest[0].approximate);
    }

    #[test]
    fn sizes_order_unicode_and_identity() {
        let temp = Temp::new();
        let folder = temp.0.join("子目录");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a"), vec![1; 8192]).unwrap();
        let file = temp.0.join("large data");
        fs::write(&file, vec![1; 24576]).unwrap();
        let data = temp.scan();
        assert!(data.volume.total > 0 && data.volume.available <= data.volume.total);
        assert_eq!(data.progress.files, 2);
        assert_eq!(data.progress.dirs, 1);
        assert_eq!(data.progress.errors, 0);
        assert_eq!(data.children.len(), 2);
        assert_eq!(data.largest[0].path, file);
        assert!(data.children.iter().all(|e| e.unchanged()));
        assert!(data.largest[0].unchanged());
        fs::rename(&file, folder.join("old")).unwrap();
        fs::write(&file, vec![1; 24576]).unwrap();
        assert!(!data.largest[0].unchanged());
        fs::rename(&folder, temp.0.join("old folder")).unwrap();
        fs::create_dir(&folder).unwrap();
        assert!(!data.children.iter().find(|e| e.is_dir).unwrap().unchanged());
    }

    #[test]
    fn excludes_project_paths_and_environment_caches() {
        let temp = Temp::new();
        for folder in [
            "target",
            ".venv/__pycache__",
            "src/__pycache__",
            "extra/__pycache__",
            ".cache/thumbnails",
        ] {
            let path = temp.0.join(folder);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("module.pyc"), vec![1; 8192]).unwrap();
        }
        fs::write(temp.0.join("extra/__pycache__/source.py"), b"user file").unwrap();
        fs::write(temp.0.join(".cache/thumbnails/pyvenv.cfg"), b"").unwrap();
        let data = temp.scan();
        assert_eq!(data.caches.len(), 1);
        assert_eq!(data.caches[0].path, temp.0.join("src/__pycache__"));
        fs::write(temp.0.join("Cargo.toml"), b"").unwrap();
        fs::write(temp.0.join("target/.rustc_info.json"), b"{}").unwrap();
        assert_eq!(temp.scan().caches.len(), 2);
        fs::write(temp.0.join("target/Cargo.toml"), b"").unwrap();
        assert_eq!(temp.scan().caches.len(), 1);
    }

    #[test]
    fn cancellation_before_and_while_scanning() {
        let temp = Temp::new();
        let flag = AtomicBool::new(true);
        assert_eq!(
            shallow_cancel(&temp.0, &flag).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(
            scan(&temp.0, &flag, |_| panic!()).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
        flag.store(false, Relaxed);
        assert_eq!(
            scan(&temp.0, &flag, |_| flag.store(true, Relaxed))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(check_local(Path::new("relative")).is_err());
        assert!(check_local(&temp.0.join("..")).is_err());
    }

    #[test]
    fn preview_and_layers_do_not_rescan_or_follow_child_links() {
        let temp = Temp::new();
        fs::write(temp.0.join("top"), b"abc").unwrap();
        for i in 0..64 {
            let path = temp.0.join(i.to_string()).join("inner");
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("item"), b"nested").unwrap();
        }
        fs::hard_link(temp.0.join("0/inner/item"), temp.0.join("1/alias")).unwrap();
        #[cfg(target_os = "linux")]
        std::os::unix::fs::symlink(&temp.0, temp.0.join("loop")).unwrap();
        let preview = shallow(&temp.0).unwrap();
        assert_eq!(preview.root, temp.0);
        assert_eq!(preview.children.len(), 65);
        assert_eq!(preview.progress.files, 1);
        assert_eq!(preview.progress.dirs, 64);
        assert_eq!(preview.largest.len(), 1);
        assert!(preview.caches.is_empty());
        for e in preview.children.iter().filter(|e| e.is_dir) {
            assert_eq!(
                (e.bytes, e.apparent, e.files, e.dirs, e.kind),
                (0, 0, 0, 1, CacheKind::None)
            );
        }
        let caller = thread::current().id();
        let mut layers = Vec::new();
        let mut updates = Vec::new();
        let data = scan_layered(
            &temp.0,
            &AtomicBool::new(false),
            |p| updates.push(p),
            |e| {
                assert_eq!(thread::current().id(), caller);
                assert_eq!(e.path.parent(), Some(temp.0.as_path()));
                assert!(e.is_dir);
                assert_eq!(e.dirs, 2);
                layers.push(e);
            },
        )
        .unwrap();
        assert_eq!(layers.len(), 64);
        layers.sort_unstable_by(|a, b| b.cmp(a));
        assert!(layers.iter().eq(data.children.iter().filter(|e| e.is_dir)));
        for row in &layers {
            let pre = preview
                .children
                .iter()
                .find(|e| e.path == row.path)
                .unwrap();
            assert_eq!(pre.cache_stamp().1, row.cache_stamp().1);
            #[cfg(target_os = "linux")]
            assert_eq!(pre.cache_stamp(), row.cache_stamp());
        }
        assert_eq!(data.progress.files, 65);
        assert_eq!(data.progress.dirs, 128);
        assert!(data.progress.skipped >= 1);
        assert_eq!(data.progress.errors, 0);
        assert_eq!(
            data.progress.files,
            layers.iter().map(|e| e.files).sum::<u64>() + 1
        );
        assert_eq!(updates[0].files, 0);
        assert_eq!(updates.last().unwrap().files, 65);
        assert!(updates.windows(2).all(|p| p[1].files >= p[0].files));
    }

    #[test]
    fn cancellation_during_layer_delivery_unblocks_pending_workers() {
        let temp = Temp::new();
        for i in 0..128 {
            fs::create_dir(temp.0.join(i.to_string())).unwrap();
        }
        let flag = AtomicBool::new(false);
        let mut delivered = 0;
        let result = scan_layered(
            &temp.0,
            &flag,
            |_| {},
            |_| {
                delivered += 1;
                flag.store(true, Relaxed);
            },
        );
        assert_eq!(delivered, 1);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn bounded_rankings_keep_largest_entries() {
        let temp = Temp::new();
        for i in 0..CHILDREN + 7 {
            fs::write(temp.0.join(i.to_string()), b"").unwrap();
        }
        fs::write(temp.0.join("final"), vec![1; 16384]).unwrap();
        let data = temp.scan();
        assert_eq!(data.omitted, 8);
        let preview = shallow(&temp.0).unwrap();
        assert_eq!(preview.omitted, 8);
        assert_eq!(preview.children.len(), CHILDREN);
        assert_eq!(data.children.len(), CHILDREN);
        assert_eq!(data.largest.len(), TOP);
        assert_eq!(data.children[0].path, temp.0.join("final"));
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn one_large_branch_reports_one_complete_layer() {
        #[cfg(target_os = "linux")]
        use std::os::unix::{ffi::OsStrExt, fs::symlink};
        let temp = Temp::new();
        #[cfg(target_os = "linux")]
        let branch = temp.0.join(OsStr::from_bytes(b"tree-\xff"));
        #[cfg(windows)]
        let branch = temp.0.join("用户目录");
        for index in 0..64 {
            let dir = branch.join(index.to_string()).join("inner");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("item"), b"data").unwrap();
        }
        fs::hard_link(branch.join("0/inner/item"), branch.join("63/alias")).unwrap();
        #[cfg(target_os = "linux")]
        symlink(&branch, branch.join("1/loop")).unwrap();
        for dir in ["2/inner/__pycache__", "3/.venv/__pycache__"] {
            let path = branch.join(dir);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("module.pyc"), vec![1; 8192]).unwrap();
        }

        let mut layers = Vec::new();
        let data = scan_layered(
            &temp.0,
            &AtomicBool::new(false),
            |_| {},
            |entry| layers.push(entry),
        )
        .unwrap();
        let p = data.progress;
        assert_eq!((p.files, p.dirs, p.errors), (66, 132, 0));
        assert_eq!(p.skipped, 1 + u64::from(cfg!(target_os = "linux")));
        assert_eq!(layers.len(), 1);
        assert_eq!(layers, data.children);
        let entry = &layers[0];
        assert_eq!(entry.path, branch);
        assert!(entry.unchanged());
        assert_eq!(
            (entry.files, entry.dirs, entry.bytes, entry.apparent),
            (p.files, p.dirs, p.bytes, p.apparent)
        );
        assert_eq!(data.caches.len(), 1);
        assert_eq!(data.caches[0].path, branch.join("2/inner/__pycache__"));
    }

    #[test]
    fn checked_rescan_matches_shared_workers_and_detects_deep_replacements() {
        let temp = Temp::new();
        let root = temp.0.join("one");
        for idx in 0..80 {
            let sub = root.join(idx.to_string()).join("nested");
            fs::create_dir_all(&sub).unwrap();
            fs::write(sub.join("data"), b"before").unwrap();
        }
        let entry = temp.scan().children.remove(0);
        let cancel = AtomicBool::new(false);
        let rescan = || scan_checked(&root, &cancel, &|_, _, _, _| Ok(())).unwrap();
        assert!(entry.matches_tree(&rescan()));
        let path = root.join("17/nested/data");
        fs::rename(&path, temp.0.join("outside")).unwrap();
        fs::write(&path, b"after!").unwrap();
        let changed = rescan();
        assert_eq!(entry.files, changed.progress.files);
        assert!(!entry.matches_tree(&changed));
    }

    #[test]
    fn root_cursor_stays_exhausted_while_workers_finish_subtrees() {
        let temp = Temp::new();
        let walk = Walk::new(&temp.0).unwrap();
        assert!(matches!(walk.next_root(), Next::End));
        fs::write(temp.0.join("new"), b"data").unwrap();
        assert!(walk.cursor.lock().unwrap().is_none());
        assert!(matches!(walk.next_root(), Next::End));
    }

    #[cfg(unix)]
    #[test]
    fn sparse_accounting_hard_links_and_symlink_loops() {
        let temp = Temp::new();
        let path = temp.0.join("sparse");
        fs::File::create(&path).unwrap().set_len(1 << 30).unwrap();
        fs::hard_link(&path, temp.0.join("alias")).unwrap();
        let link = temp.0.join("loop");
        std::os::unix::fs::symlink(&temp.0, &link).unwrap();
        assert!(check_local(&link.join("sparse")).is_err());
        assert!(shallow(&link).is_err());
        assert!(scan(&link, &AtomicBool::new(false), |_| {}).is_err());
        let data = temp.scan();
        assert_eq!(data.progress.bytes, 0);
        assert_eq!(data.progress.apparent, 1 << 30);
        assert_eq!(data.progress.files, 1);
        assert_eq!(data.progress.skipped, 2);
    }
}

#[cfg(target_os = "macos")]
#[path = "usage_macos.rs"]
mod platform;
