//! Remote home browser. Only completed snapshots are cached. Trash requests
//! are bound to the specific mount, SSH endpoint, directory and selected inode.
use super::*;
use gpui::NavigationDirection;
use std::collections::VecDeque;

#[derive(Default, Clone, PartialEq, Eq)]
struct Cursor {
    relative: String,
    anchor: usize,
}

#[derive(Default)]
pub(super) struct State {
    cursor: Cursor,
    trail: crate::navigation::Trail<Cursor>,
    cache: VecDeque<(Instant, space::Home)>,
    cached: bool,
    started: Option<Instant>,
    elapsed: Option<Duration>,
    endpoint: Option<space::Endpoint>,
    moving: Option<space::Job>,
    message: Option<space::Reply<String>>,
}

impl State {
    pub(super) fn moving(&self) -> bool {
        self.moving.is_some()
    }
    fn save(&mut self, home: space::Home) {
        if home.pending || home.partial || home.endpoint.is_none() || home.entries.len() > 4096 {
            return;
        }
        self.cache.retain(|(_, old)| old.relative != home.relative);
        if self.cache.len() >= 8 {
            self.cache.pop_front();
        }
        self.cache.push_back((Instant::now(), home));
    }
    fn lookup(&mut self) -> Option<space::Home> {
        self.cache
            .retain(|(at, _)| at.elapsed() < Duration::from_secs(120));
        let (_, home) = self.cache.iter().find(|(_, home)| {
            home.relative == self.cursor.relative && home.endpoint == self.endpoint
        })?;
        Some(home.clone())
    }
}

fn inspect(entry: &Value) -> Value {
    json!({"source":entry["source"],"target":entry["target"],"instance":entry["instance"]})
}

fn parent(relative: &str) -> &str {
    relative.rsplit_once('/').map_or("", |(p, _)| p)
}

impl Hub {
    pub(crate) fn remote_moving(&self) -> bool {
        self.disks.remote.moving()
    }

    pub(super) fn analyze_home(&mut self, entry: &Value, cx: &mut Context<Self>) {
        if self.remote_moving() || self.disks.analysis_alias(entry).is_none() {
            return;
        }
        self.disks.discard_report();
        self.disks.scan_instance = s(&entry["instance"]);
        self.request_layer(Cursor::default(), false, true, cx);
        self.display_disk_view(DiskView::Report, cx);
    }

    pub(super) fn report_navigation(
        &mut self,
        direction: NavigationDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.remote_moving() {
            return true;
        }
        let state = &mut self.disks.remote;
        let Some(cursor) = state.trail.step(state.cursor.clone(), direction) else {
            return false;
        };
        state.message = None;
        self.request_layer(cursor, false, false, cx);
        true
    }

    fn visit_layer(&mut self, path: String, cx: &mut Context<Self>) {
        self.request_layer(
            Cursor {
                relative: path,
                anchor: 0,
            },
            true,
            false,
            cx,
        );
    }

    fn request_layer(
        &mut self,
        cursor: Cursor,
        remember: bool,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if self.remote_moving() {
            return;
        }
        let Some((_, entry)) = self.disks.report_entry() else {
            return;
        };
        let args = inspect(entry);
        if remember {
            self.branch_navigation();
        }
        let d = &mut self.disks;
        d.scroll.set_offset(Default::default());
        d.scan = None;
        let state = &mut d.remote;
        if remember {
            state.trail.visit(state.cursor.clone());
            state.message = None;
        }
        state.cursor = cursor;
        state.elapsed = None;
        state.cached = false;
        state.started = None;
        d.report = None;
        if force {
            state.cache.clear();
        } else if let Some(snapshot) = state.lookup() {
            state.cached = true;
            d.report = Some(Ok(snapshot));
            cx.notify();
            return;
        }
        let job = space::Job::default();
        let token = job.token();
        d.scan = Some(job);
        state.started = Some(Instant::now());
        self.call("sshMountInspect", args, cx, move |h, result, cx| {
            let d = &mut h.disks;
            let Some(job) = d.scan.as_ref().filter(|job| job.matches(&token)) else {
                return;
            };
            let endpoint = result
                .and_then(space::Endpoint::checked)
                .and_then(|endpoint| {
                    if d.remote
                        .endpoint
                        .as_ref()
                        .is_some_and(|prior| prior != &endpoint)
                    {
                        Err("SSH 目标已变，请从挂载列表重新分析。".into())
                    } else {
                        Ok(endpoint)
                    }
                });
            let rx = match endpoint {
                Ok(endpoint) => {
                    d.remote.endpoint = Some(endpoint.clone());
                    space::analyze(endpoint, d.remote.cursor.relative.clone(), job)
                }
                Err(e) => {
                    d.report = Some(Err(e));
                    d.scan = None;
                    cx.notify();
                    return;
                }
            };
            cx.spawn(async move |this, cx| {
                loop {
                    let answer = rx
                        .recv()
                        .await
                        .unwrap_or_else(|_| Err("远端统计中断。".into()));
                    let pending = matches!(&answer,Ok(home) if home.pending);
                    if this
                        .update(cx, |h, cx| {
                            let d = &mut h.disks;
                            if !d.scan.as_ref().is_some_and(|j| j.matches(&token)) {
                                return false;
                            }
                            if !pending {
                                d.scan = None;
                                d.remote.elapsed = d.remote.started.take().map(|t| t.elapsed());
                                if let Ok(home) = &answer {
                                    d.remote.save(home.clone());
                                }
                            }
                            d.report = Some(answer);
                            cx.notify();
                            true
                        })
                        .ok()
                        != Some(true)
                        || !pending
                    {
                        break;
                    }
                }
            })
            .detach();
        });
        cx.notify();
    }

