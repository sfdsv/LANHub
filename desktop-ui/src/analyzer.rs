//! Local disk workspace. The render path only reads in-memory snapshots.
//! File enumeration, volume queries and cleanup run on dedicated workers.
use super::*;
#[cfg(any(windows, test))]
mod volumes;
use crate::usage::{CacheKind, Entry, Progress, Summary, Volume};
use crate::usage_cache::{self, Estimates};
use gpui::{PathPromptOptions, relative};
use std::{
    collections::{HashSet, VecDeque},
    env, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    thread,
};

const PAGE: usize = 20;
const HISTORY: usize = 6;
const REUSE_FOR: Duration = Duration::from_secs(300);
const NAVIGATION_DELAY: Duration = Duration::from_millis(160);
const WARNING: u32 = 0xa64623;
const TABS: [&str; 3] = ["目录占用", "大文件", "缓存与构建"];

#[derive(Default)]
struct ResultView {
    tab: usize,
    page: usize,
    reverse: bool,
    tabs: navigation::Trail<(usize, usize, bool)>,
}

impl ResultView {
    fn select_tab(&mut self, tab: usize) {
        if tab != self.tab {
            self.tabs.visit((self.tab, self.page, self.reverse));
            (self.tab, self.page, self.reverse) = (tab, 0, false);
        }
    }

    fn navigate_tab(&mut self, direction: gpui::NavigationDirection) -> bool {
        let Some(next) = self
            .tabs
            .step((self.tab, self.page, self.reverse), direction)
        else {
            return false;
        };
        (self.tab, self.page, self.reverse) = next;
        true
    }
}

struct Snapshot {
    data: Summary,
    view: ResultView,
    elapsed: Duration,
    complete: bool,
    paused: bool,
    finished: HashSet<PathBuf>,
    estimates: Estimates,
    created: Instant,
    restored: bool,
    dirty: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Preview,
    Auto,
    All,
    Single,
    Cleanup,
}

struct Job {
    path: PathBuf,
    mode: Mode,
    progress: Progress,
    elapsed: Duration,
    cancel: Arc<AtomicBool>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Relaxed);
    }
}

enum Update {
    Progress(Progress, Duration, Vec<Entry>),
    End(io::Result<Summary>, Duration, Estimates),
    Cleaned(String),
}

#[derive(Default)]
pub(super) struct Analyzer {
    pub(super) scroll: gpui::ScrollHandle,
    #[cfg(any(windows, test))]
    drives: Vec<lanhub_ntfs::Drive>,
    #[cfg(any(windows, test))]
    fast: Option<volumes::FastScan>,
    location: PathBuf,
    attempted: PathBuf,
    capacity: Option<Volume>,
    query: u64,
    checking: bool,
    picking: bool,
    job: Option<Job>,
    snapshot: Option<Snapshot>,
    history: VecDeque<Snapshot>,
    forward: VecDeque<PathBuf>,
    recent: VecDeque<Snapshot>,
    selected: Vec<Entry>,
    message: String,
    search: Option<Entity<input::TextInput>>,
    name_filter: String,
}

fn cache_label(kind: CacheKind) -> &'static str {
    match kind {
        CacheKind::Bytecode => "Python 字节码",
        CacheKind::Thumbnails => "缩略图缓存",
        CacheKind::Shaders => "图形着色器缓存",
        CacheKind::Pip => "pip 下载缓存",
        CacheKind::CargoRegistry => "Cargo 下载缓存",
        CacheKind::CargoBuild => "Rust 构建产物（仅可回收）",
        CacheKind::None => "",
    }
}

// Search only the bounded, in-memory directory listing. Preserve its current sort order.
fn matching_indices(rows: &[Entry], query: &str) -> Vec<usize> {
    let query = query.to_lowercase();
    rows.iter()
        .enumerate()
        .filter_map(|(i, e)| {
            e.path
                .file_name()?
                .to_string_lossy()
                .to_lowercase()
                .contains(&query)
                .then_some(i)
        })
        .collect()
}

fn home() -> PathBuf {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_default()
}

#[cfg(not(windows))]
fn disk_root() -> PathBuf {
    home()
        .ancestors()
        .last()
        .unwrap_or(Path::new("/"))
        .to_owned()
}

fn amount(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64;
    for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
        size /= 1024.;
        if size < 1024. {
            return format!("{size:.1} {unit}");
        }
    }
    format!("{bytes} B")
}

fn readable(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_control() { '�' } else { c })
        .collect()
}

fn compact(path: &Path, limit: usize) -> String {
    let full = readable(path);
    let count = full.chars().count();
    if count <= limit {
        return full;
    }
    let keep = (limit - 1) / 3;
    format!(
        "{}…{}",
        full.chars().take(keep).collect::<String>(),
        full.chars()
            .skip(count + keep + 1 - limit)
            .collect::<String>()
    )
}

fn bar(part: u64, total: u64, color: u32, height: f32) -> Div {
    let ratio = (part as f64 / total.max(1) as f64).clamp(0., 1.) as f32;
    div()
        .w_full()
        .h(px(height))
        .rounded_full()
        .bg(rgb(0xe6eef0))
        .child(
            div()
                .h_full()
                .w(relative(ratio))
                .rounded_full()
                .bg(rgb(color)),
        )
}

fn limit_priority() {
    #[cfg(target_os = "linux")]
    {
        unsafe extern "C" {
            fn nice(inc: i32) -> i32;
        }
        // SAFETY: Linux niceness is per thread. Never change the GUI thread.
        unsafe {
            nice(8);
        }
        #[cfg(target_arch = "x86_64")]
        {
            unsafe extern "C" {
                fn syscall(number: i64, ...) -> i64;
            }
            // SAFETY: ioprio_set(IOPRIO_WHO_PROCESS, current, class BE/7).
            // No pointers are passed. Failure leaves the default scheduler.
            unsafe {
                syscall(251, 1i32, 0i32, (2i32 << 13) | 7);
            }
        }
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> *mut std::ffi::c_void;
            fn SetThreadPriority(thread: *mut std::ffi::c_void, priority: i32) -> i32;
        }
        // SAFETY: THREAD_MODE_BACKGROUND_BEGIN applies only to this owned
        // worker, which exits after one operation.
        unsafe {
            SetThreadPriority(GetCurrentThread(), 0x00010000);
        }
    }
}

impl Snapshot {
    fn new(data: Summary, elapsed: Duration, complete: bool, estimates: Estimates) -> Self {
        // The shallow pass already measured every file when there are no subdirectories.
        let complete = complete || data.progress.dirs == 0;
        let mut result = Self {
            data,
            view: ResultView::default(),
            elapsed,
            complete,
            paused: false,
            estimates,
            finished: HashSet::new(),
            created: Instant::now(),
            restored: false,
            dirty: false,
        };
        if !complete {
            result.sort_preview();
        }
        result
    }

    fn ready(&self, e: &Entry) -> bool {
        self.complete || !e.is_dir || self.finished.contains(&e.path) || self.view.tab == 2
    }
    fn needs_preview(&self) -> bool {
        !self.paused && (self.dirty || self.created.elapsed() >= REUSE_FOR)
    }

    fn may_clean(&self) -> bool {
        !self.dirty && self.data.progress.untracked == 0
    }

