//! Page offsets and selections refer to the loaded directory, not the visible slice.
use super::*;

const ROW: f32 = 40.;
const SHARE_ROW: f32 = 62.;
const SPACE: f32 = 8.;
const INSET: f32 = 6.;

fn nas_rows(total: usize, anchor: usize, folder: bool, width: f32, height: f32) -> Page {
    let area = height - TOOLBAR - STATUS_HEIGHT - 2. * SPACE - 2. * (INSET + 1.);
    if folder {
        return Page::fit(total, anchor, area - 2. * (TOOLBAR + SPACE) - ROW, ROW);
    }
    let page = Page::fit(total, anchor, area, SHARE_ROW);
    if width < PAGER_BREAKPOINT && page.pages > 1 {
        Page::fit(total, anchor, area - TOOLBAR - SPACE, SHARE_ROW)
    } else {
        page
    }
}

fn share_label(s: &Share) -> (&'static str, &'static str) {
    if s.root.is_some() {
        if s.relative.as_os_str().is_empty() {
            ("已挂载", "进入")
        } else {
            ("书签 · 已挂载", "进入")
        }
    } else if !s.source.trim_start_matches('/').contains('/') {
        ("服务器", "浏览共享")
    } else if s.server_open {
        ("系统已连接", "打开")
    } else {
        ("书签 · 未挂载", "连接")
    }
}

impl State {
    fn toggle_nas_entry(&mut self, i: usize) {
        if !self.busy() && i < self.entries.len() && !self.selected.remove(&i) {
            self.selected.insert(i);
        }
    }
}

impl Hub {
    pub(in crate::disks) fn nas_title(&self) -> String {
        let count = self.disks.nas.shares.len();
        if count > 0 {
            format!("NAS  {count}")
        } else {
            "NAS".into()
        }
    }