    fn ask_remote_trash(&mut self, item: space::RemoteEntry, cx: &mut Context<Self>) {
        let d = &self.disks;
        let (Some(Ok(home)), Some((_, entry))) = (&d.report, d.report_entry()) else {
            return;
        };
        if home.pending || d.remote.moving() || !space::trash::eligible(&home.relative, &item) {
            return;
        }
        let Some(endpoint) = home.endpoint.clone() else {
            return;
        };
        let args = inspect(entry);
        let relative = home.relative.clone();
        let root = if relative.is_empty() {
            home.path.clone()
        } else {
            let Some(root) = home.path.strip_suffix(&format!("/{relative}")) else {
                return;
            };
            root.to_owned()
        };
        let alias = d.analysis_alias(entry).unwrap_or_default();
        let kind = if item.dir {
            "整个目录及子项"
        } else {
            "文件"
        };
        let prompt = format!(
            "{alias} · {kind}\n{}/{}\n远端回收站仍占用磁盘空间，需在服务器上清空后才会释放。",
            home.path, item.name
        );
        self.confirm("移入远端回收站？", prompt, cx, move |h, cx| {
            let d = &mut h.disks;
            if d.remote.moving()
                || d.remote.cursor.relative != relative
                || d.report_entry().is_none_or(|(_, e)| inspect(e) != args)
            {
                h.note = "挂载或目录已变化，操作已取消。".into();
                return;
            }
            let job = space::Job::default();
            let token = job.token();
            d.remote.moving = Some(job);
            d.remote.message = None;
            h.call("sshMountInspect", args, cx, move |h, result, cx| {
                let state = &mut h.disks.remote;
                let Some(job) = state.moving.as_ref().filter(|j| j.matches(&token)) else {
                    return;
                };
                if result.and_then(space::Endpoint::checked).as_ref() != Ok(&endpoint) {
                    state.moving = None;
                    state.message = Some(Err("挂载或 SSH 目标已变化，未移动。".into()));
                    cx.notify();
                    return;
                }
                let rx = space::trash::move_item(endpoint, root, relative, item, job);
                cx.spawn(async move |this, cx| {
                    let reply = rx
                        .recv()
                        .await
                        .unwrap_or_else(|_| Err("操作结果未知，请刷新核对。".into()));
                    let _ = this.update(cx, |h, cx| {
                        let d = &mut h.disks;
                        if !d.remote.moving.as_ref().is_some_and(|j| j.matches(&token)) {
                            return;
                        }
                        d.remote.moving = None;
                        if d.report_entry().is_none() {
                            d.discard_report();
                            h.note = "挂载已变化，请在远端核对结果。".into();
                        } else {
                            d.remote.message =
                                Some(reply.map(|()| "已移入远端回收站，清空后释放空间".into()));
                            let current = d.remote.cursor.clone();
                            h.request_layer(current, false, true, cx);
                        }
                        cx.notify();
                    });
                })
                .detach();
            });
        });
    }
}