    fn sort_preview(&mut self) {
        let measured = &self.finished;
        let estimates = &self.estimates;
        let key = |e: &Entry| {
            let size = if !e.is_dir || measured.contains(&e.path) {
                Some(e.bytes)
            } else {
                estimates.get(&e.path).map(|e| e.bytes)
            };
            std::cmp::Reverse((e.is_dir, size))
        };
        self.data
            .children
            .sort_unstable_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.path.cmp(&b.path)));
    }

    fn merge(&mut self, rows: Vec<Entry>) {
        if rows.is_empty() {
            return;
        }
        // Cancellation can deliver a final partial batch without its counters.
        if rows.iter().any(|e| e.approximate) {
            self.data.progress.untracked = self.data.progress.untracked.max(1);
        }
        let mut changed: HashMap<_, _> = rows.into_iter().map(|e| (e.path.clone(), e)).collect();
        for e in &mut self.data.children {
            if let Some(updated) = changed.remove(&e.path) {
                self.estimates.remove(&e.path);
                self.finished.insert(e.path.clone());
                *e = updated;
            }
        }
    }

    fn measure_one(&mut self, summary: &Summary) {
        self.data.progress.untracked = self.data.progress.untracked.max(summary.progress.untracked);
        if let Some(e) = self
            .data
            .children
            .iter_mut()
            .find(|e| e.path == summary.root)
        {
            let p = summary.progress;
            self.estimates.remove(&e.path);
            self.finished.insert(e.path.clone());
            e.bytes = p.bytes;
            e.apparent = p.apparent;
            e.files = p.files;
            e.dirs = p.dirs.saturating_add(1);
            e.errors = p.errors;
            e.approximate = p.untracked > 0;
        }
        for (existing, more) in [
            (&mut self.data.largest, &summary.largest),
            (&mut self.data.caches, &summary.caches),
        ] {
            existing.retain(|e| !e.path.starts_with(&summary.root));
            existing.extend(more.iter().cloned());
            existing.sort_unstable_by(|a, b| b.cmp(a));
            existing.truncate(100);
        }
        if !self.complete {
            self.sort_preview();
        }
    }

    fn rows(&self) -> &[Entry] {
        match self.view.tab {
            1 => &self.data.largest,
            2 => &self.data.caches,
            _ => &self.data.children,
        }
    }
    fn page_count(&self) -> usize {
        self.rows().len().div_ceil(PAGE).max(1)
    }
}

impl Analyzer {
    pub(super) fn cleaning(&self) -> bool {
        self.job
            .as_ref()
            .is_some_and(|job| job.mode == Mode::Cleanup)
    }
    fn keep_recent(&mut self, result: Snapshot) {
        self.recent.retain(|v| v.data.root != result.data.root);
        if result.dirty {
            return;
        }
        if self.recent.len() >= HISTORY {
            self.recent.pop_front();
        }
        self.recent.push_back(result);
    }

    // Hard links can span siblings, so updating one row cannot repair a full
    // ancestor total. Recompute it only when the user navigates back to it.
    fn invalidate(&mut self, path: &Path) {
        let related =
            |s: &Snapshot| path.starts_with(&s.data.root) || s.data.root.starts_with(path);
        self.recent.retain(|s| !related(s));
        for s in &mut self.history {
            if related(s) {
                s.dirty = true;
            }
        }
    }

    fn display(&mut self, next: Snapshot) {
        if self.location != next.data.root {
            self.scroll.set_offset(Default::default());
        }
        self.location = next.data.root.clone();
        self.capacity = Some(next.data.volume);
        self.selected.clear();
        self.snapshot = Some(next);
    }

    // Forward locations reuse the bounded recent cache rather than keeping
    // a second set of heavy snapshots. Expired entries go through preview.
    fn leave_for_parent(&mut self, current: Snapshot) {
        if self.forward.len() >= HISTORY {
            self.forward.pop_front();
        }
        self.forward.push_back(current.data.root.clone());
        self.keep_recent(current);
    }

    fn remember(&mut self, mut next: Snapshot) {
        if let Some(mut current) = self.snapshot.take() {
            if current.data.root != next.data.root {
                current.view.tabs.clear_forward();
                // An explicit starting folder or a path deeper than HISTORY
                // may have no cached parent. Don't make Back bounce between
                // that parent and its child on successive presses.
                if self.history.is_empty()
                    && current.data.root.parent() == Some(next.data.root.as_path())
                {
                    self.leave_for_parent(current);
                } else {
                    if self.forward.back() == Some(&next.data.root) {
                        self.forward.pop_back();
                    } else {
                        self.forward.clear();
                    }
                    if self.history.len() >= HISTORY {
                        self.history.pop_front();
                    }
                    self.history.push_back(current);
                }
            } else if next.complete {
                next.view = current.view;
                next.view.page = next.view.page.min(next.page_count() - 1);
            }
        }
        self.display(next);
    }

    fn cancel_scan(&mut self) {
        self.query += 1;
        self.job = None;
        self.checking = false;
        self.selected.clear();
        self.message.clear();
    }

    // Only directory navigation may start an automatic scan. In particular, a
    // repaint or a return to the sidebar tab must never undo an explicit stop.
    fn auto_target(&self) -> Option<PathBuf> {
        let result = self.snapshot.as_ref()?;
        (!result.complete && !result.paused && !result.dirty && self.job.is_none() && !self.picking)
            .then(|| result.data.root.clone())
    }

    fn stop(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.store(true, Relaxed);
            if matches!(job.mode, Mode::Auto | Mode::All)
                && let Some(result) = &mut self.snapshot
            {
                result.paused = true;
            }
        }
    }

    fn back(&mut self) {
        if self
            .job
            .as_ref()
            .is_some_and(|job| job.mode == Mode::Cleanup)
        {
            return;
        }
        if let Some(mut previous) = self.history.pop_back() {
            self.cancel_scan();
            if let Some(current) = self.snapshot.take() {
                if !previous.complete
                    && !previous.dirty
                    && !current.dirty
                    && current.complete
                    && current.data.root.parent() == Some(&previous.data.root)
                {
                    previous.measure_one(&current.data);
                }
                self.leave_for_parent(current);
            }
            previous.restored = true;
            self.display(previous);
        }
    }

    fn change_view(&mut self, apply: impl FnOnce(&mut ResultView)) {
        if let Some(result) = self.snapshot.as_mut() {
            apply(&mut result.view);
        }
    }
    fn select(&mut self, item: Entry) -> Result<(), &'static str> {
        if let Some(id) = self.selected.iter().position(|v| v.path == item.path) {
            self.selected.remove(id);
        } else if self
            .selected
            .iter()
            .any(|v| v.path.starts_with(&item.path) || item.path.starts_with(&v.path))
        {
            return Err("该项目与已选目录重叠，请只选择其中一项。");
        } else if self.selected.len() >= 20 {
            return Err("请分批确认，每批最多选择 20 项。");
        } else {
            self.selected.push(item);
        }
        Ok(())
    }
}

impl Hub {
    fn reset_disk_filter(&mut self, cx: &mut Context<Self>) {
        let field = cx.new(|cx| input::TextInput::new(String::new(), cx));
        cx.observe(&field, |h, field, cx| {
            let state = &mut h.analyzer;
            if state.search.as_ref() != Some(&field) {
                return;
            }
            let query = field.read(cx).value();
            if query != state.name_filter {
                state.name_filter = query;
                state.change_view(|view| view.page = 0);
                state.selected.clear();
                cx.notify();
            }
        })
        .detach();
        self.analyzer.search = Some(field);
        self.analyzer.name_filter.clear();
    }

    fn analyzer_back(&mut self, cx: &mut Context<Self>) {
        self.analyzer.back();
        self.reset_disk_filter(cx);
        if let Some(previous) = &self.analyzer.snapshot
            && previous.needs_preview()
        {
            self.preview(previous.data.root.clone(), false, cx);
        } else {
            self.analyze_visible_directory(cx);
        }
    }

