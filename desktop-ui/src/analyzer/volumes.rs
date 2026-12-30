//! Only the explicit fast-scan action invokes UAC. The resulting read-only
//! index never supplies a path to shell actions, cleanup or the usage cache.
use super::*;
use gpui::NavigationDirection::{self, Back, Forward};
use lanhub_ntfs::Index;

pub(super) struct FastScan {
    letter: char,
    phase: Phase,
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

#[derive(Clone, Copy)]
struct Position {
    node: u32,
    page: usize,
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
                page: 0,
            },
            parents: vec![],
            future: vec![],
        }
    }

    fn enter(&mut self, node: u32) {
        self.future.clear();
        self.parents.push(self.here);
        self.here = Position { node, page: 0 };
    }

    fn up(&mut self) {
        if let Some(parent) = self.parents.pop() {
            self.future.push(self.here);
            self.here = parent;
        }
    }

    fn forward(&mut self) {
        if let Some(next) = self.future.pop() {
            self.parents.push(self.here);
            self.here = next;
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
                    Ok(Ok(drives)) => state.drives = drives,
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

    fn move_fast(&mut self, apply: impl FnOnce(&Index, &mut Cursor)) {
        if let Some(FastScan {
            phase: Phase::Ready(index, cursor, _),
            ..
        }) = &mut self.analyzer.fast
        {
            apply(index, cursor);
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
                self.move_fast(|_, cursor| cursor.up())
            }
            (Phase::Ready(_, cursor, _), Forward) if !cursor.future.is_empty() => {
                self.move_fast(|_, cursor| cursor.forward())
            }
            (Phase::Ready(..) | Phase::Failed(_), Back) => self.refresh_drives(cx),
            (Phase::Pending(_), _) => (),
            _ => return false,
        }
        true
    }

    pub(super) fn space_card(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.analyzer;
        let mut card = surface().gap(px(7.)).child(
            row()
                .gap(px(9.))
                .child(icon("disk", 20., TEAL))
                .child(strong("本机磁盘", 17.))
                .child(spacer())
                .when(!state.checking, |v| {
                    v.child(button("drive-refresh", "刷新列表", cx, |h, _, cx| {
                        h.refresh_drives(cx)
                    }))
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
        for (i, drive) in state.drives.iter().enumerate() {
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
                        .p(px(12.))
                        .gap(px(18.))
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
        card.child(text(
            "点击盘符逐层分析。NTFS 高速扫描需管理员授权，整盘建立只读索引。",
            13.,
            QUIET,
        ))
    }

    pub(super) fn fast_page(&self, scan: &FastScan, cx: &mut Context<Self>) -> Div {
        let letter = scan.letter;
        let pending = matches!(scan.phase, Phase::Pending(_));
        let mut card = surface().gap(px(10.)).child(
            row()
                .gap(px(9.))
                .child(icon("disk", 20., TEAL))
                .child(strong(format!("{letter} 盘  ·  高速扫描"), 17.))
                .child(spacer())
                .when(!pending, |v| {
                    v.child(button("mft-retry", "重新扫描", cx, move |h, _, cx| {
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
                    .when(!cursor.parents.is_empty(), |v| {
                        v.child(button("mft-up", "上一级", cx, |h, _, cx| {
                            h.navigate_fast(Back, cx);
                        }))
                    })
                    .when(cursor.parents.len() > 1, |v| {
                        v.child(button("mft-root", "根目录", cx, |h, _, _| {
                            h.move_fast(|idx, view| *view = Cursor::new(idx.root()))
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
                    format!("整盘扫描 {:.1} 秒   ·   ", elapsed.as_secs_f64())
                };
                let info = format!(
                    "共 {} 个文件   ·   {timing}只读索引，按文件逻辑大小排序",
                    index.files(current)
                );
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
                return list().child(card).child(self.index_rows(index, cursor, cx));
            }
        }
        list().child(card)
    }

    fn index_rows(&self, index: &Index, cursor: &Cursor, cx: &mut Context<Self>) -> Div {
        let Position { node, page } = cursor.here;
        let children = index.children(node);
        let count = children.len();
        if count == 0 {
            return surface().child(text("当前目录没有可显示的项目。", 14., QUIET));
        }
        let total = index.size(node);
        let pages = count.div_ceil(PAGE);
        let start = page * PAGE;
        let mut rows = surface().gap(px(5.)).child(
            row()
                .gap(px(7.))
                .child(text(
                    format!("本层 {count} 项  ·  点击文件夹查看下一层"),
                    13.,
                    QUIET,
                ))
                .child(spacer())
                .when(page > 0, |v| {
                    v.child(button("mft-prev", "上一页", cx, |h, _, _| {
                        h.move_fast(|_, c| c.here.page = c.here.page.saturating_sub(1))
                    }))
                })
                .when(pages > 1, |v| {
                    v.child(text(format!("{} / {pages}", page + 1), 13., QUIET))
                })
                .when(page + 1 < pages, |v| {
                    v.child(button("mft-next", "下一页", cx, |h, _, _| {
                        h.move_fast(|idx, c| {
                            if (c.here.page + 1) * PAGE < idx.children(c.here.node).len() {
                                c.here.page += 1;
                            }
                        })
                    }))
                }),
        );
        for (offset, &child) in children.iter().skip(start).take(PAGE).enumerate() {
            let size = index.size(child);
            let name = text(index.name(child).to_owned(), 14., INK)
                .min_w_0()
                .flex_1()
                .truncate();
            let line = row()
                .h(px(45.))
                .gap(px(10.))
                .border_b_1()
                .border_color(rgb(BORDER));
            let line = if index.is_dir(child) {
                line.child(
                    action(("mft-dir", child as usize), cx, move |h, _, _| {
                        h.branch_navigation();
                        h.move_fast(|idx, c| {
                            if let Some(&id) = idx.children(c.here.node).get(start + offset)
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
    use super::*;

    #[test]
    fn ordinary_scan_uses_selected_drive_root() {
        assert_eq!(root_path('C').as_os_str(), "C:\\");
        assert_eq!(root_path('D').as_os_str(), "D:\\");
    }

    #[test]
    fn nested_browsing_restores_each_parent_page() {
        let mut cursor = Cursor::new(42);
        cursor.here.page = 8;
        cursor.enter(101);
        assert_eq!(cursor.here.page, 0);
        cursor.here.page = 1;
        cursor.enter(900);
        cursor.up();
        assert_eq!((cursor.here.node, cursor.here.page), (101, 1));
        cursor.up();
        cursor.up();
        assert_eq!((cursor.here.node, cursor.here.page), (42, 8));
        cursor.forward();
        assert_eq!((cursor.here.node, cursor.here.page), (101, 1));
        cursor.forward();
        assert_eq!((cursor.here.node, cursor.here.page), (900, 0));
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
