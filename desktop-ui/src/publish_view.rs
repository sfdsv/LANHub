//! Keep the preview immutable. Filters and pages contain original plan indices,
//! so a change of tab can never redirect a selection to another file.
use super::*;
use crate::publish::{self, Kind, Outcome, Plan, Progress, Row};

const PAGE: usize = 12;
const FILTERS: [(Kind, &str, u32); 6] = [
    (Kind::New, "新增", TEAL),
    (Kind::Conflict, "冲突", 0xb85a13),
    (Kind::Same, "相同", QUIET),
    (Kind::Unverified, "同大小", QUIET),
    (Kind::RemoteOnly, "仅远端", QUIET),
    (Kind::Skipped, "跳过", QUIET),
];

#[derive(Default)]
struct Selection {
    history: crate::navigation::Trail<(usize, usize, Option<usize>)>,
    groups: [Vec<usize>; FILTERS.len()],
    tab: usize,
    page: usize,
    checked: Vec<bool>,
    count: usize,
    bytes: u64,
    expanded: Option<usize>,
}

impl Selection {
    fn position(&self) -> (usize, usize, Option<usize>) {
        (self.tab, self.page, self.expanded)
    }

    fn show(&mut self, tab: usize, page: usize, expanded: Option<usize>) {
        if self.position() != (tab, page, expanded) {
            self.history.visit(self.position());
            (self.tab, self.page, self.expanded) = (tab, page, expanded);
        }
    }

    fn navigate(&mut self, direction: gpui::NavigationDirection) -> bool {
        let Some(view) = self.history.step(self.position(), direction) else {
            return false;
        };
        (self.tab, self.page, self.expanded) = view;
        true
    }

    fn index(rows: &[Row]) -> Self {
        let mut state = Self {
            checked: vec![false; rows.len()],
            ..Self::default()
        };
        for (i, row) in rows.iter().enumerate() {
            if let Some(k) = FILTERS.iter().position(|f| f.0 == row.kind) {
                state.groups[k].push(i);
            }
        }
        state.tab = state.groups.iter().position(|g| !g.is_empty()).unwrap_or(0);
        state
    }

    fn visible(&self) -> &[usize] {
        let ids = &self.groups[self.tab];
        let start = (self.page * PAGE).min(ids.len());
        &ids[start..(start + PAGE).min(ids.len())]
    }

    fn toggle(&mut self, rows: &[Row], i: usize) {
        let Some(item) = rows.get(i).filter(|r| r.kind == Kind::New) else {
            return;
        };
        if self.checked[i] {
            self.bytes -= item.bytes;
            self.count -= 1;
        } else {
            self.bytes += item.bytes;
            self.count += 1;
        }
        self.checked[i] = !self.checked[i];
    }

    fn selected(&self) -> Vec<usize> {
        self.groups[0]
            .iter()
            .copied()
            .filter(|&i| self.checked[i])
            .collect()
    }

    fn select_page(&mut self, rows: &[Row]) {
        for i in self.visible().to_vec() {
            if !self.checked[i] && !rows[i].path.split('/').any(|part| part.starts_with('.')) {
                self.toggle(rows, i);
            }
        }
    }
}

pub(super) struct Publication {
    local: PathBuf,
    plan: Option<Arc<Plan>>,
    selection: Selection,
    progress: Progress,
    feedback: String,
    warning: bool,
}

impl Publication {
    pub(super) fn navigate(&mut self, direction: gpui::NavigationDirection) -> bool {
        self.selection.navigate(direction)
    }
}

impl Browser {
    pub(super) fn has_selection(&self) -> bool {
        self.publication
            .as_ref()
            .is_some_and(|view| view.selection.count > 0)
    }
}

enum WorkItem {
    Compare(PathBuf),
    Send(Arc<Plan>, Vec<usize>),
}

enum Update {
    Progress(Progress),
    Ready(Arc<Plan>, Box<Selection>),
    Finished(Outcome),
    Failed(String),
}