impl Hub {
    pub(super) fn report_page(&self, mut tabs: Div, cx: &mut Context<Self>) -> Div {
        let d = &self.disks;
        let state = &d.remote;
        let busy = state.moving();
        let alias = d
            .report_entry()
            .and_then(|(_, entry)| d.analysis_alias(entry))
            .unwrap_or("远程主机");
        let mut list = column()
            .id("remote-summary")
            .track_scroll(&d.scroll)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if !busy {
            if d.scan.is_some() {
                tabs = tabs.child(button("cancel-layer", "取消分析", cx, |h, _, _| {
                    h.disks.scan = None;
                    h.disks.report = Some(Err("已取消分析".into()));
                }));
            } else {
                tabs = tabs.child(refresh_button(cx, |h, _, cx| {
                    h.disks.remote.message = None;
                    h.request_layer(h.disks.remote.cursor.clone(), false, true, cx);
                }));
            }
            tabs = tabs.child(button("fold-home", "收起", cx, |h, _, cx| {
                h.display_disk_view(DiskView::Mounted, cx)
            }));
        }
        let mut footer = status_bar();
        let up = !state.cursor.relative.is_empty();
        let mut panel = surface().py(px(8.));
        let mut message = format!("{alias} · 正在读取远端目录…");
        let mut color = TEAL;
        match &d.report {
            Some(Ok(home)) if home.endpoint.is_some() => {
                let page = Page::fit(
                    home.entries.len(),
                    state.cursor.anchor,
                    self.body_height
                        - TOOLBAR
                        - STATUS_HEIGHT
                        - 2. * GAP
                        - 62.
                        - if up { 44. } else { 0. },
                    42.,
                );
                let title = if home.pending {
                    format!("{alias} · {}", home.path)
                } else {
                    format!("{alias} · {}   ·   {}", home.path, size_label(home.total))
                };
                panel = panel.child(
                    row()
                        .h(px(44.))
                        .gap(px(8.))
                        .child(icon("server", 19., TEAL))
                        .child(strong(title, 15.).flex_1().min_w_0().truncate())
                        .children(self.disk_pager(page, home.entries.len(), cx, |h, offset| {
                            h.disks.remote.cursor.anchor = offset;
                            h.disks.scroll.set_offset(Default::default());
                        })),
                );
                if up && !busy {
                    let path = parent(&state.cursor.relative).to_owned();
                    panel = panel.child(parent_row("remote-parent", cx, move |h, _, cx| {
                        h.visit_layer(path.clone(), cx)
                    }));
                }
                if home.entries.is_empty() {
                    panel = panel.child(text("没有可显示的文件或目录", 14., QUIET));
                }
                for (i, item) in home
                    .entries
                    .iter()
                    .enumerate()
                    .take(page.end)
                    .skip(page.start)
                {
                    let mut line = row()
                        .h(px(42.))
                        .gap(px(10.))
                        .border_t_1()
                        .border_color(rgb(BORDER));
                    if item.dir && !busy {
                        let target = if home.relative.is_empty() {
                            item.name.clone()
                        } else {
                            format!("{}/{}", home.relative, item.name)
                        };
                        line = line.child(
                            action(("layer", i), cx, move |h, _, cx| {
                                h.visit_layer(target.clone(), cx)
                            })
                            .h_full()
                            .flex_1()
                            .min_w_0()
                            .px(px(4.))
                            .hover(|s| s.bg(rgb(0xe5f4f1)))
                            .child(icon("folder", 17., TEAL))
                            .child(
                                text(item.name.clone(), 14., INK)
                                    .flex_1()
                                    .min_w_0()
                                    .truncate(),
                            )
                            .child(text("›", 15., TEAL)),
                        );
                    } else {
                        line = line.child(
                            row()
                                .px(px(4.))
                                .flex_1()
                                .min_w_0()
                                .gap(px(8.))
                                .child(icon(
                                    if item.dir { "folder" } else { "clipboard" },
                                    17.,
                                    QUIET,
                                ))
                                .child(
                                    text(item.name.clone(), 14., INK)
                                        .flex_1()
                                        .min_w_0()
                                        .truncate(),
                                ),
                        );
                    }
                    let waiting = home.pending && item.dir;
                    if self.body_width > 620. && !home.pending {
                        let fraction = (item.bytes as f32 / home.total.max(1) as f32).min(1.);
                        line = line.child(
                            div()
                                .w(gpui::relative(0.23))
                                .h(px(5.))
                                .rounded_full()
                                .bg(rgb(0xd8e7e7))
                                .child(
                                    div()
                                        .w(gpui::relative(fraction))
                                        .h_full()
                                        .rounded_full()
                                        .bg(rgb(TEAL)),
                                ),
                        );
                    }
                    line = line.child(
                        text(
                            if waiting {
                                "…".to_owned()
                            } else {
                                size_label(item.bytes)
                            },
                            13.,
                            TEAL,
                        )
                        .w(px(82.))
                        .text_right(),
                    );
                    let slot = row().w(px(110.)).justify_end();
                    let slot = if !busy
                        && !home.pending
                        && space::trash::eligible(&home.relative, item)
                    {
                        let selected = item.clone();
                        slot.child(
                            action(("remote-trash", i), cx, move |h, _, cx| {
                                h.ask_remote_trash(selected.clone(), cx)
                            })
                            .h(px(32.))
                            .px(px(8.))
                            .hover(|s| s.bg(rgb(0xffebe6)))
                            .child(text("移入回收站", 13., WARN)),
                        )
                    } else if !busy && !home.pending {
                        slot.child(text("受保护", 13., QUIET).px(px(8.)))
                    } else {
                        slot
                    };
                    panel = panel.child(line.child(slot));
                }
                let phase = if home.pending {
                    "远端统计中 · 可直接进入目录".into()
                } else if state.cached {
                    "缓存 · 刷新可重新统计".into()
                } else {
                    format!(
                        "远端统计 {:.2} 秒",
                        state.elapsed.unwrap_or_default().as_secs_f32()
                    )
                };
                message = format!("{} 项 · {phase}", home.entries.len());
                if home.partial {
                    message.push_str(" · 部分项目未统计");
                    color = WARN;
                } else if !home.pending && self.body_width > 580. {
                    message.push_str(" · 移入远端回收站后仍占用空间");
                }
            }
            Some(Ok(home)) => {
                message = format!("{alias} · 只读报告");
                panel = panel.child(home_summary(home));
            }
            other => {
                if up && !busy {
                    let path = parent(&state.cursor.relative).to_owned();
                    panel = panel.child(parent_row("remote-retry-up", cx, move |h, _, cx| {
                        h.visit_layer(path.clone(), cx)
                    }));
                }
                if let Some(Err(e)) = other {
                    message = format!("{alias} · 统计未完成");
                    color = WARN;
                    panel = panel.child(text(e.clone(), 14., WARN));
                } else {
                    panel = panel.child(strong(
                        format!("{alias} · ~/{}", state.cursor.relative),
                        15.,
                    ));
                }
            }
        }
        if busy {
            message = "正在核对远端文件并移入回收站…".into();
        } else if let Some(info) = &state.message {
            match info {
                Ok(ok) => message = ok.clone(),
                Err(error) => {
                    message = error.clone();
                    color = WARN;
                }
            }
        }
        footer = footer.child(text(message, 13., color).flex_1().min_w_0().truncate());
        list = list.child(panel);
        column()
            .h(px(self.body_height))
            .gap(px(GAP))
            .child(tabs)
            .child(list)
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn child_navigation_stops_at_home() {
        assert_eq!(parent("workspace/team/project"), "workspace/team");
        assert_eq!(parent("workspace"), "");
        assert_eq!(parent(""), "");
    }

    #[test]
    #[ignore = "requires a configured SSH Linux endpoint"]
    fn live_remote_scan() {
        let ep = space::Endpoint::checked(
            serde_json::from_str(&std::env::var("LANHUB_TEST_ENDPOINT").unwrap()).unwrap(),
        )
        .unwrap();
        let job = space::Job::default();
        let start = Instant::now();
        let rx = space::analyze(ep, String::new(), &job);
        let first = rx.recv_blocking().unwrap().unwrap();
        assert!(first.pending);
        eprintln!(
            "preview {:?}, {} names",
            start.elapsed(),
            first.entries.len()
        );
        let home = rx.recv_blocking().unwrap().unwrap();
        assert!(!home.pending && home.total > 0);
        eprintln!(
            "total {:?}, {} bytes, partial={}",
            start.elapsed(),
            home.total,
            home.partial
        );
        let mut state = State {
            endpoint: home.endpoint.clone(),
            ..State::default()
        };
        state.save(home);
        if !state.cache.is_empty() {
            assert!(state.lookup().is_some());
            state.endpoint = None;
            assert!(state.lookup().is_none());
        }
    }
}