    fn analyzer_locations(&mut self, _cx: &mut Context<Self>) {
        let state = &mut self.analyzer;
        state.cancel_scan();
        if let Some(snapshot) = state.snapshot.take() {
            state.keep_recent(snapshot);
        }
        state.history.clear();
        state.forward.clear();
        state.scroll.set_offset(Default::default());
        #[cfg(any(windows, test))]
        self.refresh_drives(_cx);
    }

    pub(super) fn analyzer_navigation(
        &mut self,
        direction: gpui::NavigationDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        use gpui::NavigationDirection::{Back, Forward};
        let state = &mut self.analyzer;
        if state.picking || state.cleaning() {
            return true;
        }
        #[cfg(any(windows, test))]
        if state.fast.is_some() {
            return self.navigate_fast(direction, cx);
        }
        if state.job.as_ref().is_some_and(|j| j.mode == Mode::Preview) {
            // A directory that has not loaded yet is not a history entry.
            if direction == Back {
                if state.snapshot.is_some() {
                    state.cancel_scan();
                    self.analyze_visible_directory(cx);
                } else {
                    self.analyzer_locations(cx);
                }
                cx.notify();
            }
            return true;
        }
        let Some(result) = &mut state.snapshot else {
            return false;
        };
        if result.view.navigate_tab(direction) {
            state.scroll.set_offset(Default::default());
            return true;
        }
        match direction {
            Back if !state.history.is_empty() => self.analyzer_back(cx),
            #[cfg(not(windows))]
            Back if result.data.root == home() => return false,
            Back => match result.data.root.parent().map(Path::to_owned) {
                Some(parent) => self.preview(parent, true, cx),
                None => self.analyzer_locations(cx),
            },
            Forward => {
                let Some(next) = state.forward.back().cloned() else {
                    return false;
                };
                self.preview(next, true, cx);
            }
        }
        true
    }