impl Hub {
    pub(super) fn leave_publication(&mut self, sites: bool, cx: &mut Context<Self>) {
        if self.browser.busy.is_some() || self.browser.picker {
            return;
        }
        let leave = move |h: &mut Hub, cx: &mut Context<Hub>| {
            if h.browser.busy.is_some() || h.browser.publication.is_none() {
                return;
            }
            h.browser.publication = None;
            h.browser.scroll.set_offset(Default::default());
            if sites {
                h.remote_sites(cx);
            } else {
                h.change_dir(h.browser.folder.clone(), cx);
            }
        };
        if self.browser.has_selection() {
            self.confirm(
                "退出发布预览？",
                "退出将清空选择，不会上传文件。",
                cx,
                leave,
            );
        } else {
            leave(self, cx);
        }
    }

    pub(super) fn choose_publish(&mut self, cx: &mut Context<Self>) {
        if self.browser.picker || self.browser.busy.is_some() {
            return;
        }
        self.browser.picker = true;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择本地目录进行对比".into()),
        });
        cx.spawn(async move |this, cx| {
            let reply = picker.await;
            let _ = this.update(cx, move |h, cx| {
                h.browser.picker = false;
                match reply {
                    Ok(Ok(Some(mut paths))) => {
                        if let Some(path) = paths.pop() {
                            h.publish_work(WorkItem::Compare(path), cx);
                        }
                    }
                    Ok(Ok(None)) => (),
                    _ => h.note = "无法打开系统目录选择器。".into(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn confirm_publish(&mut self, cx: &mut Context<Self>) {
        let b = &self.browser;
        let (Some(site), Some(view)) = (&b.site, &b.publication) else {
            return;
        };
        let Some(plan) = view.plan.clone().filter(|p| p.writable) else {
            return;
        };
        let ids = view.selection.selected();
        if ids.is_empty() || b.busy.is_some() {
            return;
        }
        let summary = format!(
            "{} · {}\n{}\n→ {}\n请核对所选 {} 个文件（{}）。仅新增，保留目录结构。取消后已发布的文件仍会保留。",
            site.name,
            account(site),
            plan.local.display(),
            plan.remote,
            ids.len(),
            size_label(view.selection.bytes)
        );
        self.confirm("确认增量发布？", summary, cx, move |h, cx| {
            if h.browser
                .publication
                .as_ref()
                .and_then(|v| v.plan.as_ref())
                .is_some_and(|p| Arc::ptr_eq(p, &plan))
            {
                h.publish_work(WorkItem::Send(plan, ids), cx);
            } else {
                h.note = "预览已变化，请重新对比。".into();
            }
        });
    }

    fn publish_work(&mut self, item: WorkItem, cx: &mut Context<Self>) {
        let b = &mut self.browser;
        let Some(site) = b.site.clone() else { return };
        if b.busy.is_some() || b.picker || b.folder.is_empty() {
            return;
        }
        let folder = b.folder.clone();
        let password = b.password.clone();
        let (local, label, transfer) = match &item {
            WorkItem::Compare(path) => (path.clone(), "正在对比目录".to_owned(), false),
            WorkItem::Send(plan, ids) => (
                plan.local.clone(),
                format!("正在发布 {} 项", ids.len()),
                true,
            ),
        };
        let stop = Arc::new(AtomicBool::new(false));
        b.busy = Some(Running {
            stop: stop.clone(),
            label,
            transfer,
        });
        // Retire a plan on every attempt, including partial success and cancel.
        b.publication = Some(Publication {
            local,
            plan: None,
            selection: Default::default(),
            progress: Default::default(),
            feedback: String::new(),
            warning: false,
        });
        b.feedback.clear();
        b.error.clear();
        let (tx, rx) = async_channel::bounded(4);
        let cancel = stop.clone();
        let thread = std::thread::Builder::new()
            .name("directory-publish".into())
            .spawn(move || {
                let report = |p| {
                    let _ = tx.try_send(Update::Progress(p));
                };
                let result = match item {
                    WorkItem::Compare(path) => publish::preview(
                        &site, &password, &folder, &path, &cancel, report,
                    )
                    .map(|plan| {
                        let selection = Box::new(Selection::index(&plan.rows));
                        Update::Ready(Arc::new(plan), selection)
                    }),
                    WorkItem::Send(plan, ids) => {
                        publish::apply(&site, &folder, &plan, &ids, &cancel, report)
                            .map(Update::Finished)
                    }
                };
                let _ =
                    tx.send_blocking(result.unwrap_or_else(|e| Update::Failed(format!("{e:#}"))));
            });
        if thread.is_err() {
            b.busy = None;
            b.publication = None;
            self.note = "无法启动目录对比线程。".into();
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                let msg = rx.recv().await.unwrap_or_else(|_| {
                    Update::Failed("任务意外中断，请重新对比以核对远端。".into())
                });
                let done = !matches!(msg, Update::Progress(_));
                let result = this.update(cx, |h, cx| {
                    let b = &mut h.browser;
                    if !b
                        .busy
                        .as_ref()
                        .is_some_and(|job| Arc::ptr_eq(&job.stop, &stop))
                    {
                        return false;
                    }
                    let Some(view) = b.publication.as_mut() else {
                        return false;
                    };
                    match msg {
                        Update::Progress(p) => view.progress = p,
                        Update::Ready(plan, selection) => {
                            if stop.load(Relaxed) {
                                view.feedback = "已取消对比".into();
                            } else {
                                view.plan = Some(plan);
                                view.selection = *selection;
                            }
                        }
                        Update::Finished(out) => {
                            view.warning = out.incomplete || out.cancelled;
                            view.progress.committed = out.committed;
                            view.progress.skipped = out.skipped;
                            view.feedback = out.message;
                        }
                        Update::Failed(error) => {
                            view.warning = true;
                            view.feedback = error;
                        }
                    }
                    if done {
                        b.busy = None;
                        if h.page != 5 {
                            h.note = if view.feedback.is_empty() {
                                "目录对比完成，请在「远程文件」查看。".into()
                            } else {
                                view.feedback.clone()
                            };
                        }
                    }
                    cx.notify();
                    true
                });
                if done || !matches!(result, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }
}

impl Publication {
    pub(super) fn render(
        &self,
        site: &Site,
        folder: &str,
        job: Option<&Running>,
        cx: &mut Context<Hub>,
    ) -> Div {
        let mut header = surface()
            .gap(px(9.))
            .child(
                row()
                    .gap(px(6.))
                    .flex_wrap()
                    .child(strong(
                        if site.protocol == "sftp" {
                            "增量发布"
                        } else {
                            "目录对比"
                        },
                        17.,
                    ))
                    .child(spacer())
                    .when(job.is_none(), |r| {
                        r.child(button("compare-again", "重新对比", cx, |h, _, cx| {
                            if let Some(p) = &h.browser.publication {
                                h.publish_work(WorkItem::Compare(p.local.clone()), cx)
                            }
                        }))
                        .child(button(
                            "compare-back",
                            "返回目录",
                            cx,
                            |h, _, cx| h.leave_publication(false, cx),
                        ))
                    }),
            )
            .child(text(format!("本地    {}", self.local.display()), 14., INK))
            .child(text(
                format!("目标    {} · {}    {}", site.name, account(site), folder),
                14.,
                TEAL,
            ));
        if let Some(job) = job {
            let p = &self.progress;
            let stop = job.stop.clone();
            header = header
                .child(
                    row()
                        .gap(px(10.))
                        .child(strong(job.label.clone(), 14.))
                        .child(spacer())
                        .child(button(
                            "cancel-compare",
                            if stop.load(Relaxed) {
                                "正在取消…"
                            } else {
                                "取消"
                            },
                            cx,
                            move |_, _, _| stop.store(true, Relaxed),
                        )),
                )
                .child(text(
                    format!(
                        "检查 {}  ·  发布 {}  ·  跳过 {}  ·  {}",
                        p.checked,
                        p.committed,
                        p.skipped,
                        size_label(p.bytes)
                    ),
                    13.,
                    QUIET,
                ))
                .child(text(p.current.clone(), 13., QUIET).truncate());
        }
        if !self.feedback.is_empty() {
            header = header.child(text(
                self.feedback.clone(),
                14.,
                if self.warning { 0xb85a13 } else { TEAL },
            ));
        }
        let Some(plan) = self.plan.as_ref() else {
            return list().child(header);
        };
        header = header.child(text(plan.notice.clone(), 13., QUIET));
        let sel = &self.selection;
        let mut tabs = row().gap(px(7.)).flex_wrap();
        for (index, (kind, label, _)) in FILTERS.iter().enumerate() {
            if matches!(
                (kind, plan.writable),
                (Kind::Same, false) | (Kind::Unverified, true)
            ) {
                continue;
            }
            let selected = index == sel.tab;
            tabs = tabs.child(
                action(("diff-tab", index), cx, move |h, _, _| {
                    if let Some(v) = &mut h.browser.publication {
                        v.selection.show(index, 0, None);
                        h.branch_navigation();
                    }
                })
                .h(px(34.))
                .px(px(9.))
                .border_1()
                .border_color(rgb(if selected { TEAL } else { BORDER }))
                .bg(rgb(if selected { 0xe3f3f0 } else { WHITE }))
                .child(text(
                    format!("{label} {}", sel.groups[index].len()),
                    14.,
                    if selected { TEAL } else { INK },
                )),
            );
        }
        let mut body = list().child(header).child(tabs);
        let pages = sel.groups[sel.tab].len().div_ceil(PAGE);
        let mut nav = row().gap(px(8.)).flex_wrap();
        if plan.writable {
            nav = nav
                .child(text(
                    format!("已选 {} 项 · {}", sel.count, size_label(sel.bytes)),
                    14.,
                    INK,
                ))
                .when(sel.tab == 0 && !sel.visible().is_empty(), |r| {
                    r.child(button("publish-page", "选本页", cx, |h, _, _| {
                        if let Some(v) = &mut h.browser.publication
                            && let Some(plan) = &v.plan
                        {
                            v.selection.select_page(&plan.rows);
                            if v.selection
                                .visible()
                                .iter()
                                .any(|&i| !v.selection.checked[i])
                            {
                                h.note = "以点开头的文件和目录需手动勾选。".into();
                            }
                        }
                    }))
                })
                .when(sel.count > 0, |r| {
                    r.child(button("publish-clear", "清空选择", cx, |h, _, _| {
                        if let Some(v) = &mut h.browser.publication {
                            v.selection.checked.fill(false);
                            v.selection.count = 0;
                            v.selection.bytes = 0;
                        }
                    }))
                })
                .when(sel.count > 0, |r| {
                    r.child(primary("publish-selection", "发布…", cx, |h, _, cx| {
                        h.confirm_publish(cx)
                    }))
                });
        }
        if pages > 1 {
            nav = nav.child(spacer());
            for (next, label) in [(false, "上一页"), (true, "下一页")] {
                if next {
                    nav = nav.child(text(format!("{} / {pages}", sel.page + 1), 13., QUIET));
                }
                if (!next && sel.page > 0) || (next && sel.page + 1 < pages) {
                    let page = if next { sel.page + 1 } else { sel.page - 1 };
                    nav = nav.child(button(label, label, cx, move |h, _, _| {
                        if let Some(v) = &mut h.browser.publication {
                            v.selection.show(v.selection.tab, page, None);
                            h.branch_navigation();
                        }
                    }));
                }
            }
        }
        if plan.writable || pages > 1 {
            body = body.child(nav);
        }
        if sel.visible().is_empty() {
            return body.child(surface().child(text("暂无文件", 14., QUIET)));
        }
        let mut card = surface().gap(px(5.));
        let visible = sel.visible();
        let detail = &plan.rows[visible[0]].detail;
        let shared = visible.len() > 1 && visible.iter().all(|&i| &plan.rows[i].detail == detail);
        if shared {
            card = card.child(text(detail.clone(), 13., FILTERS[sel.tab].2));
        }
        for &i in visible {
            let item = &plan.rows[i];
            let expanded = sel.expanded == Some(i);
            let label = strong(item.path.clone(), 14.);
            let mut line = row()
                .gap(px(8.))
                .child(
                    action(("diff-path", i), cx, move |h, _, _| {
                        if let Some(v) = &mut h.browser.publication {
                            v.selection.show(
                                v.selection.tab,
                                v.selection.page,
                                (!expanded).then_some(i),
                            );
                            h.branch_navigation();
                        }
                    })
                    .min_w_0()
                    .flex_1()
                    .py(px(7.))
                    .child(
                        column()
                            .min_w_0()
                            .flex_1()
                            .child(if expanded { label } else { label.truncate() })
                            .when(!shared, |v| {
                                v.child(text(item.detail.clone(), 13., FILTERS[sel.tab].2))
                            }),
                    ),
                )
                .child(text(size_label(item.bytes), 13., QUIET));
            if plan.writable && item.kind == Kind::New {
                let click = move |h: &mut Hub, _: &mut Window, _: &mut Context<Hub>| {
                    if let Some(v) = &mut h.browser.publication
                        && let Some(plan) = &v.plan
                    {
                        v.selection.toggle(&plan.rows, i);
                    }
                };
                let checked = sel.checked[i];
                line = line.child(
                    action(("select", i), cx, click)
                        .size(px(32.))
                        .flex_shrink_0()
                        .child(
                            row()
                                .size(px(17.))
                                .rounded(px(4.))
                                .justify_center()
                                .border_1()
                                .border_color(rgb(if checked { TEAL } else { 0x9babb2 }))
                                .bg(rgb(if checked { TEAL } else { WHITE }))
                                .when(checked, |v| v.child(text("✓", 13., WHITE))),
                        ),
                );
            }
            card = card.child(line);
        }
        body.child(card)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsing_preview_never_replays_which_files_were_checked() {
        use gpui::NavigationDirection::{Back, Forward};
        let mut view = Selection::default();
        view.show(0, 1, Some(18));
        view.show(1, 0, None);
        view.checked = vec![true, false];
        assert!(view.navigate(Back));
        assert_eq!(view.position(), (0, 1, Some(18)));
        assert!(view.navigate(Forward));
        assert_eq!(view.position(), (1, 0, None));
        assert_eq!(view.checked, [true, false]);
        assert!(!view.navigate(Forward));
    }

    #[test]
    fn page_selection_skips_dot_paths_and_preserves_manual_choices() {
        let rows: Vec<_> = ["app", ".env", "test/.git/config"]
            .into_iter()
            .map(|path| Row {
                path: path.into(),
                bytes: 1,
                kind: Kind::New,
                detail: String::new(),
            })
            .collect();
        let mut state = Selection::index(&rows);
        state.select_page(&rows);
        assert_eq!(state.selected(), vec![0]);
        state.toggle(&rows, 1);
        state.select_page(&rows);
        assert_eq!(state.selected(), vec![0, 1]);
        assert_eq!(state.bytes, 2);
    }

    #[test]
    fn publishing_preserves_original_indices_and_refuses_conflicts() {
        let rows: Vec<_> = (0..30)
            .map(|n| Row {
                path: n.to_string(),
                bytes: n,
                kind: if n % 2 == 0 {
                    Kind::New
                } else {
                    Kind::Conflict
                },
                detail: String::new(),
            })
            .collect();
        let mut state = Selection::index(&rows);
        assert_eq!(state.count, 0);
        state.page = 1;
        assert_eq!(state.visible(), &[24, 26, 28]);
        state.toggle(&rows, 26);
        state.tab = 1;
        state.toggle(&rows, 25);
        assert_eq!(state.selected(), vec![26]);
        assert_eq!(state.bytes, 26);
        state.toggle(&rows, 26);
        assert_eq!((state.count, state.bytes), (0, 0));
    }
}
