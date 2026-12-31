//! Machine-local maintenance, independent of the directory being analyzed.
use super::*;
use crate::probe;
#[cfg(target_os = "linux")]
mod conda;
mod editors;
mod platform;
mod review;
mod tools;
use review::{Action, Review, Size};
use tools::{DAYS, KINDS, Kind, Outcome, Target};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Tab {
    #[cfg_attr(target_os = "linux", default)]
    Tools,
    #[cfg_attr(not(target_os = "linux"), default)]
    Review,
    Editors,
}

impl Tab {
    fn hint(self) -> &'static str {
        match self {
            Self::Tools => "清理前逐项确认，文件不经过回收站",
            Self::Review => "当前占用仅供参考，可清理量请在对应工具中核对",
            Self::Editors => "按产品和版本统计 · 处理前请退出编辑器，保留历史和离线数据",
        }
    }
}

enum EntryUpdate {
    Tool(Kind, Result<Target, &'static str>),
    Review(Review),
}

#[derive(Default)]
pub(super) struct State {
    pub visible: bool,
    tab: Tab,
    reviews: Vec<Review>,
    web_bytes: std::collections::HashMap<String, u64>,
    executing: Option<Kind>,
    scan: Option<probe::Job>,
    rows: Vec<(Kind, Result<Target, &'static str>)>,
    anchor: usize,
    retention: Option<usize>,
    notice: Option<Result<String, String>>,
    refresh_analysis: bool,
}

impl State {
    pub(super) fn cleaning(&self) -> bool {
        self.executing.is_some()
    }

    fn period(&self) -> usize {
        self.retention.unwrap_or(1)
    }

    fn missing_authorizer(&self) -> bool {
        self.tab == Tab::Tools
            && self
                .rows
                .iter()
                .any(|(_, item)| item.as_ref().is_ok_and(|target| !target.authorized_tool))
    }

    fn status(&self) -> (String, u32) {
        if let Some(kind) = self.executing {
            return (format!("正在清理{}…", kind.name()), TEAL);
        }
        if self.scan.is_some() {
            return ("正在检测…".into(), TEAL);
        }
        match &self.notice {
            Some(Err(message)) => (message.clone(), WARNING),
            Some(Ok(message)) => (message.clone(), TEAL),
            None => (self.tab.hint().into(), QUIET),
        }
    }
}

fn page_layout(count: usize, anchor: usize, height: f32) -> (Page, f32) {
    let row_height = if height < 650. { 68. } else { 76. };
    // Card borders and padding, toolbar, footer and a small rounding allowance.
    let reserved = 38. + 44. + STATUS_HEIGHT + 12. + 4.;
    (
        Page::fit(count, anchor, height - reserved, row_height),
        row_height,
    )
}

impl Hub {
    pub(crate) fn maintenance_header(&self, header: Div, cx: &mut Context<Self>) -> Div {
        #[cfg(any(windows, test))]
        if self.analyzer.fast.as_ref().is_some_and(|s| s.pending()) {
            return header;
        }
        if self.analyzer.cleaning() || self.analyzer.picking {
            return header;
        }
        let shown = self.analyzer.maintenance.visible;
        header.child(
            button(
                "maintenance",
                if shown {
                    "‹ 返回分析"
                } else {
                    "系统清理"
                },
                cx,
                move |h, _, cx| {
                    if shown {
                        h.close_maintenance(cx);
                    } else {
                        h.analyzer.dismiss_menu();
                        h.analyzer.maintenance.visible = true;
                        h.inspect_tools(cx);
                    }
                },
            )
            .ml(px(8.)),
        )
    }

    pub(super) fn close_maintenance(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.analyzer.maintenance;
        if state.executing.is_some() {
            return;
        }
        state.scan = None;
        state.visible = false;
        self.analyzer.scroll.set_offset(Default::default());
        if std::mem::take(&mut state.refresh_analysis) {
            #[cfg(windows)]
            if self.analyzer.location.as_os_str().is_empty() {
                self.refresh_drives(cx);
                return;
            }
            let path = self.analyzer.location.clone();
            self.preview(if path.is_absolute() { path } else { home() }, false, cx);
        }
    }