    pub(super) fn enter_analyzer(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.analyzer;
        if state.job.is_some() || state.checking {
            return;
        }
        #[cfg(any(windows, test))]
        if state.snapshot.is_none() {
            if state.fast.is_none() {
                self.refresh_drives(cx);
            }
            return;
        }
        if state.location.as_os_str().is_empty() {
            self.preview(home(), false, cx);
            return;
        }
        let path = state.location.clone();
        state.checking = true;
        state.query += 1;
        let query = state.query;
        let (tx, rx) = async_channel::bounded(1);
        let launched = thread::Builder::new()
            .name("lanhub-capacity".into())
            .spawn(move || {
                let _ = tx.try_send(usage::volume(&path));
            });
        if launched.is_err() {
            state.checking = false;
            state.message = "无法读取卷容量，请稍后重试。".into();
            return;
        }
        cx.spawn(async move |this, cx| {
            let reply = rx.recv().await;
            let _ = this.update(cx, |h, cx| {
                let state = &mut h.analyzer;
                if state.query != query {
                    return;
                }
                state.checking = false;
                state.capacity = reply.ok().and_then(Result::ok);
                if h.page == 4 {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn choose_scan(&mut self, cx: &mut Context<Self>) {
        if self.analyzer.picking
            || self
                .analyzer
                .job
                .as_ref()
                .is_some_and(|j| j.mode == Mode::Cleanup)
        {
            return;
        }
        self.analyzer.picking = true;
        let dialog = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择分析目录".into()),
        });
        cx.spawn(async move |this, cx| {
            let result = dialog.await;
            let _ = this.update(cx, |h, cx| {
                h.analyzer.picking = false;
                match result {
                    Ok(Ok(Some(mut paths))) if paths.len() == 1 => h.scan_path(paths.remove(0), cx),
                    Ok(Ok(_)) => (),
                    _ => h.note = "无法打开本机目录选择器。".into(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn scan_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.branch_navigation();
        self.preview(path, true, cx)
    }

    fn analyze_visible_directory(&mut self, cx: &mut Context<Self>) {
        if let Some(path) = self.analyzer.auto_target() {
            self.start_analysis(path, Mode::Auto, None, cx);
        }
    }

    fn preview(&mut self, path: PathBuf, allow_memory: bool, cx: &mut Context<Self>) {
        let state = &mut self.analyzer;
        if state.picking || state.job.as_ref().is_some_and(|j| j.mode == Mode::Cleanup) {
            return;
        }
        #[cfg(any(windows, test))]
        {
            state.fast = None;
            state.scroll.set_offset(Default::default());
        }
        if state.search.is_none() || state.snapshot.as_ref().is_none_or(|s| s.data.root != path) {
            self.reset_disk_filter(cx);
        }
        let state = &mut self.analyzer;
        if allow_memory
            && let Some(i) = state
                .recent
                .iter()
                .position(|r| r.data.root == path && r.created.elapsed() < REUSE_FOR)
        {
            let mut cached = state.recent.remove(i).unwrap();
            cached.restored = true;
            state.cancel_scan();
            state.remember(cached);
            self.analyze_visible_directory(cx);
            return;
        }
        self.start_analysis(path, Mode::Preview, None, cx);
    }

    fn start_analysis(
        &mut self,
        path: PathBuf,
        mode: Mode,
        clean: Option<(Vec<Entry>, bool)>,
        cx: &mut Context<Self>,
    ) {
        let state = &mut self.analyzer;
        if state.picking
            || state
                .job
                .as_ref()
                .is_some_and(|j| j.mode == Mode::Cleanup || mode != Mode::Preview)
        {
            return;
        }
        if !path.is_absolute() {
            self.note = "请选择本机绝对路径。".into();
            return;
        }
        let owner = state
            .snapshot
            .iter()
            .chain(state.history.iter().rev())
            .find_map(|s| s.data.children.iter().find(|e| e.is_dir && e.path == path))
            .cloned();
        if mode == Mode::Single && owner.is_none() {
            return;
        }
        let token = Arc::new(AtomicBool::new(false));
        let cancel = token.clone();
        let target = path.clone();
        let (tx, rx) = async_channel::bounded(3);
        let worker = thread::Builder::new()
            .name("lanhub-disk".into())
            .spawn(move || {
                limit_priority();
                if mode == Mode::Auto {
                    // Let the user drill through multiple levels without
                    // starting a recursive walk at every intermediate level.
                    thread::sleep(NAVIGATION_DELAY);
                }
                let start = Instant::now();
                let event = if let Some((entries, permanent)) = clean {
                    let message = cleanup::run(&home(), &entries, permanent, &cancel);
                    usage_cache::clear();
                    Update::Cleaned(message)
                } else if mode == Mode::Preview {
                    let data = usage::shallow_cancel(&target, &cancel);
                    let hints = data.as_ref().map(usage_cache::load).unwrap_or_default();
                    Update::End(data, start.elapsed(), hints)
                } else {
                    // Coalesce completed children with the engine's throttled progress
                    // signal. Only the visible layer is retained while scanning.
                    let pending = std::cell::RefCell::new(Vec::new());
                    let mut report = |p| {
                        let batch = std::mem::take(&mut *pending.borrow_mut());
                        if let Err(async_channel::TrySendError::Full(Update::Progress(
                            _,
                            _,
                            batch,
                        ))) = tx.try_send(Update::Progress(p, start.elapsed(), batch))
                        {
                            *pending.borrow_mut() = batch;
                        }
                    };
                    let data = if mode == Mode::Single {
                        usage::scan(&target, &cancel, &mut report)
                    } else {
                        usage::scan_layered(&target, &cancel, &mut report, |child| {
                            let mut batch = pending.borrow_mut();
                            if batch.len() < 1024 {
                                batch.push(child);
                            }
                        })
                    };
                    if let Ok(summary) = &data
                        && !cancel.load(Relaxed)
                    {
                        usage_cache::store(summary, owner.as_ref());
                    }
                    if data.is_err() && !pending.borrow().is_empty() {
                        let _ = tx.send_blocking(Update::Progress(
                            Progress::default(),
                            start.elapsed(),
                            pending.into_inner(),
                        ));
                    }
                    Update::End(data, start.elapsed(), Estimates::new())
                };
                let _ = tx.send_blocking(event);
            });
        if worker.is_err() {
            self.note = "后台任务未能启动，请稍后重试。".into();
            return;
        }
        if mode != Mode::Cleanup {
            state.selected.clear();
        }
        if matches!(mode, Mode::All | Mode::Single) {
            state.invalidate(&path);
        }
        if mode == Mode::All
            && let Some(result) = state.snapshot.as_mut()
        {
            result.complete = false;
            result.paused = false;
            result.finished.clear();
            result.data.caches.clear();
            result.data.largest.clear();
            result.view.tabs.clear();
            result.view.tab = 0;
            result.view.page = 0;
        }
        state.query += 1;
        let query = state.query;
        state.checking = false;
        if mode != Mode::Auto {
            state.message.clear();
        }
        state.attempted = path.clone();
        state.job = Some(Job {
            path,
            mode,
            progress: Progress::default(),
            elapsed: Duration::ZERO,
            cancel: token,
        });
        cx.spawn(async move |this, cx| {
            loop {
                let event = rx.recv().await;
                let done = !matches!(&event, Ok(Update::Progress(..)));
                let keep = this.update(cx, |h, cx| {
                    let state = &mut h.analyzer;
                    if state.query != query {
                        return false;
                    }
                    if done {
                        state.job = None;
                    }
                    let mut cleaned = None;
                    match event {
                        Ok(Update::Progress(p, elapsed, batch)) => {
                            if let Some(job) = &mut state.job {
                                job.progress = p;
                                job.elapsed = elapsed;
                            }
                            if let Some(result) = state.snapshot.as_mut() {
                                result.data.progress.untracked =
                                    result.data.progress.untracked.max(p.untracked);
                                result.merge(batch);
                            }
                        }
                        Ok(Update::End(Ok(data), elapsed, hints)) => {
                            let snapshot =
                                Snapshot::new(data, elapsed, mode != Mode::Preview, hints);
                            if mode == Mode::Single {
                                if let Some(parent) = &mut state.snapshot {
                                    parent.measure_one(&snapshot.data);
                                }
                                let errors = snapshot.data.progress.errors;
                                if errors > 0 {
                                    state.message = format!(
                                        "所选目录有 {errors} 项读取失败，占用统计可能偏低。"
                                    );
                                }
                                state.keep_recent(snapshot);
                            } else {
                                if mode == Mode::All {
                                    state.recent.clear();
                                }
                                state.remember(snapshot);
                                if mode == Mode::Preview {
                                    h.analyze_visible_directory(cx);
                                }
                            }
                        }
                        Ok(Update::End(Err(e), _, _)) => {
                            state.message = if e.kind() == io::ErrorKind::Interrupted {
                                "扫描已取消，已完成的目录仍可查看。".into()
                            } else {
                                format!("读取 {} 失败，{e}", compact(&state.attempted, 42))
                            };
                        }
                        Ok(Update::Cleaned(message)) => {
                            state.snapshot = None;
                            state.history.clear();
                            state.forward.clear();
                            state.recent.clear();
                            state.selected.clear();
                            state.capacity = None;
                            cleaned = Some((state.location.clone(), message));
                        }
                        Err(_) => state.message = "后台任务意外结束，请重新扫描。".into(),
                    }
                    if let Some((path, message)) = cleaned {
                        h.preview(path, false, cx);
                        h.analyzer.message = message;
                    }
                    if h.page == 4 {
                        cx.notify();
                    }
                    true
                });
                if done || !matches!(keep, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn confirm_cleanup(&mut self, permanent: bool, cx: &mut Context<Self>) {
        let selected = &self.analyzer.selected;
        if selected.is_empty()
            || self.analyzer.job.is_some()
            || !self
                .analyzer
                .snapshot
                .as_ref()
                .is_some_and(Snapshot::may_clean)
            || permanent && !selected.iter().all(cleanup::can_purge)
        {
            return;
        }
        let title = if permanent {
            "永久清理缓存"
        } else {
            "移入系统回收站"
        };
        let impact = if permanent {
            "将永久移除下列缓存和构建产物，无法从回收站恢复。再次使用时可能需要重新下载或构建。"
        } else {
            "移入回收站后文件可恢复。手动清空回收站前不会释放磁盘空间。"
        };
        let mut message = format!(
            "{impact}\n\n共 {} 项，统计占用 {}。\n",
            selected.len(),
            amount(
                selected
                    .iter()
                    .fold(0u64, |sum, item| sum.saturating_add(item.bytes))
            )
        );
        for item in selected {
            message.push_str(&format!(
                "\n{}    {}\n",
                amount(item.bytes),
                readable(&item.path)
            ));
        }
        let path = self.analyzer.location.clone();
        let selected = selected.clone();
        self.confirm(title, message, cx, move |h, cx| {
            h.start_analysis(path, Mode::Cleanup, Some((selected, permanent)), cx)
        });
    }
}

fn progress_line(progress: Progress, elapsed: Duration) -> String {
    format!(
        "{} 个文件   ·   {} 个目录   ·   {:.1} 秒   ·   跳过 {}   ·   错误 {}",
        progress.files,
        progress.dirs,
        elapsed.as_secs_f64(),
        progress.skipped,
        progress.errors
    )
}

impl Hub {
    #[cfg(not(any(windows, test)))]
    fn space_card(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.analyzer;
        let mut header = row()
            .gap(px(9.))
            .child(icon("disk", 20., TEAL))
            .child(strong("本机磁盘", 16.))
            .child(
                text(compact(&state.location, 48), 13., QUIET)
                    .min_w_0()
                    .flex_1()
                    .truncate(),
            );
        if state.job.is_none() {
            header = header.child(
                action("capacity-refresh", cx, |h, _, cx| h.enter_analyzer(cx))
                    .size(px(30.))
                    .child(icon("refresh", 17., TEAL)),
            );
        }
        let mut panel = surface().gap(px(10.)).child(header);
        if let Some(volume) = state.capacity.filter(|v| v.total > 0) {
            let used = volume.total.saturating_sub(volume.available);
            let percent = 100. * used as f64 / volume.total as f64;
            let tint = if percent >= 90. { WARNING } else { TEAL };
            panel = panel
                .child(
                    row()
                        .gap(px(6.))
                        .child(
                            text(disks::size_label(volume.available), 24., tint)
                                .font_weight(FontWeight::BOLD),
                        )
                        .child(text("可用", 14., QUIET))
                        .child(spacer())
                        .child(text(
                            format!(
                                "总计 {}   ·   已用 {percent:.1}%",
                                disks::size_label(volume.total)
                            ),
                            13.,
                            QUIET,
                        )),
                )
                .child(bar(used, volume.total, tint, 8.));
        } else {
            panel = panel.child(text(
                if state.checking {
                    "正在读取可用空间…"
                } else {
                    "容量不可用，可选择其他本机目录。"
                },
                14.,
                QUIET,
            ));
        }
        panel
    }

    fn location_choices(&self, cx: &mut Context<Self>) -> Div {
        let user = home();
        let cache = if cfg!(windows) {
            user.join("AppData/Local")
        } else {
            user.join(".cache")
        };
        let choices = [
            ("inbox", "我的主目录", user.clone()),
            ("folder", "下载目录", user.join("Downloads")),
            (
                "settings",
                if cfg!(windows) {
                    "本地应用数据"
                } else {
                    "应用缓存"
                },
                cache,
            ),
            #[cfg(not(windows))]
            ("disk", "磁盘根目录", disk_root()),
        ];
        let mut card = surface().gap(px(5.)).child(
            row()
                .mb(px(6.))
                .child(strong("选择扫描位置", 17.))
                .child(spacer())
                .child(primary(
                    "pick-scan",
                    if self.analyzer.picking {
                        "选择中…"
                    } else {
                        "选择其他目录…"
                    },
                    cx,
                    |h, _, cx| h.choose_scan(cx),
                )),
        );
        for (i, (symbol, label, path)) in choices.into_iter().enumerate() {
            let display = readable(&path);
            card = card.child(
                action(("scan-start", i), cx, move |h, _, cx| {
                    h.scan_path(path.clone(), cx)
                })
                .h(px(47.))
                .px(px(10.))
                .justify_start()
                .child(icon(symbol, 18., TEAL))
                .child(text(label, 15., INK).w(px(108.)))
                .child(text(display, 13., QUIET).min_w_0().flex_1().truncate())
                .child(text("扫描  ›", 14., TEAL)),
            );
        }
        card.child(
            text(
                "仅扫描本机，跳过挂载点和符号链接。扫描不会修改文件。",
                13.,
                QUIET,
            )
            .mt(px(8.)),
        )
    }

    fn analysis_job(&self, job: &Job, cx: &mut Context<Self>) -> Div {
        let stopping = job.cancel.load(Relaxed);
        let title = if stopping {
            "正在取消…"
        } else if job.mode == Mode::Cleanup {
            "正在核验并清理所选项目"
        } else {
            "正在读取当前目录…"
        };
        let mut card = surface().gap(px(12.)).child(
            row()
                .gap(px(10.))
                .child(icon("refresh", 19., TEAL))
                .child(strong(title, 17.))
                .child(spacer())
                .when(!stopping, |v| {
                    v.child(button("scan-stop", "取消", cx, |h, _, _| {
                        h.analyzer.stop()
                    }))
                }),
        );
        if job.mode == Mode::Cleanup {
            card = card.child(text(
                format!(
                    "已选择 {} 项。取消会停止后续项目，正在执行的系统操作会继续。",
                    self.analyzer.selected.len()
                ),
                14.,
                QUIET,
            ));
        } else {
            card = card.child(text(compact(&job.path, 65), 14., QUIET).truncate());
        }
        card.child(text("可切换到其他页面，后台任务会继续。", 13., TEAL))
    }

    fn overview(&self, result: &Snapshot, cx: &mut Context<Self>) -> Div {
        let progress = result.data.progress;
        let path = result.data.root.clone();
        let refresh = path.clone();
        let measure = path.clone();
        let state = &self.analyzer;
        let parent = path.parent().map(Path::to_owned);
        let back_is_parent = state
            .history
            .back()
            .is_some_and(|s| parent.as_ref() == Some(&s.data.root));
        let header = row()
            .gap(px(7.))
            .when(!state.history.is_empty() && !back_is_parent, |r| {
                r.child(button("result-back", "‹  返回", cx, |h, _, cx| {
                    h.analyzer_back(cx)
                }))
            })
            .when_some(parent, |r, parent| {
                r.child(button("result-parent", "上一级", cx, move |h, _, cx| {
                    if back_is_parent {
                        h.analyzer_back(cx);
                    } else {
                        h.scan_path(parent.clone(), cx);
                    }
                }))
            })
            .child(icon("inbox", 18., TEAL))
            .child(
                text(compact(&path, 50), 14., INK)
                    .font_weight(FontWeight::MEDIUM)
                    .min_w_0()
                    .flex_1()
                    .truncate(),
            )
            .child(
                action("reveal-scan", cx, move |_, _, cx| cx.reveal_path(&path))
                    .px(px(6.))
                    .py(px(4.))
                    .child(text("定位", 13., TEAL)),
            )
            .child(button(
                "scan-welcome",
                if cfg!(windows) {
                    "磁盘列表"
                } else {
                    "更换位置"
                },
                cx,
                |h, _, cx| h.analyzer_locations(cx),
            ));
        let mut meta = row().gap(px(8.)).flex_wrap();
        let label = if let Some(job) = &state.job {
            let stopping = job.cancel.load(Relaxed);
            let title = if stopping {
                "正在取消…".to_string()
            } else if job.mode == Mode::Single {
                format!("统计 {}", compact(&job.path, 28))
            } else {
                "正在分析当前目录…".into()
            };
            meta = meta
                .child(text(title, 14., TEAL).min_w_0().flex_1().truncate())
                .child(strong(amount(job.progress.bytes), 15.))
                .when(!stopping, |r| {
                    r.child(button("scan-stop", "取消", cx, |h, _, _| {
                        h.analyzer.stop()
                    }))
                });
            progress_line(job.progress, job.elapsed)
        } else {
            let label = if result.complete {
                meta = meta.child(strong(amount(progress.bytes), 18.)).child(text(
                    format!("占用  ·  文件大小 {}", amount(progress.apparent)),
                    13.,
                    QUIET,
                ));
                progress_line(progress, result.elapsed)
            } else {
                let count = result.data.children.iter().filter(|e| e.is_dir).count();
                meta = meta.child(strong(
                    format!("已统计 {} / {} 个目录", result.finished.len(), count),
                    15.,
                ));
                let previous = result.estimates.len();
                let status = if previous > 0 {
                    format!("   ·   {previous} 项历史估算，仅供参考")
                } else {
                    "   ·   点击目录进入并自动分析".into()
                };
                format!(
                    "当前层 {} 项   ·   跳过 {}   ·   错误 {}{status}",
                    result.data.children.len() as u64 + result.data.omitted,
                    progress.skipped,
                    progress.errors
                )
            };
            meta = meta.child(spacer()).child(button(
                "scan-restart",
                "刷新分析",
                cx,
                move |h, _, cx| {
                    h.analyzer.invalidate(&refresh);
                    if let Some(current) = &mut h.analyzer.snapshot {
                        current.dirty = true;
                    }
                    h.preview(refresh.clone(), false, cx)
                },
            ));
            if !result.complete {
                meta = meta.child(primary("scan-all", "统计全部", cx, move |h, _, cx| {
                    h.start_analysis(measure.clone(), Mode::All, None, cx)
                }));
            }
            label
        };
        surface()
            .py(px(12.))
            .gap(px(7.))
            .child(header)
            .child(meta)
            .when(result.dirty, |v| {
                v.child(text(
                    "子目录已更新，当前快照已过期。请刷新分析后再清理。",
                    13.,
                    WARNING,
                ))
            })
            .when(progress.untracked > 0, |v| {
                v.child(text(
                "部分统计 · 硬链接未能全部去重，显示值可能偏高。请进入较小目录重新统计后再清理。",
                13., WARNING,
            ))
            })
            .child(
                row()
                    .gap(px(9.))
                    .child(text(label, 13., QUIET).truncate().min_w_0().flex_1())
                    .when(result.restored && state.job.is_none(), |v| {
                        v.child(text("内存快照", 13., TEAL).flex_shrink_0())
                    }),
            )
            .when_some(state.capacity.filter(|v| v.total > 0), |v, c| {
                let tint = if c.available < c.total / 10 {
                    WARNING
                } else {
                    TEAL
                };
                v.child(
                    row()
                        .gap(px(12.))
                        .child(text(
                            format!(
                                "本卷可用 {} / {}",
                                disks::size_label(c.available),
                                disks::size_label(c.total)
                            ),
                            13.,
                            tint,
                        ))
                        .child(div().flex_1().child(bar(
                            c.total.saturating_sub(c.available),
                            c.total,
                            tint,
                            5.,
                        ))),
                )
            })
    }

    fn selection_bar(&self, cx: &mut Context<Self>, id: usize) -> Div {
        let entries = &self.analyzer.selected;
        let bytes = entries.iter().fold(0u64, |b, e| b.saturating_add(e.bytes));
        let only_caches = entries.iter().all(cleanup::can_purge);
        row()
            .flex_wrap()
            .gap(px(6.))
            .px(px(8.))
            .py(px(6.))
            .bg(rgb(0xeff8f6))
            .rounded(px(9.))
            .child(text(
                format!("已选 {} 项 · {}", entries.len(), amount(bytes)),
                13.,
                INK,
            ))
            .child(spacer())
            .child(
                action(("unselect", id), cx, |h, _, _| h.analyzer.selected.clear())
                    .p(px(7.))
                    .child(text("取消选择", 13., TEAL)),
            )
            .child(button(("trash", id), "移入回收站", cx, |h, _, cx| {
                h.confirm_cleanup(false, cx)
            }))
            .when(only_caches, |v| {
                v.child(
                    action(("purge", id), cx, |h, _, cx| h.confirm_cleanup(true, cx))
                        .px(px(10.))
                        .h(px(34.))
                        .bg(rgb(0xffede3))
                        .hover(|s| s.bg(rgb(0xffdecb)))
                        .child(text("永久清理缓存", 14., WARNING)),
                )
            })
    }

    fn usage_row(
        &self,
        entry: &Entry,
        idx: usize,
        result: &Snapshot,
        home: &Path,
        cx: &mut Context<Self>,
    ) -> Div {
        let selected = self.analyzer.selected.iter().any(|e| e.path == entry.path);
        let computed = result.ready(entry);
        let hint = result.estimates.get(&entry.path).filter(|_| !computed);
        let scanning = self
            .analyzer
            .job
            .as_ref()
            .is_some_and(|job| job.path == entry.path);
        let selectable = computed
            && result.may_clean()
            && !entry.approximate
            && entry.errors == 0
            && self.analyzer.job.is_none()
            && entry.path.starts_with(home)
            && entry.path != home
            && (!entry.is_dir || entry.kind != CacheKind::None);
        let check = row()
            .size(px(25.))
            .justify_center()
            .flex_shrink_0()
            .when(selectable, |v| {
                let item = entry.clone();
                v.child(
                    action(("select-disk", idx), cx, move |h, _, _| {
                        if let Err(e) = h.analyzer.select(item.clone()) {
                            h.note = e.into();
                        }
                    })
                    .size(px(25.))
                    .child(
                        row()
                            .size(px(17.))
                            .rounded(px(4.))
                            .justify_center()
                            .border_1()
                            .border_color(rgb(if selected { TEAL } else { 0x9babb2 }))
                            .bg(rgb(if selected { TEAL } else { WHITE }))
                            .when(selected, |v| v.child(text("✓", 13., WHITE))),
                    ),
                )
            });
        let name = entry
            .path
            .file_name()
            .map(|n| readable(Path::new(n)))
            .unwrap_or_default();
        let detail = if scanning {
            "正在统计本目录…".to_owned()
        } else if !computed {
            hint.map(|h| h.label())
                .unwrap_or_else(|| "待统计   ·   点击进入并自动分析".to_owned())
        } else if entry.errors > 0 {
            format!("部分统计   ·   {} 项读取失败", entry.errors)
        } else if entry.kind != CacheKind::None {
            format!(
                "{}   ·   {}",
                cache_label(entry.kind),
                compact(&entry.path, 54)
            )
        } else if entry.is_dir {
            format!(
                "{} 个文件   ·   {} 个子目录",
                entry.files,
                entry.dirs.saturating_sub(1)
            )
        } else {
            compact(&entry.path, 62)
        };
        let title = column()
            .min_w_0()
            .flex_1()
            .gap(px(2.))
            .child(
                text(name, 14., INK)
                    .font_weight(FontWeight::MEDIUM)
                    .truncate(),
            )
            .child(text(detail, 12., QUIET).truncate());
        let entry_dir = entry.is_dir;
        let target = entry.path.clone();
        let reveal = entry.path.clone();
        let icon_name = if entry.is_dir { "inbox" } else { "clipboard" };
        let total = result.data.progress.bytes;
        let percent = entry.bytes as f64 * 100. / total.max(1) as f64;
        let amount_text = if computed {
            amount(entry.bytes)
        } else if let Some(h) = hint {
            format!("约 {}", amount(h.bytes))
        } else if scanning {
            "统计中…".to_owned()
        } else {
            "—".to_owned()
        };
        let scan_target = entry.path.clone();
        row()
            .gap(px(6.))
            .h(px(60.))
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(BORDER))
            .when(selected, |v| v.bg(rgb(0xf1faf8)))
            .child(check)
            .child(
                action(("inspect-entry", idx), cx, move |h, _, cx| {
                    if entry_dir {
                        h.scan_path(target.clone(), cx)
                    } else {
                        cx.reveal_path(&target)
                    }
                })
                .flex_1()
                .min_w_0()
                .px(px(4.))
                .h(px(50.))
                .justify_start()
                .child(icon(
                    icon_name,
                    18.,
                    if entry.is_dir { TEAL } else { QUIET },
                ))
                .child(title)
                .when(entry.is_dir, |v| v.child(text("›", 20., TEAL))),
            )
            .child(
                column()
                    .w(px(104.))
                    .flex_shrink_0()
                    .gap(px(4.))
                    .child(row().justify_end().child(text(
                        amount_text,
                        14.,
                        if computed { INK } else { QUIET },
                    )))
                    .when(result.complete, |v| {
                        v.child(bar(entry.bytes, total, TEAL, 4.))
                    }),
            )
            .when(result.complete, |v| {
                v.child(
                    text(
                        if percent < 0.1 && entry.bytes > 0 {
                            "<0.1%".into()
                        } else {
                            format!("{percent:.1}%")
                        },
                        12.,
                        QUIET,
                    )
                    .text_right()
                    .w(px(51.))
                    .flex_shrink_0(),
                )
            })
            .when(!result.complete, |v| {
                v.child(row().w(px(65.)).flex_shrink_0().justify_center().when(
                    entry_dir && result.view.tab == 0 && self.analyzer.job.is_none(),
                    |v| {
                        v.child(
                            button(
                                ("scan-child", idx),
                                if computed { "重算" } else { "统计" },
                                cx,
                                move |h, _, cx| {
                                    h.start_analysis(scan_target.clone(), Mode::Single, None, cx)
                                },
                            )
                            .px(px(8.))
                            .h(px(29.)),
                        )
                    },
                ))
            })
            .child(
                action(("locate", idx), cx, move |_, _, cx| cx.reveal_path(&reveal))
                    .px(px(7.))
                    .h(px(30.))
                    .child(text("定位", 13., TEAL)),
            )
    }
}

impl Hub {
    fn breakdown(&self, result: &Snapshot, cx: &mut Context<Self>) -> Div {
        let rows = result.rows();
        let query = self.analyzer.name_filter.trim();
        let filtered =
            (result.view.tab == 0 && !query.is_empty()).then(|| matching_indices(rows, query));
        let count = filtered.as_ref().map_or(rows.len(), Vec::len);
        let pages = count.div_ceil(PAGE).max(1);
        let page = result.view.page.min(pages - 1);
        let start = page * PAGE;
        let limit = (start + PAGE).min(count);
        let reverse = result.view.reverse;
        let mut tabs = row().gap(px(5.)).flex_wrap();
        for (index, title) in TABS.into_iter().enumerate() {
            let selected = result.view.tab == index;
            tabs = tabs.child(
                action(("usage-tab", index), cx, move |h, _, _| {
                    if !selected {
                        h.branch_navigation();
                        h.analyzer.forward.clear();
                        h.analyzer.change_view(|view| view.select_tab(index));
                    }
                })
                .px(px(11.))
                .h(px(33.))
                .when(selected, |v| v.bg(rgb(TEAL)).hover(|v| v.bg(rgb(TEAL))))
                .child(text(title, 14., if selected { WHITE } else { INK })),
            );
        }
        if result.view.tab == 0
            && let Some(field) = &self.analyzer.search
        {
            tabs = tabs
                .child(spacer())
                .child(text("筛选本层", 13., QUIET))
                .child(div().w(px(155.)).min_w_0().child(field.clone()))
                .when(filtered.is_some(), |v| {
                    v.child(
                        action("disk-filter-clear", cx, |h, _, cx| {
                            h.reset_disk_filter(cx);
                            h.analyzer.change_view(|v| v.page = 0);
                            h.analyzer.selected.clear();
                        })
                        .p(px(5.))
                        .child(text("清空", 13., TEAL)),
                    )
                });
        } else {
            tabs = tabs.child(spacer());
        }
        tabs = tabs.child(
            action("analysis-sort", cx, |h, _, _| {
                h.analyzer.change_view(|view| {
                    view.reverse = !view.reverse;
                    view.page = 0;
                });
            })
            .px(px(9.))
            .h(px(31.))
            .child(text(if reverse { "占用 ↑" } else { "占用 ↓" }, 13., TEAL)),
        );
        let guide = match result.view.tab {
            0 if result.data.omitted > 0 => format!(
                "本层仅筛选已列出的 {} 项，另有 {} 项未显示。分析完成后按占用排名。",
                rows.len(),
                result.data.omitted
            ),
            0 if self.analyzer.job.is_some() => {
                "正在后台统计。点击子目录可直接切换到下一层分析。".into()
            }
            0 if !result.complete => {
                "待统计目录不计为零。完成统计后可查看大文件和可清理缓存。".into()
            }
            0 => "点击子目录自动分析下一层，点击文件定位。可勾选主目录内的文件和缓存。".into(),
            _ if self.analyzer.job.is_some() => "正在分析当前目录，完成后将更新列表。".into(),
            _ if !result.complete => {
                "仅含已统计的项目。点击「统计全部」获取整个目录的结果。".into()
            }
            1 => "列出占用最多的 100 个文件。普通文件只能移入回收站。".into(),
            _ => "Rust 构建目录仅可移入回收站。清理缓存前会再次核验内容。".into(),
        };
        let mut card = surface()
            .gap(px(6.))
            .child(tabs)
            .child(text(guide, 13., QUIET));
        if !self.analyzer.selected.is_empty() {
            card = card.child(self.selection_bar(cx, 0));
        }
        if count == 0 {
            let label = match result.view.tab {
                1 | 2 if !result.complete => "当前层尚未完整统计。",
                0 if filtered.is_some() => "本层已列出的项目中没有匹配的名称。",
                0 => "目录为空，或没有可读取的项目。",
                1 => "没有可列出的文件。",
                _ => "此位置没有识别到可清理的缓存。",
            };
            return card.child(text(label, 14., QUIET).py(px(20.)));
        }
        let home = home();
        let mut items = column();
        for pos in start..limit {
            let pos = if reverse { count - 1 - pos } else { pos };
            let idx = filtered.as_ref().map_or(pos, |indices| indices[pos]);
            items = items.child(self.usage_row(&rows[idx], idx, result, &home, cx));
        }
        card = card.child(items.flex_shrink_0());
        if !self.analyzer.selected.is_empty() && limit - start > 5 {
            card = card.child(self.selection_bar(cx, 1));
        }
        card.child(
            row()
                .mt(px(5.))
                .gap(px(7.))
                .child(text(
                    format!("第 {}–{} 项，共 {} 项", start + 1, limit, count),
                    13.,
                    QUIET,
                ))
                .child(spacer())
                .when(page > 0, |v| {
                    v.child(button("analysis-prev", "上一页", cx, |h, _, _| {
                        h.analyzer
                            .change_view(|view| view.page = view.page.saturating_sub(1))
                    }))
                })
                .when(pages > 1, |v| {
                    v.child(text(format!("{} / {}", page + 1, pages), 13., QUIET))
                })
                .when(page + 1 < pages, |v| {
                    v.child(button("analysis-next", "下一页", cx, |h, _, _| {
                        h.analyzer.change_view(|view| view.page += 1)
                    }))
                }),
        )
    }

    pub(super) fn analyzer_page(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.analyzer;
        #[cfg(any(windows, test))]
        if let Some(scan) = &state.fast {
            return self.fast_page(scan, cx);
        }
        let mut view = list().when(state.snapshot.is_none() && state.job.is_none(), |v| {
            v.child(self.space_card(cx))
        });
        if !state.message.is_empty() {
            let path = state.attempted.clone();
            view = view.child(
                row()
                    .p(px(12.))
                    .bg(rgb(0xe5f4f1))
                    .rounded(px(10.))
                    .gap(px(10.))
                    .child(text(state.message.clone(), 14., INK).flex_1().min_w_0())
                    .when(
                        state.snapshot.is_none() && state.attempted.is_absolute(),
                        |v| {
                            v.child(button(
                                "analysis-repeat",
                                "重新扫描",
                                cx,
                                move |h, _, cx| h.scan_path(path.clone(), cx),
                            ))
                        },
                    )
                    .child(
                        action("analysis-dismiss", cx, |h, _, _| h.analyzer.message.clear())
                            .size(px(26.))
                            .child(text("×", 17., QUIET)),
                    ),
            );
        }
        if let Some(job) = state
            .job
            .as_ref()
            .filter(|job| matches!(job.mode, Mode::Cleanup | Mode::Preview))
        {
            view.child(self.analysis_job(job, cx))
        } else if let Some(result) = &state.snapshot {
            view.child(self.overview(result, cx))
                .child(self.breakdown(result, cx))
        } else {
            view.child(self.location_choices(cx))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_layers(check: impl FnOnce(&Path, &Path, &Path)) {
        use std::fs;
        let mut nonce = [0; 8];
        getrandom::getrandom(&mut nonce).unwrap();
        let root = env::temp_dir().join(format!("lanhub-auto-{:016x}", u64::from_ne_bytes(nonce)));
        let child = root.join("项目");
        let leaf = child.join("结果");
        fs::create_dir(&root).unwrap();
        fs::create_dir_all(&leaf).unwrap();
        fs::write(leaf.join("report"), b"abcdef").unwrap();
        check(&root, &child, &leaf);
        fs::remove_dir_all(root).unwrap();
    }

    fn preview(path: &Path) -> Snapshot {
        Snapshot::new(
            usage::shallow(path).unwrap(),
            Duration::ZERO,
            false,
            Estimates::new(),
        )
    }

    fn active_scan(state: &mut Analyzer) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        state.job = Some(Job {
            path: state.auto_target().unwrap(),
            mode: Mode::Auto,
            progress: Progress::default(),
            elapsed: Duration::ZERO,
            cancel: cancel.clone(),
        });
        cancel
    }

    #[test]
    fn result_tab_navigation_restores_sort_and_page_without_duplicate_visits() {
        use gpui::NavigationDirection::{Back, Forward};
        let mut view = ResultView {
            page: 3,
            reverse: true,
            ..Default::default()
        };
        view.select_tab(1);
        view.select_tab(1);
        assert!(view.navigate_tab(Back));
        assert_eq!((view.tab, view.page, view.reverse), (0, 3, true));
        assert!(!view.navigate_tab(Back));
        assert!(view.navigate_tab(Forward));
        assert_eq!((view.tab, view.page, view.reverse), (1, 0, false));
    }

    #[test]
    fn back_and_forward_keep_the_rest_of_the_route_until_a_new_branch() {
        with_layers(|root, child, leaf| {
            let mut state = Analyzer::default();
            for folder in [root, child, leaf] {
                state.remember(preview(folder));
            }
            state.back();
            state.back();
            assert_eq!(state.location, root);
            assert_eq!(state.forward.back().unwrap(), child);
            state.remember(preview(child));
            assert_eq!(state.forward.back().unwrap(), leaf);
            state.remember(preview(leaf));
            assert!(state.forward.is_empty());
            state.back();
            state.remember(preview(root));
            assert!(state.forward.is_empty());
        });
    }

    #[test]
    fn navigating_up_without_cached_parents_never_bounces_to_the_child() {
        with_layers(|root, child, leaf| {
            let mut state = Analyzer::default();
            for folder in [leaf, child, root] {
                state.remember(preview(folder));
            }
            assert!(state.history.is_empty());
            assert_eq!(state.forward.back().unwrap(), child);
            state.remember(preview(child));
            assert_eq!(state.forward.back().unwrap(), leaf);
            state.back();
            assert_eq!(state.location, root);
        });
    }

    #[test]
    fn drill_down_and_back_only_auto_scan_the_visible_unfinished_directory() {
        with_layers(|root, child, _| {
            let mut state = Analyzer::default();
            state.remember(preview(root));
            assert_eq!(state.auto_target().as_deref(), Some(root));
            state.remember(preview(child));
            assert_eq!(state.auto_target().as_deref(), Some(child));
            let cancel = active_scan(&mut state);
            assert!(state.auto_target().is_none());
            let old_query = state.query;
            state.back();
            assert!(cancel.load(Relaxed));
            assert_ne!(state.query, old_query);
            assert_eq!(state.auto_target().as_deref(), Some(root));
            state.picking = true;
            assert!(state.auto_target().is_none());
        });
    }

    #[test]
    fn explicit_stop_survives_drilling_into_a_leaf_and_returning() {
        with_layers(|_, child, leaf| {
            let mut state = Analyzer::default();
            state.remember(preview(child));
            let cancel = active_scan(&mut state);
            state.stop();
            assert!(cancel.load(Relaxed));
            state.job = None;
            assert!(state.auto_target().is_none());
            state.remember(preview(leaf));
            let result = state.snapshot.as_ref().unwrap();
            assert!(result.complete);
            assert_eq!(result.data.progress.files, 1);
            assert!(state.auto_target().is_none());
            state.back();
            assert_eq!(state.location, child);
            assert!(state.auto_target().is_none());
            state.remember(preview(child));
            assert_eq!(state.auto_target().as_deref(), Some(child));
        });
    }

    #[test]
    fn completed_parent_is_reused_after_navigating_back() {
        with_layers(|root, child, _| {
            let mut state = Analyzer::default();
            let complete = usage::scan(root, &AtomicBool::new(false), |_| {}).unwrap();
            state.remember(Snapshot::new(
                complete,
                Duration::ZERO,
                true,
                Estimates::new(),
            ));
            state.remember(preview(child));
            assert_eq!(state.auto_target().as_deref(), Some(child));
            state.back();
            let result = state.snapshot.as_ref().unwrap();
            assert!(result.restored && result.complete);
            assert_eq!(result.data.progress.files, 1);
            assert!(state.auto_target().is_none());
        });
    }

    #[test]
    fn refreshing_a_leaf_invalidates_all_ancestor_totals_until_revisited() {
        with_layers(|root, child, leaf| {
            let mut state = Analyzer::default();
            let full = |path: &Path| {
                Snapshot::new(
                    usage::scan(path, &AtomicBool::new(false), |_| {}).unwrap(),
                    Duration::ZERO,
                    true,
                    Estimates::new(),
                )
            };
            state.remember(full(root));
            state.remember(full(child));
            state.remember(preview(leaf));
            state.keep_recent(full(root));
            std::fs::write(leaf.join("extra"), b"new file").unwrap();
            state.invalidate(leaf);
            assert!(state.recent.is_empty());
            state.remember(preview(leaf));
            for ancestor in [child, root] {
                state.back();
                let snapshot = state.snapshot.as_ref().unwrap();
                assert!(snapshot.needs_preview());
                assert!(!snapshot.may_clean());
                assert_eq!(snapshot.data.root, ancestor);
                state.remember(preview(ancestor));
                assert_eq!(state.auto_target().as_deref(), Some(ancestor));
                state.remember(full(ancestor));
                let refreshed = state.snapshot.as_ref().unwrap();
                assert!(!refreshed.needs_preview());
                assert!(refreshed.may_clean());
                assert_eq!(refreshed.data.progress.files, 2);
            }
        });
    }

    #[test]
    fn layer_filter_matches_names_only_and_partial_counts_block_cleanup() {
        with_layers(|_, child, leaf| {
            std::fs::write(child.join("Report结果.txt"), b"two").unwrap();
            let mut snapshot = preview(child);
            let rows = snapshot.rows();
            assert_eq!(matching_indices(rows, "结果"), vec![0, 1]);
            assert_eq!(matching_indices(rows, "repORT"), vec![1]);
            assert!(matching_indices(rows, "项目").is_empty());
            let mut summary = usage::shallow(leaf).unwrap();
            summary.progress.untracked = 1;
            snapshot.measure_one(&summary);
            assert!(!snapshot.may_clean());
            assert!(
                snapshot
                    .data
                    .children
                    .iter()
                    .find(|e| e.path == leaf)
                    .unwrap()
                    .approximate
            );
        });
    }

    #[test]
    fn navigating_keeps_preview_but_never_counts_unmeasured_directories_as_empty() {
        use std::fs;
        let mut nonce = [0; 8];
        getrandom::getrandom(&mut nonce).unwrap();
        let path =
            env::temp_dir().join(format!("lanhub-layers-{:016x}", u64::from_ne_bytes(nonce)));
        let sub = path.join("目录");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("report"), b"abcdef").unwrap();
        let shallow = usage::shallow(&path).unwrap();
        let mut state = Analyzer::default();
        state.remember(Snapshot::new(
            shallow,
            Duration::ZERO,
            false,
            Estimates::default(),
        ));
        let first = state.snapshot.as_ref().unwrap();
        assert!(!first.ready(&first.data.children[0]));
        let child = usage::scan(&sub, &AtomicBool::new(false), |_| {}).unwrap();
        state.remember(Snapshot::new(
            child,
            Duration::ZERO,
            true,
            Estimates::default(),
        ));
        state.back();
        let parent = state.snapshot.as_ref().unwrap();
        assert!(parent.ready(&parent.data.children[0]));
        assert_eq!(parent.data.children[0].files, 1);
        assert_eq!(state.recent.front().unwrap().data.root, sub);
        fs::remove_dir_all(path).unwrap();
    }
    #[test]
    fn human_sizes_and_short_paths() {
        assert_eq!(amount(230), "230 B");
        assert_eq!(amount(1024 * 1024 + 256), "1.0 MiB");
        assert_eq!(amount(u64::MAX), "16.0 EiB");
        assert_eq!(
            compact(Path::new("a/测试目录/子目录/文件.txt"), 12)
                .chars()
                .count(),
            12
        );
    }
}
