//! Only the explicit fast-scan action invokes UAC. The resulting read-only
//! index supplies only hints for navigation. The normal user must resolve
//! each name independently before opening a fresh ordinary scan.
use super::*;
use gpui::NavigationDirection::{self, Back, Forward};
use lanhub_ntfs::Index;

// Reserve space for the title, three location shortcuts and card gaps.
fn drive_page(total: usize, anchor: usize, height: f32) -> Page {
    Page::fit(total, anchor, height - 347., 67.)
}

const INDEX_ROW: f32 = 45.;
const INDEX_GAP: f32 = 5.;

pub(super) struct FastScan {
    letter: char,
    phase: Phase,
}

impl FastScan {
    pub(super) fn pending(&self) -> bool {
        matches!(self.phase, Phase::Pending(_))
    }
}

enum Phase {
    Pending(Pending),
    Ready(Index, Cursor, Duration),
    Failed(String),
}

struct Pending {
    cancel: Arc<AtomicBool>,
    read: u64,
    total: u64,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Relaxed);
    }
}

enum Event {
    Progress(u64, u64),
    End(io::Result<Index>, Duration),
}

#[derive(Default)]
struct Position {
    node: u32,
    anchor: usize,
    query: String,
    matches: Option<Vec<u32>>,
}

impl Position {
    fn filter<'a>(&mut self, query: &str, children: &[u32], name: impl Fn(u32) -> &'a str) {
        self.anchor = 0;
        self.query = query.to_owned();
        let key = query.trim().to_lowercase();
        self.matches = (!key.is_empty()).then(|| {
            children
                .iter()
                .copied()
                .filter(|&id| name(id).to_lowercase().contains(&key))
                .collect()
        });
    }

    fn rows<'a>(&'a self, index: &'a Index) -> &'a [u32] {
        self.matches
            .as_deref()
            .unwrap_or_else(|| index.children(self.node))
    }
}

impl FastScan {
    pub(super) fn filter(&mut self, query: &str) {
        if let Phase::Ready(index, cursor, _) = &mut self.phase {
            let here = &mut cursor.here;
            here.filter(query, index.children(here.node), |id| index.name(id));
        }
    }
}

struct Cursor {
    here: Position,
    parents: Vec<Position>,
    future: Vec<Position>,
}

impl Cursor {
    fn new(root: u32) -> Self {
        Self {
            here: Position {
                node: root,
                ..Default::default()
            },
            parents: vec![],
            future: vec![],
        }
    }

    fn enter(&mut self, node: u32) {
        self.future.clear();
        self.parents.push(std::mem::replace(
            &mut self.here,
            Position {
                node,
                ..Default::default()
            },
        ));
    }

    fn up(&mut self) {
        if let Some(parent) = self.parents.pop() {
            self.future.push(std::mem::replace(&mut self.here, parent));
        }
    }

    fn forward(&mut self) {
        if let Some(next) = self.future.pop() {
            self.parents.push(std::mem::replace(&mut self.here, next));
        }
    }

    fn path(&self, letter: char, index: &Index) -> String {
        let mut path = format!("{letter}:\\");
        for step in self.parents.iter().chain([&self.here]).skip(1) {
            path.push_str(index.name(step.node));
            path.push('\\');
        }
        compact(Path::new(&path), 64)
    }

    // Use the original labels, never the shortened breadcrumb or the root label.
    fn hint(&self, letter: char, index: &Index, child: u32) -> Option<PathBuf> {
        let mut path = root_path(letter);
        for id in self
            .parents
            .iter()
            .chain([&self.here])
            .skip(1)
            .map(|p| p.node)
            .chain([child])
        {
            let name = index.name(id);
            if !valid_label(name) || path.as_os_str().len() + name.len() > 32767 {
                return None;
            }
            path.push(name);
        }
        Some(path)
    }
}