    pub(in crate::disks) fn nas_page(&self, mut tabs: Div, cx: &mut Context<Self>) -> Div {
        let state = &self.disks.nas;
        let (total, anchor) = if let Some(loc) = &state.location {
            (state.entries.len(), loc.offset)
        } else {
            (state.shares.len(), state.anchor)
        };
        let page = nas_rows(
            total,
            anchor,
            state.location.is_some(),
            self.body_width,
            self.body_height,
        );
        let pager = if state.busy() {
            None
        } else {
            self.disk_pager(page, total, cx, |h, offset| {
                let state = &mut h.disks.nas;
                if state.busy() {
                    return;
                }
                if let Some(location) = &mut state.location {
                    location.offset = offset;
                } else {
                    state.anchor = offset;
                }
                h.disks.scroll.set_offset(Default::default());
            })
        };
        let mut table = surface().py(px(INSET)).px(px(12.));
        let mut header = None;
        let mut actions = None;
        if let Some(loc) = &state.location {
            header = Some(
                row()
                    .h(px(TOOLBAR))
                    .flex_shrink_0()
                    .gap(px(8.))
                    .child(icon("inbox", 18., TEAL))
                    .child(strong(loc.label(), 14.).flex_1().min_w_0().truncate())
                    .children(pager),
            );
            if !state.busy() {
                tabs = tabs
                    .child(self.nas_threads(cx))
                    .child(refresh_button(cx, |h, _, cx| {
                        if !h.disks.nas.busy() {
                            h.nas_go(h.disks.nas.location.clone(), false, cx);
                        }
                    }));
                if state.reading.is_none() && state.error.is_empty() {
                    actions = Some(self.nas_actions(page, cx));
                }
                table = table.child(
                    parent_row("nas-parent", cx, |h, _, cx| {
                        if !h.disks.nas.busy() {
                            h.nas_up(cx);
                        }
                    })
                    .h(px(ROW))
                    .pl(px(32.)),
                );
            }
            if total == 0 {
                let message = if state.reading.is_some() {
                    "正在读取…"
                } else if !state.error.is_empty() {
                    "无法读取目录"
                } else if state.skipped != 0 {
                    "无可传输的项目"
                } else {
                    "空目录"
                };
                table = table.child(text(message, 14., QUIET).p(px(8.)));
            }
            for i in page.start..page.end {
                table = table.child(self.nas_file_row(i, loc, cx));
            }
        } else {
            if self.body_width < PAGER_BREAKPOINT {
                header = pager.map(|p| row().h(px(TOOLBAR)).flex_shrink_0().justify_end().child(p));
            } else {
                tabs = tabs.children(pager);
            }
            if !state.busy() && self.disks.busy.is_empty() {
                tabs = tabs.child(refresh_button(cx, |h, _, cx| h.enter_disks(cx)));
                if self.disks.can_add() {
                    tabs = tabs.child(primary("nas-mount", "新建挂载", cx, |h, _, cx| {
                        h.edit_disk(None, cx)
                    }));
                }
            }
            if total == 0 {
                table = table.child(
                    text(
                        if state.loading {
                            "正在读取共享…"
                        } else {
                            "未发现共享，请先在系统中连接 SMB 共享后刷新。"
                        },
                        14.,
                        QUIET,
                    )
                    .p(px(12.)),
                );
            }
            for i in page.start..page.end {
                table = table.child(self.nas_share_row(i, cx));
            }
        }
        let list = column()
            .id("nas-scroll")
            .track_scroll(&self.disks.scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(table);
        column()
            .h(px(self.body_height))
            .gap(px(SPACE))
            .child(tabs)
            .children(header)
            .children(actions)
            .child(list)
            .child(self.nas_footer(cx))
    }

    fn nas_share_row(&self, i: usize, cx: &mut Context<Self>) -> Stateful<Div> {
        let share = self.disks.nas.shares[i].clone();
        let (status, label) = share_label(&share);
        let color = if share.root.is_some() { TEAL } else { QUIET };
        let address = Location {
            relative: share.relative.clone(),
            share: share.clone(),
            offset: 0,
        }
        .label();
        let title = column()
            .gap(px(2.))
            .flex_1()
            .min_w_0()
            .child(strong(share.name.clone(), 15.).truncate())
            .child(text(address, 13., QUIET).truncate());
        action(("nas-share", i), cx, move |h, _, cx| {
            if !h.disks.nas.busy() {
                h.nas_enter(share.clone(), cx);
            }
        })
        .h(px(SHARE_ROW))
        .flex_shrink_0()
        .px(px(8.))
        .gap(px(12.))
        .hover(|s| s.bg(rgb(0xe5f4f1)))
        .child(icon("server", 18., TEAL))
        .child(title)
        .child(status_indicator(status, color))
        .child(text(format!("{label} ›"), 14., TEAL).flex_shrink_0())
    }

    fn nas_threads(&self, cx: &mut Context<Self>) -> Div {
        let mut controls = row()
            .gap(px(3.))
            .flex_shrink_0()
            .child(text("线程", 13., QUIET).mr(px(3.)));
        for n in [1usize, 2, 4, 8] {
            let active = self.disks.nas.threads() == n;
            controls = controls.child(
                action(("nas-workers", n), cx, move |h, _, _| {
                    if !h.disks.nas.busy() {
                        h.disks.nas.workers = Some(n);
                    }
                })
                .w(px(28.))
                .h(px(30.))
                .bg(rgb(if active { TEAL } else { 0xe3f3f0 }))
                .child(text(
                    n.to_string(),
                    14.,
                    if active { WHITE } else { TEAL },
                )),
            );
        }
        controls
    }

    fn nas_actions(&self, page: Page, cx: &mut Context<Self>) -> Div {
        let state = &self.disks.nas;
        let mut actions = row().h(px(TOOLBAR)).flex_shrink_0().gap(px(6.));
        if page.start < page.end {
            let all = (page.start..page.end).all(|i| state.selected.contains(&i));
            actions = actions.child(button(
                "nas-select-page",
                if all { "取消本页" } else { "全选本页" },
                cx,
                move |h, _, _| {
                    let state = &mut h.disks.nas;
                    if state.busy() || page.end > state.entries.len() {
                        return;
                    }
                    for i in page.start..page.end {
                        if all {
                            state.selected.remove(&i);
                        } else {
                            state.selected.insert(i);
                        }
                    }
                },
            ));
        }
        let count = state.selected.len();
        if count > 0 {
            actions = actions.child(button("nas-clear", "清空", cx, |h, _, _| {
                if !h.disks.nas.busy() {
                    h.disks.nas.selected.clear();
                }
            }));
        }
        actions = actions
            .child(spacer())
            .child(button("nas-send-files", "上传文件", cx, |h, _, cx| {
                h.choose_nas(true, false, cx)
            }))
            .child(button("nas-send-folder", "上传目录", cx, |h, _, cx| {
                h.choose_nas(true, true, cx)
            }));
        if count > 0 {
            actions.child(primary(
                "nas-download",
                format!("下载 {count}"),
                cx,
                |h, _, cx| h.choose_nas(false, false, cx),
            ))
        } else {
            actions.child(text("下载", 14., QUIET).px(px(19.)).opacity(0.65))
        }
    }

    fn nas_file_row(&self, i: usize, loc: &Location, cx: &mut Context<Self>) -> Div {
        let state = &self.disks.nas;
        let entry = &state.entries[i];
        let selected = state.selected.contains(&i);
        let info = row()
            .flex_1()
            .min_w_0()
            .gap(px(8.))
            .child(icon(
                if entry.folder { "inbox" } else { "clipboard" },
                17.,
                if entry.folder { TEAL } else { QUIET },
            ))
            .child(
                text(entry.name.to_string_lossy().into_owned(), 14., INK)
                    .min_w_0()
                    .flex_1()
                    .truncate(),
            )
            .when(entry.folder, |r| r.child(text("›", 16., TEAL)));
        let item = row()
            .h(px(ROW))
            .flex_shrink_0()
            .rounded(px(8.))
            .pr(px(8.))
            .when(selected, |r| r.bg(rgb(0xe5f4f1)));
        if state.busy() {
            return item.pl(px(32.)).child(info);
        }
        let check = row()
            .size(px(17.))
            .rounded(px(4.))
            .justify_center()
            .border_1()
            .border_color(rgb(if selected { TEAL } else { 0x9babb2 }))
            .bg(rgb(if selected { TEAL } else { WHITE }))
            .when(selected, |r| r.child(text("✓", 13., WHITE)));
        let next = entry.folder.then(|| {
            let mut next = loc.clone();
            next.relative.push(&entry.name);
            next.offset = 0;
            next
        });
        // The checkbox and folder are siblings so selecting a folder cannot navigate into it.
        item.child(
            action(("nas-check", i), cx, move |h, _, _| {
                h.disks.nas.toggle_nas_entry(i)
            })
            .w(px(32.))
            .h(px(ROW))
            .hover(|s| s.bg(rgb(0xcce9e4)))
            .child(check),
        )
        .child(
            action(("nas-entry", i), cx, move |h, _, cx| {
                if h.disks.nas.busy() {
                    return;
                }
                if next.is_some() {
                    h.nas_go(next.clone(), true, cx);
                } else {
                    h.disks.nas.toggle_nas_entry(i);
                }
            })
            .h(px(ROW))
            .flex_1()
            .min_w_0()
            .hover(|s| s.bg(rgb(0xe5f4f1)))
            .child(info),
        )
    }

    fn nas_footer(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.disks.nas;
        if state.busy() {
            return self.nas_task_bar(cx);
        }
        let mut bar = status_bar();
        let (message, color) = if !state.error.is_empty() {
            (state.error.clone(), WARN)
        } else if let Some(result) = &state.outcome {
            match result {
                Ok(msg) => (msg.clone(), TEAL),
                Err(msg) => (msg.clone(), WARN),
            }
        } else if state.location.is_some() {
            if state.reading.is_some() {
                return bar;
            }
            return bar
                .child(status_indicator(
                    format!("{} 项", state.entries.len()),
                    TEAL,
                ))
                .when(state.skipped != 0, |b| {
                    b.child(text(format!("已跳过 {} 项", state.skipped), 13., QUIET))
                })
                .child(spacer())
                .child(text("勾选下载 · 点击目录进入", 13., QUIET));
        } else {
            return bar.child(text("共享由系统登录，LANHub 不保存 SMB 密码", 13., QUIET));
        };
        bar = bar.child(
            action("nas-show-result", cx, {
                let detail = message.clone();
                move |h, _, _| h.note = detail.clone()
            })
            .justify_start()
            .flex_1()
            .min_w_0()
            .child(text(message, 13., color).truncate())
            .child(text("›", 14., color)),
        );
        if state.error.is_empty() {
            if let Some(path) = state.last_directory.clone() {
                bar = bar.child(button(
                    "nas-result-dir",
                    "打开目录",
                    cx,
                    move |_, _, cx| {
                        let path = path.clone();
                        let check = cx.background_spawn(async move {
                            fs::symlink_metadata(&path)
                                .is_ok_and(|m| m.is_dir() && !link(&m))
                                .then_some(path)
                        });
                        cx.spawn(async move |this, cx| {
                            let directory = check.await;
                            let _ = this.update(cx, |h, cx| {
                                if let Some(dir) = directory {
                                    cx.open_with_system(&dir);
                                } else {
                                    h.note = "下载目录已移动或不可用。".into();
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    },
                ));
            }
            bar = bar.child(button("nas-dismiss", "关闭", cx, |h, _, _| {
                h.disks.nas.outcome = None;
                h.disks.nas.last_directory = None;
            }));
        }
        bar
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_actions_follow_mount_availability() {
        let mut share = Share {
            name: "Company".into(),
            source: "//nas".into(),
            root: None,
            uri: "smb://nas/".into(),
            relative: PathBuf::new(),
            server_open: true,
        };
        assert_eq!(share_label(&share), ("服务器", "浏览共享"));
        share.source.push_str("/docs");
        assert_eq!(share_label(&share), ("系统已连接", "打开"));
        share.server_open = false;
        assert_eq!(share_label(&share), ("书签 · 未挂载", "连接"));
        share.root = Some("private-mount,user=account".into());
        assert_eq!(share_label(&share), ("已挂载", "进入"));
        share.relative = "研发".into();
        assert_eq!(share_label(&share), ("书签 · 已挂载", "进入"));
        let loc = Location {
            relative: share.relative.clone(),
            share,
            offset: 0,
        };
        assert_eq!(loc.label(), "//nas/docs/研发");
    }

    #[test]
    fn pagination_fits_narrow_windows_and_retains_the_current_item() {
        for (width, height) in [(560., 342.), (582., 366.), (844., 560.), (1660., 900.)] {
            for directory in [true, false] {
                let page = nas_rows(150, 117, directory, width, height);
                let mut used = TOOLBAR + STATUS_HEIGHT + 2. * SPACE + 2. * (INSET + 1.);
                if directory {
                    used += 2. * (TOOLBAR + SPACE) + (1 + page.size) as f32 * ROW;
                } else {
                    if width < PAGER_BREAKPOINT {
                        used += TOOLBAR + SPACE;
                    }
                    used += page.size as f32 * SHARE_ROW;
                }
                assert!(used <= height);
                assert!((page.start..page.end).contains(&117));
            }
        }
    }

    #[test]
    fn selection_spans_pages_and_locks_while_picking() {
        let mut state = State {
            entries: (0..20)
                .map(|i| Entry {
                    name: i.to_string().into(),
                    folder: i % 2 == 0,
                })
                .collect(),
            ..Default::default()
        };
        state.toggle_nas_entry(0);
        state.toggle_nas_entry(19);
        state.picker = true;
        state.toggle_nas_entry(0);
        assert_eq!(state.selected, BTreeSet::from([0, 19]));
        state.picker = false;
        state.toggle_nas_entry(0);
        assert_eq!(state.selected, BTreeSet::from([19]));
        state.clear_rows();
        assert!(state.selected.is_empty());
    }
}