    fn inspect_tools(&mut self, cx: &mut Context<Self>) {
        if self.analyzer.cleaning() {
            return;
        }
        self.analyzer.scroll.set_offset(Default::default());
        let state = &mut self.analyzer.maintenance;
        state.scan = None;
        let tab = state.tab;
        state.anchor = 0;
        state.rows.clear();
        state.reviews.clear();
        state.notice = None;
        let job = probe::Job::default();
        let token = job.token();
        let stop = token.clone();
        let (tx, rx) = async_channel::bounded(KINDS.len());
        let launched = thread::Builder::new()
            .name("lanhub-cleanup-preview".into())
            .spawn(move || {
                limit_priority();
                let home = home();
                if tab == Tab::Editors {
                    editors::inventory(&home, &stop, |row| {
                        let _ = tx.send_blocking(EntryUpdate::Review(row));
                    });
                    return;
                }
                if tab == Tab::Review {
                    if !home.is_absolute() || home.parent().is_none() {
                        return;
                    }
                    for rule in review::rules(&home) {
                        if stop.load(Relaxed) {
                            return;
                        }
                        if let Some(row) = rule.inspect(&stop)
                            && tx.send_blocking(EntryUpdate::Review(row)).is_err()
                        {
                            return;
                        }
                    }
                    return;
                }
                tools::inventory(&home, &stop, |kind, row| {
                    let _ = tx.send_blocking(EntryUpdate::Tool(kind, row));
                });
            });
        if launched.is_err() {
            state.notice = Some(Err("无法启动检测".into()));
            return;
        }
        state.scan = Some(job);
        cx.spawn(async move |this, cx| {
            loop {
                let event = rx.recv().await;
                let keep = this.update(cx, |h, cx| {
                    let state = &mut h.analyzer.maintenance;
                    if !state.scan.as_ref().is_some_and(|job| job.matches(&token)) {
                        return false;
                    }
                    match event {
                        Ok(EntryUpdate::Tool(k, v)) => state.rows.push((k, v)),
                        Ok(EntryUpdate::Review(mut row)) => {
                            if row.rule.action == Action::WebStorage
                                && let Size::Measured(total) = row.size
                                && let Some(old) =
                                    state.web_bytes.insert(row.rule.name.clone(), total)
                                && old != total
                            {
                                let trend = if total > old { "增加" } else { "减少" };
                                row.rule.hint = format!(
                                    "{trend} {} · {}",
                                    amount(total.abs_diff(old)),
                                    row.rule.hint
                                );
                            }
                            state.reviews.push(row);
                        }
                        Err(_) => state.scan = None,
                    }
                    cx.notify();
                    state.scan.is_some()
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    fn confirm_tool(&mut self, target: Target, period: usize, cx: &mut Context<Self>) {
        if self.analyzer.cleaning() || self.analyzer.maintenance.scan.is_some() {
            return;
        }
        let kind = target.kind;
        let path = if kind == Kind::Journal {
            "/var/log/journal/（本机）".into()
        } else {
            readable(&target.path)
        };
        self.confirm_box = Some(Confirm {
            title: if kind == Kind::Journal {
                format!("清理 {} 天前的归档日志？", DAYS[period])
            } else {
                format!("清理{}？", kind.name())
            },
            message: format!(
                "{}\n\n{path}\n{}\n\n约 {} · 由工具永久清理，不经过回收站。",
                kind.impact(),
                target.description(period),
                amount(target.sizes[period])
            ),
            destructive: true,
            accept: Box::new(move |h, cx| h.execute_tool(target, period, cx)),
        });
        cx.notify();
    }

    fn execute_tool(&mut self, target: Target, period: usize, cx: &mut Context<Self>) {
        let state = &mut self.analyzer;
        if state.cleaning()
            || !state.maintenance.visible
            || state.maintenance.tab != Tab::Tools
            || state.maintenance.scan.is_some()
        {
            return;
        }
        let kind = target.kind;
        let before = target.sizes[period];
        let (tx, rx) = async_channel::bounded(1);
        let launched = thread::Builder::new()
            .name("lanhub-cleanup-tool".into())
            .spawn(move || {
                let home = home();
                let result = target.execute(&home, period);
                let after = match result {
                    Outcome::NotRun(_) => Ok(Some(target)),
                    Outcome::Ran(_) => {
                        // A failed native command can still have removed some entries.
                        usage_cache::clear();
                        tools::inspect(kind, &home, &AtomicBool::new(false))
                    }
                };
                let _ = tx.try_send((result, after));
            });
        if launched.is_err() {
            state.maintenance.notice = Some(Err("无法启动清理".into()));
            return;
        }
        let interrupted = state.job.is_some();
        if interrupted {
            state.cancel_scan();
        }
        state.maintenance.executing = Some(kind);
        state.maintenance.notice = None;
        cx.spawn(async move |this, cx| {
            let (result, after) = rx
                .recv()
                .await
                .unwrap_or((Outcome::Ran(Err("清理进程异常退出")), Err("请刷新")));
            let _ = this.update(cx, |h, cx| {
                let state = &mut h.analyzer;
                state.maintenance.executing = None;
                let result = match result {
                    Outcome::NotRun(reason) => {
                        state.maintenance.notice = Some(Err(format!("{} · {reason}", kind.name())));
                        if interrupted {
                            h.analyze_visible_directory(cx);
                        }
                        cx.notify();
                        return;
                    }
                    Outcome::Ran(result) => result,
                };
                #[cfg(windows)]
                if state.fast.take().is_some() || state.snapshot.is_none() {
                    state.location.clear();
                }
                state.discard_measurements();
                let panel = &mut state.maintenance;
                panel.refresh_analysis = true;
                panel.notice = Some(match (result, &after) {
                    (Err(error), _) => Err(format!("{} · {error}", kind.name())),
                    (Ok(()), Err(_)) => Err(format!("{}已清理，未能复测", kind.name())),
                    (Ok(()), Ok(row)) => {
                        let remaining = row.as_ref().map_or(0, |t| t.sizes[period]);
                        let delta = before.saturating_sub(remaining);
                        Ok(format!("{} · 估算占用减少 {}", kind.name(), amount(delta)))
                    }
                });
                if let Some(i) = panel.rows.iter().position(|r| r.0 == kind) {
                    if let Some(row) = after.transpose() {
                        panel.rows[i].1 = row;
                    } else {
                        let _ = panel.rows.remove(i);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn maintenance_page(&self, cx: &mut Context<Self>) -> Div {
        let panel = &self.analyzer.maintenance;
        let busy = panel.executing.is_some() || panel.scan.is_some();
        let reviewing = panel.tab != Tab::Tools;
        let count = if reviewing {
            panel.reviews.len()
        } else {
            panel.rows.len()
        };
        let (page, row_height) = page_layout(count, panel.anchor, self.body_height);
        let pager = self.disk_pager(page, count, cx, |h, anchor| {
            h.analyzer.maintenance.anchor = anchor;
            h.analyzer.scroll.set_offset(Default::default());
        });
        let compact = self.body_width < 680.;
        let mut card = surface().child(
            row()
                .gap(px(if compact { 6. } else { 10. }))
                .mb(px(8.))
                .h(px(36.))
                .children(
                    [
                        (Tab::Tools, "工具清理"),
                        (Tab::Review, "建议检查"),
                        (Tab::Editors, "编辑器"),
                    ]
                    .into_iter()
                    .map(|(tab, label)| {
                        let active = tab == panel.tab;
                        action(("maintenance-tab", tab as usize), cx, move |h, _, cx| {
                            let panel = &mut h.analyzer.maintenance;
                            if !panel.cleaning() && panel.tab != tab {
                                panel.tab = tab;
                                h.inspect_tools(cx);
                            }
                        })
                        .px(px(if compact { 7. } else { 11. }))
                        .h(px(33.))
                        .when(active, |v| v.bg(rgb(TEAL)).hover(|v| v.bg(rgb(TEAL))))
                        .child(text(
                            label,
                            14.,
                            if active { WHITE } else { INK },
                        ))
                    }),
                )
                .child(spacer())
                .when(!busy, |r| {
                    r.child(refresh_button(cx, |h, _, cx| h.inspect_tools(cx)))
                })
                .children(pager),
        );
        if reviewing {
            if count == 0 && !busy && panel.notice.is_none() {
                card = card.child(text("未发现需要检查的项目。", 14., QUIET));
            }
            for (i, item) in panel.reviews[page.start..page.end].iter().enumerate() {
                card = card.child(review_row(page.start + i, item, row_height, cx));
            }
            return self.maintenance_layout(card, cx);
        }
        if count == 0 && !busy && panel.notice.is_none() {
            card = card.child(text("未发现支持的本机缓存或日志。", 14., QUIET));
        }
        for (kind, entry) in &panel.rows[page.start..page.end] {
            let mut line = row()
                .gap(px(8.))
                .h(px(row_height))
                .flex_shrink_0()
                .border_t_1()
                .border_color(rgb(BORDER));
            let mut title = row().gap(px(8.)).child(strong(kind.name(), 15.));
            let period = panel.period();
            if *kind == Kind::Journal && entry.is_ok() {
                title = title.child(text("保留", 13., QUIET));
                for (index, days) in DAYS.iter().enumerate() {
                    let selected = index == period;
                    title = title.child(
                        action(("retention", index), cx, move |h, _, _| {
                            if h.analyzer.maintenance.executing.is_none() {
                                h.analyzer.maintenance.retention = Some(index);
                            }
                        })
                        .px(px(7.))
                        .h(px(26.))
                        .when(selected, |d| d.bg(rgb(0xe3f3f0)))
                        .child(text(
                            format!("{days} 天"),
                            13.,
                            if selected { TEAL } else { QUIET },
                        )),
                    );
                }
            }
            let (hint, color) = match entry {
                Err(msg) => (*msg, WARNING),
                Ok(_) if *kind == Kind::Packages => (kind.impact(), WARNING),
                Ok(_) => (kind.impact(), QUIET),
            };
            line = line.child(
                column()
                    .min_w_0()
                    .flex_1()
                    .gap(px(4.))
                    .child(title)
                    .child(text(hint, 13., color).truncate()),
            );
            if let Ok(target) = entry {
                let bytes = target.sizes[period];
                let size = match kind {
                    Kind::Journal | Kind::Apt if bytes > 0 => format!("约 {}", amount(bytes)),
                    _ => amount(bytes),
                };
                line = line.child(strong(size, 14.));
                let action = if busy || bytes == 0 || !target.authorized_tool {
                    div().w(px(68.)).text_center().child(text(
                        if bytes == 0 {
                            "无需清理"
                        } else if !target.authorized_tool {
                            "不可用"
                        } else {
                            "—"
                        },
                        13.,
                        QUIET,
                    ))
                } else {
                    let target = target.clone();
                    div().child(button(
                        ("clean-tool", *kind as usize),
                        "清理…",
                        cx,
                        move |h, _, cx| {
                            h.confirm_tool(target.clone(), period, cx);
                        },
                    ))
                };
                line = line.child(action);
            }
            card = card.child(line);
        }
        self.maintenance_layout(card, cx)
    }

    fn maintenance_layout(&self, card: Div, cx: &mut Context<Self>) -> Div {
        let panel = &self.analyzer.maintenance;
        let missing = panel.missing_authorizer();
        let (message, color) = panel.status();
        let footer = status_bar()
            .when(missing, |bar| {
                bar.child(status_indicator("缺少 pkexec", WARNING))
            })
            .child(text(message, 13., color).min_w_0().flex_1().truncate())
            .when(missing || panel.notice.is_some(), |bar| {
                bar.child(
                    action("clean-help", cx, |h, _, cx| {
                        h.begin("cleanhelp-系统清理说明", cx)
                    })
                    .h(px(30.))
                    .px(px(6.))
                    .flex_shrink_0()
                    .child(text(
                        if missing {
                            "授权说明 ›"
                        } else {
                            "详情 ›"
                        },
                        13.,
                        TEAL,
                    )),
                )
            });
        #[cfg(windows)]
        let footer = footer.when(panel.tab == Tab::Review, |bar| {
            bar.child(button("storage", "系统存储", cx, |_, _, cx| {
                cx.open_url("ms-settings:storagesense")
            }))
            .child(button("storage-sense", "存储感知", cx, |_, _, cx| {
                cx.open_url("ms-settings:storagepolicies")
            }))
        });
        #[cfg(target_os = "macos")]
        let footer = footer.when(panel.tab == Tab::Review, |bar| {
            bar.child(button(
                "storage",
                "系统存储与备份",
                cx,
                |_, _, cx| cx.open_url(STORAGE_URL),
            ))
        });
        column()
            .h(px(self.body_height))
            .gap(px(12.))
            .child(column().flex_1().min_h_0().child(card))
            .child(footer)
    }

    pub(crate) fn maintenance_status_details(&self, cx: &mut Context<Self>) -> Div {
        let panel = &self.analyzer.maintenance;
        let (message, color) = panel.status();
        let mut details = column().gap(px(12.)).child(text(message, 14., color));
        if panel.missing_authorizer() {
            const INSTALL: &str = "sudo apt install pkexec";
            details = details.child(
                surface().gap(px(10.))
                    .child(strong("缺少系统授权工具 pkexec", 15.))
                    .child(text("清理系统日志和 APT 下载缓存需要管理员授权。用户缓存仍可单独清理。", 14., INK))
                    .child(text("Ubuntu 可在终端执行以下命令。其他发行版请管理员安装提供 /usr/bin/pkexec 的软件包。安装后重新检测。", 14., INK))
                    .child(row().gap(px(8.))
                        .child(strong(INSTALL, 14.).flex_1())
                        .child(button("copy-pkexec", "复制命令", cx, |h, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(INSTALL.into()));
                            h.note = "已复制安装命令".into();
                        }))),
            );
        }
        if panel.scan.is_none() && !panel.cleaning() {
            details = details.child(row().justify_end().child(button(
                "clean-recheck",
                "重新检测",
                cx,
                |h, _, cx| {
                    h.close(cx);
                    h.inspect_tools(cx);
                },
            )));
        }
        details
    }
}

#[cfg(windows)]
const STORAGE_URL: &str = "ms-settings:storagerecommendations";
#[cfg(target_os = "macos")]
const STORAGE_URL: &str = "x-apple.systempreferences:com.apple.settings.Storage";

#[cfg(windows)]
fn open_cleanmgr() -> io::Result<()> {
    use std::path::{Component, Prefix};
    use std::process::Command;
    let system = PathBuf::from(env::var_os("SystemRoot").unwrap_or_default());
    let Some(Component::Prefix(prefix)) = system.components().next() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if !system.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // /d chooses the system volume and leaves the category selection to the user.
    let bin = system.join("System32");
    let mut child = Command::new(bin.join("cleanmgr.exe"))
        .current_dir(bin)
        .env_remove("LANHUB_PORT")
        .env_remove("LANHUB_TOKEN")
        .args(["/d", &char::from(letter).to_string()])
        .spawn()?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn review_row(i: usize, item: &Review, height: f32, cx: &mut Context<Hub>) -> Div {
    let rule = &item.rule;
    let size = match item.size {
        Size::Measured(n) => amount(n),
        Size::Partial(n) if n > 0 => format!("部分 {}", amount(n)),
        Size::Partial(_) | Size::Restricted => "读取受限".into(),
        Size::Large => "未完整统计".into(),
    };
    let line = row()
        .h(px(height))
        .gap(px(10.))
        .flex_shrink_0()
        .border_t_1()
        .border_color(rgb(BORDER))
        .child(
            column()
                .flex_1()
                .min_w_0()
                .gap(px(4.))
                .child(strong(rule.name.clone(), 15.).truncate())
                .child(text(rule.hint.clone(), 13., QUIET).truncate()),
        )
        .child(strong(size, 14.));
    let id = ("review-action", i);
    let control = match rule.action {
        Action::Info => None,
        Action::Reveal | Action::WebStorage if matches!(item.size, Size::Restricted) => None,
        Action::Reveal | Action::WebStorage => {
            let path = rule.path.clone();
            Some(button(id, "定位", cx, move |_, _, cx| {
                cx.reveal_path(&path)
            }))
        }
        #[cfg(any(windows, target_os = "macos"))]
        Action::Storage => Some(button(id, "系统设置", cx, |_, _, cx| {
            cx.open_url(STORAGE_URL)
        })),
        #[cfg(windows)]
        Action::Cleanmgr => Some(button(id, "磁盘清理", cx, |h, _, cx| {
            if open_cleanmgr().is_err() {
                h.analyzer.maintenance.notice =
                    Some(Err("无法启动磁盘清理，请打开系统存储".into()));
                cx.notify();
            }
        })),
    };
    line.child(row().w(px(90.)).justify_end().children(control))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footer_always_fits_with_rows_and_preserves_resize_anchor() {
        for height in [360., 460., 585., 649., 650., 860., 1040.] {
            let (page, stride) = page_layout(45, 21, height);
            assert!((page.start..page.end).contains(&21));
            assert!(38. + 44. + page.size as f32 * stride + 12. + STATUS_HEIGHT <= height);
            assert_eq!(page_layout(0, 21, height).0.start, 0);
            assert_eq!(page_layout(3, 21, height).0.end, 3);
        }
    }

    #[test]
    fn progress_precedes_results_and_permission_errors_are_not_missing_tools() {
        let mut state = State {
            tab: Tab::Tools,
            rows: vec![(Kind::Journal, Err("无法读取"))],
            notice: Some(Err("无法启动清理".into())),
            ..State::default()
        };
        assert!(!state.missing_authorizer());
        assert_eq!(state.status(), ("无法启动清理".into(), WARNING));
        state.executing = Some(Kind::Npm);
        assert!(state.status().0.contains(Kind::Npm.name()));
        state.executing = None;
        state.notice = Some(Ok("已完成".into()));
        assert_eq!(state.status(), ("已完成".into(), TEAL));
        state.notice = None;
        state.tab = Tab::Editors;
        assert!(state.status().0.contains("退出编辑器"));
    }
}
