//! Lend a subtree to an idle reader. A zero-capacity channel means we never
//! queue open directory handles or wait for another worker while descending.
use super::*;
use std::sync::{
    Arc,
    mpsc::{Receiver, TrySendError},
};

#[derive(Default)]
struct Layer {
    root: Option<Entry>,
    extra: Progress,
}

type Group = Arc<Mutex<Layer>>;

struct Work {
    path: PathBuf,
    frame: Frame,
    depth: usize,
    group: Group,
    sender: SyncSender<Work>,
}

struct Pool {
    waiting: AtomicBool,
    incoming: Mutex<Receiver<Work>>,
}

pub(super) struct Reader {
    pool: Arc<Pool>,
    sender: Option<SyncSender<Work>>,
    group: Option<Group>,
    pub(super) depth: usize,
}

pub(super) fn readers(count: usize) -> impl Iterator<Item = Option<Reader>> {
    let (tx, rx) = sync_channel(0);
    let pool = Arc::new(Pool {
        waiting: AtomicBool::new(false),
        incoming: Mutex::new(rx),
    });
    (0..count).map(move |_| {
        (cfg!(any(target_os = "linux", windows)) && count > 1).then(|| Reader {
            pool: pool.clone(),
            sender: Some(tx.clone()),
            group: None,
            depth: 0,
        })
    })
}

impl Reader {
    // Only split below non-cache ancestors. Cache qualification depends on
    // seeing all errors and exclusions while the candidate frame is alive.
    pub(super) fn offer(&mut self, path: &Path, stack: &[Frame], frame: Frame) -> Option<Frame> {
        if stack.is_empty()
            || !self.pool.waiting.load(Relaxed)
            || frame.candidate != CacheKind::None
            || stack.iter().any(|f| f.candidate != CacheKind::None)
        {
            return Some(frame);
        }
        let sender = self.sender.as_ref().unwrap();
        let job = Work {
            path: path.to_owned(),
            frame,
            depth: self.depth + stack.len(),
            group: self.group.get_or_insert_with(Default::default).clone(),
            sender: sender.clone(),
        };
        match sender.try_send(job) {
            Ok(()) => None,
            Err(TrySendError::Full(job) | TrySendError::Disconnected(job)) => Some(job.frame),
        }
    }

    pub(super) fn take(&mut self, dir: &mut PathBuf, now: Progress) -> Option<Frame> {
        // Only active readers hold senders. The last one finishing wakes
        // everyone, including on cancellation, with no sentinel required.
        self.sender.take();
        let rx = self.pool.incoming.lock().unwrap();
        self.pool.waiting.store(true, Relaxed);
        let job = rx.recv();
        self.pool.waiting.store(false, Relaxed);
        let mut job = job.ok()?;
        self.sender = Some(job.sender);
        self.group = Some(job.group);
        self.depth = job.depth;
        *dir = job.path;
        // The sending reader already counted the directory entry itself.
        job.frame.before = now;
        Some(job.frame)
    }

    // Report each immediate child exactly once, whichever reader finishes last.
    pub(super) fn finish(&mut self, entry: Entry) -> Option<Entry> {
        let Some(group) = self.group.take() else {
            return Some(entry);
        };
        {
            let mut layer = group.lock().unwrap();
            if self.depth == 0 {
                layer.root = Some(entry)
            } else {
                layer.extra.add(Progress {
                    bytes: entry.bytes,
                    apparent: entry.apparent,
                    files: entry.files,
                    dirs: entry.dirs,
                    errors: entry.errors,
                    untracked: u64::from(entry.approximate),
                    skipped: entry.skipped,
                    duplicates: 0,
                    mark: entry.mark,
                });
            }
        }
        let layer = Arc::into_inner(group)?.into_inner().unwrap();
        let mut root = layer.root?;
        root.bytes = root.bytes.saturating_add(layer.extra.bytes);
        root.apparent = root.apparent.saturating_add(layer.extra.apparent);
        root.files += layer.extra.files;
        root.dirs += layer.extra.dirs;
        root.errors += layer.extra.errors;
        root.skipped += layer.extra.skipped;
        root.mark = root.mark.wrapping_add(layer.extra.mark);
        root.approximate |= layer.extra.untracked != 0;
        Some(root)
    }
}