// The helper replaces invalid UTF-16 and hidden controls with '�' and '?'.
// Also reject names that Windows normalizes or treats as device aliases.
fn valid_label(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    crate::file_io::valid_part(name)
        && !name.contains(['�', '?', ':', '*', '"', '<', '>', '|'])
        && !name.ends_with([' ', '.'])
        && !matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !matches!(
            base.strip_prefix("COM")
                .or_else(|| base.strip_prefix("LPT")),
            Some("0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
}

// Resolve exact directory entries below the trusted user profile. No hint is
// ever passed to a filesystem API, even when a name happens to be an 8.3 alias.
fn resolve_item(profile: &Path, hint: &Path) -> Option<PathBuf> {
    let relative = hint.strip_prefix(profile).ok()?;
    if relative.as_os_str().is_empty() || profile.parent().is_none() {
        return None;
    }
    let mut path = profile.to_owned();
    usage::check_local(&path).ok()?;
    for name in relative {
        if !valid_label(name.to_str()?) {
            return None;
        }
        path = std::fs::read_dir(&path)
            .ok()?
            .filter_map(Result::ok)
            .find(|entry| entry.file_name().as_os_str() == name)?
            .path();
        usage::check_local(&path).ok()?;
    }
    Some(path)
}

fn error_label(error: io::Error) -> String {
    if error.kind() == io::ErrorKind::Interrupted || error.raw_os_error() == Some(1223) {
        "已取消授权或扫描。普通扫描无需管理员权限。".into()
    } else {
        format!("高速扫描未完成，{error}。可以改用普通扫描。")
    }
}

fn root_path(letter: char) -> PathBuf {
    PathBuf::from(format!("{letter}:\\"))
}

impl Hub {
    pub(super) fn inspect_fast_item(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let state = &mut self.analyzer;
        if !matches!(
            &state.fast,
            Some(FastScan {
                phase: Phase::Ready(..),
                ..
            })
        ) || state.picking
            || state.job.is_some()
        {
            return;
        }
        state.query += 1;
        let query = state.query;
        let lookup = cx.background_spawn(async move { resolve_item(&home(), &path) });
        cx.spawn(async move |this, cx| {
            let item = lookup.await;
            let _ = this.update(cx, |h, cx| {
                if h.page != 4 || h.analyzer.query != query || h.analyzer.fast.is_none() {
                    return;
                }
                if let Some(path) = item
                    && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                {
                    h.branch_navigation();
                    h.preview(parent.to_owned(), false, cx);
                    h.set_disk_filter(name.to_string_lossy().into_owned(), cx);
                } else {
                    h.note = "项目已变化或无法访问，请重新扫描。".into();
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn refresh_drives(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.analyzer;
        if state.picking || state.job.is_some() || state.snapshot.is_some() {
            return;
        }
        state.fast = None;
        state.scroll.set_offset(Default::default());
        state.cancel_scan();
        state.attempted.clear();
        state.checking = true;
        let query = state.query;
        let (tx, rx) = async_channel::bounded(1);
        if thread::Builder::new()
            .name("lanhub-drives".into())
            .spawn(move || {
                let _ = tx.try_send(lanhub_ntfs::drives());
            })
            .is_err()
        {
            state.checking = false;
            state.message = "未能启动磁盘查询，请重试。".into();
            return;
        }
        cx.spawn(async move |this, cx| {
            let answer = rx.recv().await;
            let _ = this.update(cx, |h, cx| {
                let state = &mut h.analyzer;
                if state.query != query {
                    return;
                }
                state.checking = false;
                match answer {
                    Ok(Ok(drives)) => {
                        state.drive_anchor = state.drive_anchor.min(drives.len().saturating_sub(1));
                        state.drives = drives;
                    }
                    _ => {
                        state.drives.clear();
                        state.message = "查询本机磁盘失败，请刷新列表。".into();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn confirm_fast(&mut self, letter: char, cx: &mut Context<Self>) {
        self.confirm(
            format!("高速扫描 {letter} 盘"),
            format!(
                "Windows 将请求管理员授权，仅供本次读取 {letter} 盘的 NTFS 文件记录。\n\n\
                 结果可能包含其他用户的文件名。索引只用于浏览，返回磁盘列表或关闭窗口后释放。"
            ),
            cx,
            move |h, cx| h.start_fast(letter, cx),
        );
    }

    fn start_fast(&mut self, letter: char, cx: &mut Context<Self>) {
        self.branch_navigation();
        let state = &mut self.analyzer;
        if state.picking
            || state.job.is_some()
            || state.snapshot.is_some()
            || !state.drives.iter().any(|d| d.letter == letter && d.ntfs)
        {
            return;
        }
        state.cancel_scan();
        state.scroll.set_offset(Default::default());
        let query = state.query;
        let token = Arc::new(AtomicBool::new(false));
        let cancel = token.clone();
        let (tx, rx) = async_channel::bounded(2);
        let worker = thread::Builder::new()
            .name("lanhub-fast-scan".into())
            .spawn(move || {
                // The first progress event arrives after the UAC decision.
                let mut start = None;
                let mut last = None::<Instant>;
                let result = lanhub_ntfs::scan(letter, &cancel, |read, total| {
                    start.get_or_insert_with(Instant::now);
                    if last.is_none_or(|t| t.elapsed() >= Duration::from_millis(120))
                        || read == total
                    {
                        let _ = tx.try_send(Event::Progress(read, total));
                        last = Some(Instant::now());
                    }
                });
                let elapsed = start.map_or(Duration::ZERO, |t| t.elapsed());
                let _ = tx.send_blocking(Event::End(result, elapsed));
            });
        state.fast = Some(FastScan {
            letter,
            phase: Phase::Pending(Pending {
                cancel: token,
                read: 0,
                total: 0,
            }),
        });
        if worker.is_err() {
            state.fast = None;
            self.note = "高速扫描任务未能启动，请重试。".into();
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                let event = rx.recv().await;
                let done = !matches!(&event, Ok(Event::Progress(..)));
                let keep = this.update(cx, |h, cx| {
                    let state = &mut h.analyzer;
                    if state.query != query {
                        return false;
                    }
                    let Some(scan) = &mut state.fast else {
                        return false;
                    };
                    match event {
                        Ok(Event::Progress(read, total)) => {
                            if let Phase::Pending(p) = &mut scan.phase {
                                p.read = read;
                                p.total = total;
                            }
                        }
                        Ok(Event::End(Ok(index), elapsed)) => {
                            let cursor = Cursor::new(index.root());
                            scan.phase = Phase::Ready(index, cursor, elapsed);
                            h.reset_disk_filter(cx);
                        }
                        Ok(Event::End(Err(e), _)) => scan.phase = Phase::Failed(error_label(e)),
                        Err(_) => scan.phase = Phase::Failed("扫描意外结束，请重新扫描。".into()),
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

    fn change_fast_dir(&mut self, cx: &mut Context<Self>, apply: impl FnOnce(&Index, &mut Cursor)) {
        self.move_fast(apply);
        if let Some(FastScan {
            phase: Phase::Ready(_, cursor, _),
            ..
        }) = &self.analyzer.fast
        {
            self.set_disk_filter(cursor.here.query.clone(), cx);
        }
    }

    fn move_fast(&mut self, apply: impl FnOnce(&Index, &mut Cursor)) {
        if let Some(FastScan {
            phase: Phase::Ready(index, cursor, _),
            ..
        }) = &mut self.analyzer.fast
        {
            apply(index, cursor);
            self.analyzer.query += 1;
            self.analyzer.menu = None;
            self.analyzer.scroll.set_offset(Default::default());
        }
    }

    // Only move inside this snapshot. In particular, Forward can never launch
    // a helper, reopen a discarded index or trigger an elevation prompt.
    pub(super) fn navigate_fast(
        &mut self,
        direction: NavigationDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(scan) = &self.analyzer.fast else {
            return false;
        };
        match (&scan.phase, direction) {
            (Phase::Ready(_, cursor, _), Back) if !cursor.parents.is_empty() => {
                self.change_fast_dir(cx, |_, cursor| cursor.up())
            }
            (Phase::Ready(_, cursor, _), Forward) if !cursor.future.is_empty() => {
                self.change_fast_dir(cx, |_, cursor| cursor.forward())
            }
            (Phase::Ready(..) | Phase::Failed(_), Back) => self.refresh_drives(cx),
            (Phase::Pending(_), _) => (),
            _ => return false,
        }
        true
    }

    pub(super) fn space_card(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.analyzer;
        let count = if state.checking {
            0
        } else {
            state.drives.len()
        };
        let page = drive_page(count, state.drive_anchor, self.body_height);
        let mut card = surface().gap(px(7.)).child(
            row()
                .gap(px(9.))
                .child(icon("disk", 20., TEAL))
                .child(strong("本机磁盘", 17.))
                .child(spacer())
                .children(self.disk_pager(page, count, cx, |h, offset| {
                    h.analyzer.drive_anchor = offset;
                    h.analyzer.scroll.set_offset(Default::default());
                }))
                .when(!state.checking, |v| {
                    v.child(refresh_button(cx, |h, _, cx| h.refresh_drives(cx)))
                }),
        );
        if state.checking {
            return card.child(text("正在读取本机磁盘容量…", 14., QUIET));
        }
        if state.drives.is_empty() {
            return card.child(text(
                "未找到可用的本机磁盘。也可以在下方选择目录。",
                14.,
                QUIET,
            ));
        }
        for (i, drive) in state
            .drives
            .iter()
            .enumerate()
            .take(page.end)
            .skip(page.start)
        {
            let letter = drive.letter;
            let used = drive.total.saturating_sub(drive.available);
            let tint = if drive.available < drive.total / 10 {
                WARNING
            } else {
                TEAL
            };
            let mut details = column().flex_1().min_w_0().gap(px(6.)).child(
                row()
                    .gap(px(9.))
                    .child(strong(format!("{letter} 盘"), 16.))
                    .when(drive.ntfs, |v| v.child(text("NTFS", 12., QUIET)))
                    .child(spacer())
                    .child(
                        text(
                            if drive.total == 0 {
                                "容量未知".into()
                            } else {
                                format!(
                                    "{} 可用 / {}",
                                    disks::size_label(drive.available),
                                    disks::size_label(drive.total)
                                )
                            },
                            13.,
                            tint,
                        )
                        .min_w_0()
                        .truncate(),
                    ),
            );
            if drive.total > 0 {
                details = details.child(bar(used, drive.total, tint, 6.));
            }
            card = card.child(
                row()
                    .gap(px(7.))
                    .child(
                        action(("drive", i), cx, move |h, _, cx| {
                            h.scan_path(root_path(letter), cx)
                        })
                        .flex_1()
                        .min_w_0()
                        .p(px(10.))
                        .gap(px(14.))
                        .when(i == 0, |v| v.bg(rgb(0xeff8f6)))
                        .child(details)
                        .child(text("普通扫描  ›", 14., TEAL).flex_shrink_0()),
                    )
                    .when(drive.ntfs, |v| {
                        v.child(
                            action(("mft", i), cx, move |h, _, cx| h.confirm_fast(letter, cx))
                                .h(px(36.))
                                .px(px(12.))
                                .bg(rgb(TEAL))
                                .hover(|v| v.bg(rgb(0x006258)))
                                .child(icon("shield", 16., WHITE))
                                .child(text("高速扫描（管理员）", 14., WHITE)),
                        )
                    }),
            );
        }
        card
    }

    pub(super) fn fast_page(&self, scan: &FastScan, cx: &mut Context<Self>) -> Div {
        let letter = scan.letter;
        let pending = scan.pending();
        let mut card = surface().gap(px(10.)).child(
            row()
                .gap(px(9.))
                .child(icon("disk", 20., TEAL))
                .child(strong(format!("{letter} 盘  ·  高速扫描"), 17.))
                .child(spacer())
                .when(!pending, |v| {
                    v.child(refresh_button(cx, move |h, _, cx| {
                        h.confirm_fast(letter, cx)
                    }))
                })
                .child(button(
                    "mft-close",
                    if pending {
                        "取消扫描"
                    } else {
                        "磁盘列表"
                    },
                    cx,
                    |h, _, cx| h.refresh_drives(cx),
                )),
        );
        match &scan.phase {
            Phase::Pending(p) => {
                let label = if p.total == 0 {
                    "等待 Windows 授权并打开磁盘…".into()
                } else if p.read >= p.total {
                    "正在整理目录索引…".into()
                } else {
                    format!(
                        "正在读取 NTFS 文件记录  ·  {} / {}",
                        amount(p.read),
                        amount(p.total)
                    )
                };
                card = card
                    .child(text(label, 14., TEAL))
                    .when(p.total > 0, |v| v.child(bar(p.read, p.total, TEAL, 7.)));
            }
            Phase::Failed(message) => {
                card = card
                    .child(text(message.clone(), 14., WARNING))
                    .child(row().child(button(
                        "mft-regular",
                        "普通扫描",
                        cx,
                        move |h, _, cx| h.scan_path(root_path(letter), cx),
                    )));
            }
            Phase::Ready(index, cursor, elapsed) => {
                let current = cursor.here.node;
                let usage = row()
                    .gap(px(8.))
                    .when(cursor.parents.len() > 1, |v| {
                        v.child(button("mft-root", "根目录", cx, |h, _, cx| {
                            h.change_fast_dir(cx, |idx, view| *view = Cursor::new(idx.root()))
                        }))
                    })
                    .child(
                        text(cursor.path(letter, index), 14., INK)
                            .min_w_0()
                            .flex_1()
                            .truncate(),
                    )
                    .child(strong(amount(index.size(current)), 17.));
                let timing = if elapsed.is_zero() {
                    String::new()
                } else {
                    format!("整盘 {:.1} 秒   ·   ", elapsed.as_secs_f64())
                };
                let info = format!("{} 个文件   ·   {timing}逻辑大小", index.files(current));
                card =
                    card.child(usage)
                        .child(text(info, 13., QUIET))
                        .when(index.errors() > 0, |v| {
                            v.child(text(
                                format!("整盘有 {} 条记录未能读取，统计可能偏低。", index.errors()),
                                13.,
                                WARNING,
                            ))
                        });
                let count = cursor.here.rows(index).len();
                let stride = INDEX_ROW + INDEX_GAP;
                let page = self.disk_page(count, cursor.here.anchor, stride);
                let view = list()
                    .child(card)
                    .child(self.index_rows(index, cursor, page, cx));
                return self.measure_disk_list(view, page, stride, cx);
            }
        }
        list().child(card)
    }

    fn index_rows(
        &self,
        index: &Index,
        cursor: &Cursor,
        page: Page,
        cx: &mut Context<Self>,
    ) -> Div {
        let Position { node, anchor, .. } = cursor.here;
        let children = cursor.here.rows(index);
        let count = children.len();
        let total = index.size(node);
        let start = page.start;
        let mut rows = surface().gap(px(INDEX_GAP));
        let pager = self.disk_pager(page, count, cx, |h, offset| {
            h.move_fast(|_, c| c.here.anchor = offset);
        });
        if let Some(field) = &self.analyzer.search {
            let mut toolbar = row().justify_end().gap(px(8.));
            if !cursor.parents.is_empty() {
                toolbar = toolbar.border_b_1().border_color(rgb(BORDER)).child(
                    parent_row("mft-up", cx, |h, _, cx| {
                        h.navigate_fast(Back, cx);
                    })
                    .flex_1()
                    .min_w_0()
                    .px(px(7.))
                    .h(px(INDEX_ROW)),
                );
            }
            toolbar = toolbar.child(
                div()
                    .flex_1()
                    .min_w(px(110.))
                    .max_w(px(320.))
                    .child(field.clone()),
            );
            if cursor.here.matches.is_some() {
                toolbar = toolbar.child(
                    action("mft-clear", cx, |h, _, cx| {
                        h.move_fast(|index, c| {
                            c.here
                                .filter("", index.children(c.here.node), |id| index.name(id))
                        });
                        h.reset_disk_filter(cx);
                    })
                    .p(px(5.))
                    .child(text("清空", 13., TEAL)),
                );
                if pager.is_none() {
                    toolbar = toolbar.child(text(format!("{count} 项"), 13., QUIET));
                }
            }
            rows = rows.child(toolbar.children(pager));
        }
        if count == 0 {
            return rows.child(text(
                if cursor.here.matches.is_some() {
                    "没有匹配项"
                } else {
                    "当前目录没有可显示的项目。"
                },
                14.,
                QUIET,
            ));
        }
        for (offset, &child) in children[start..page.end].iter().enumerate() {
            let size = index.size(child);
            let name = text(index.name(child).to_owned(), 14., INK)
                .min_w_0()
                .flex_1()
                .truncate();
            let line = row()
                .id(("mft-row", child as usize))
                .on_aux_click(cx.listener(move |h, event: &gpui::ClickEvent, window, cx| {
                    if !event.is_secondary() {
                        return;
                    }
                    let Some(FastScan {
                        letter,
                        phase: Phase::Ready(index, cursor, _),
                    }) = &h.analyzer.fast
                    else {
                        return;
                    };
                    if cursor.here.node != node
                        || cursor.here.anchor != anchor
                        || cursor.here.rows(index).get(start + offset) != Some(&child)
                    {
                        return;
                    }
                    cx.stop_propagation();
                    window.focus(&h.root_focus, cx);
                    h.analyzer.query += 1;
                    h.analyzer.menu = None;
                    let profile = home();
                    if let Some(path) = cursor.hint(*letter, index, child)
                        && profile.is_absolute()
                        && profile.parent().is_some()
                        && path != profile
                        && path.starts_with(&profile)
                    {
                        h.note.clear();
                        h.analyzer.menu = Some(DiskMenu {
                            at: event.position(),
                            target: MenuTarget::Inspect(path),
                        });
                    } else {
                        h.note = "仅支持查看当前用户目录下名称可核对的项目。".into();
                    }
                    cx.notify();
                }))
                .h(px(INDEX_ROW))
                .gap(px(10.))
                .border_b_1()
                .border_color(rgb(BORDER));
            let line = if index.is_dir(child) {
                line.child(
                    action(("mft-dir", child as usize), cx, move |h, _, cx| {
                        h.branch_navigation();
                        h.change_fast_dir(cx, |idx, c| {
                            if c.here.node == node
                                && c.here.anchor == anchor
                                && let Some(&id) = c.here.rows(idx).get(start + offset)
                                && id == child
                                && idx.is_dir(id)
                            {
                                c.enter(id);
                            }
                        });
                    })
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .px(px(7.))
                    .child(icon("inbox", 18., TEAL))
                    .child(name)
                    .child(text(format!("{} 个文件", index.files(child)), 12., QUIET))
                    .child(text("›", 19., TEAL)),
                )
            } else {
                line.child(
                    row()
                        .flex_1()
                        .min_w_0()
                        .px(px(7.))
                        .gap(px(8.))
                        .child(icon("clipboard", 18., QUIET))
                        .child(name),
                )
            };
            rows = rows.child(
                line.child(
                    column()
                        .gap(px(3.))
                        .w(px(106.))
                        .flex_shrink_0()
                        .child(text(amount(size), 14., INK).text_right())
                        .child(bar(size, total, TEAL, 4.)),
                )
                .child(
                    text(
                        format!("{:.1}%", size as f64 * 100. / total.max(1) as f64),
                        12.,
                        QUIET,
                    )
                    .w(px(55.))
                    .text_right(),
                ),
            );
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn volume_pages_keep_selected_drive_and_allow_short_windows() {
        for height in [280., 460., 598., 980., 1400.] {
            let page = super::drive_page(23, 15, height);
            assert!((page.start..page.end).contains(&15));
            if height >= 414. {
                assert!(page.size as f32 * 67. + 347. <= height);
            }
        }
        assert_eq!(super::drive_page(0, 7, 400.).end, 0);
    }

    use super::*;

    #[test]
    fn ordinary_scan_uses_selected_drive_root() {
        assert_eq!(root_path('C').as_os_str(), "C:\\");
        assert_eq!(root_path('D').as_os_str(), "D:\\");
    }

    #[test]
    fn labels_must_represent_a_single_unambiguous_windows_name() {
        for name in [
            "", ".", "..", "a/b", r"a\b", "C:", "x:ads", "x.", "x ", "a?", "�", "nul.txt",
            "con .log", "lpt²",
        ] {
            assert!(!valid_label(name), "{name:?}");
        }
        assert!(valid_label("文档 2026.12"));
        assert!(valid_label("COM10"));
    }

    #[test]
    fn inspection_requires_real_descendants_and_exact_names() {
        use std::fs;
        let profile = env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("lanhub-inspect-{}", std::process::id()));
        let folder = profile.join("Docs");
        let file = folder.join("报告.txt");
        fs::create_dir(&profile).unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(&file, b"").unwrap();
        assert_eq!(resolve_item(&profile, &folder).as_ref(), Some(&folder));
        assert_eq!(resolve_item(&profile, &file).as_ref(), Some(&file));
        assert!(resolve_item(&profile, &profile).is_none());
        assert!(resolve_item(&profile, &profile.join("docs")).is_none());
        assert!(resolve_item(&profile, &folder.join("..")).is_none());
        assert!(resolve_item(&folder, &profile).is_none());
        #[cfg(unix)]
        {
            let link = profile.join("link");
            std::os::unix::fs::symlink(&folder, &link).unwrap();
            assert!(resolve_item(&profile, &link.join("报告.txt")).is_none());
        }
        fs::remove_dir_all(&profile).unwrap();
    }

    #[test]
    fn fast_filter_keeps_original_ids_and_parent_search() {
        let mut c = Cursor::new(1);
        let names = ["Users", "文件.txt", "ProgramData", "Program Files"];
        let ids = [3, 0, 2, 1];
        let name = |id: u32| names[id as usize];
        c.here.anchor = 8;
        c.here.filter("  PROGRAM ", &ids, name);
        assert_eq!(c.here.matches.as_deref(), Some(&[3, 2][..]));
        assert_eq!(c.here.anchor, 0);
        c.enter(2);
        assert!(c.here.matches.is_none());
        c.up();
        assert_eq!(c.here.matches.unwrap()[1], 2);
        c.here.matches = None;
        c.here.filter("文件", &ids, name);
        assert_eq!(c.here.matches.as_deref(), Some(&[1][..]));
        c.here.filter("missing", &ids, name);
        assert!(c.here.matches.as_ref().unwrap().is_empty());
        c.here.filter(" ", &ids, name);
        assert!(c.here.matches.is_none());
    }

    #[test]
    fn nested_browsing_restores_each_parent_page() {
        let mut cursor = Cursor::new(42);
        cursor.here.anchor = 8;
        cursor.enter(101);
        assert_eq!(cursor.here.anchor, 0);
        cursor.here.anchor = 1;
        cursor.enter(900);
        cursor.up();
        assert_eq!((cursor.here.node, cursor.here.anchor), (101, 1));
        cursor.up();
        cursor.up();
        assert_eq!((cursor.here.node, cursor.here.anchor), (42, 8));
        cursor.forward();
        assert_eq!((cursor.here.node, cursor.here.anchor), (101, 1));
        cursor.forward();
        assert_eq!((cursor.here.node, cursor.here.anchor), (900, 0));
        cursor.up();
        cursor.enter(901);
        cursor.forward();
        assert_eq!(cursor.here.node, 901);
        assert_eq!(cursor.parents.len(), 2);
    }

    #[test]
    fn leaving_an_active_session_cancels_the_worker() {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut state = Analyzer {
            fast: Some(FastScan {
                letter: 'D',
                phase: Phase::Pending(Pending {
                    cancel: cancel.clone(),
                    read: 0,
                    total: 0,
                }),
            }),
            ..Default::default()
        };
        state.fast = None;
        assert!(state.fast.is_none());
        assert!(cancel.load(Relaxed));
        assert!(error_label(io::Error::from_raw_os_error(1223)).contains("已取消授权"));
    }
}
