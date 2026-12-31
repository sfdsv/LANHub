//! A bounded projection of the tray snapshot. A search must never change the
//! stored receipt index used by Open and Reveal.
use super::*;
use crate::navigation::Trail;
use crate::pagination::Page;
use gpui::{ClipboardItem, NavigationDirection};

const SEARCH: &str = "search-tasks";
// Includes the 9 px gap between children within each card.
const PATH_ROW: f32 = 59.;
const PATH_NAV: f32 = 43.;

#[derive(Default)]
pub(super) struct TaskView {
    query: String,
    position: Position,
    trail: Trail<Position>,
    deciding: Option<String>,
}

// Only navigation state is replayable. Transfers, recovery decisions and the
// current search input stay live when moving between views.
#[derive(Clone, Default, Eq, PartialEq)]
struct Position {
    filter: usize,
    // Item offsets keep the same task and receipt in view across resizes.
    anchor: usize,
    path_anchor: Option<(String, usize)>,
    device: Option<(String, String)>,
}

fn items(data: &Value) -> &[Value] {
    data.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn pending(t: &Value) -> bool {
    matches!(t["state"].as_str(), Some("传输中" | "已暂停" | "排队中"))
}

fn recovery(t: &Value) -> bool {
    t.get("index").is_none() && t["recoveryId"].is_string() && t["revision"].is_string()
}

fn needs_attention(t: &Value) -> bool {
    t["state"] == "失败"
        || t["state"] == "已取消"
        || t["warning"].as_str().is_some_and(|w| !w.is_empty())
}

fn contains(value: &Value, q: &str) -> bool {
    value.as_str().is_some_and(|s| s.to_lowercase().contains(q))
}

impl Position {
    fn start(&mut self, filter: usize) {
        self.filter = filter;
        self.anchor = 0;
        self.path_anchor = None;
    }

    fn matches(&self, t: &Value) -> bool {
        if let Some((id, _)) = &self.device
            && (t["deviceId"] != *id || t["direction"] == "in")
        {
            return false;
        }
        match self.filter {
            1 => pending(t),
            2 => t["direction"] == "in",
            3 => t["direction"] != "in",
            4 => needs_attention(t),
            5 => recovery(t),
            _ => true,
        }
    }

    fn visible<'a>(&self, rows: &'a [Value], q: &str) -> Vec<TaskCard<'a>> {
        rows.iter()
            .enumerate()
            .filter_map(|(i, t)| {
                if !self.matches(t) {
                    return None;
                }
                let all = q.is_empty()
                    || [
                        "target",
                        "detail",
                        "state",
                        "warning",
                        "when",
                        "firstName",
                        "source",
                        "folder",
                    ]
                    .iter()
                    .any(|key| contains(&t[*key], q));
                let count = if all {
                    items(&t["paths"]).len()
                } else {
                    matching_paths(t, false, q).count()
                };
                (all || count > 0).then_some(TaskCard { i, t, all, count })
            })
            .collect()
    }
}

impl TaskView {
    fn search(&mut self, query: String) {
        self.query = query;
        self.position.start(self.position.filter);
        self.trail
            .retain(|p| p.anchor == 0 && p.path_anchor.is_none());
    }

    fn visit(&mut self, update: impl FnOnce(&mut Position)) -> bool {
        let previous = self.position.clone();
        update(&mut self.position);
        if self.position == previous {
            return false;
        }
        self.trail.visit(previous);
        true
    }

    fn step(&mut self, direction: NavigationDirection) -> bool {
        while let Some(next) = self.trail.step(self.position.clone(), direction) {
            if self.position != next {
                self.position = next;
                return true;
            }
        }
        false
    }
}

fn matching_paths<'a>(
    t: &'a Value,
    all: bool,
    q: &'a str,
) -> impl Iterator<Item = (usize, &'a Value)> {
    items(&t["paths"])
        .iter()
        .enumerate()
        .filter(move |(_, v)| all || contains(v, q))
}

#[derive(Clone, Copy)]
struct TaskCard<'a> {
    i: usize,
    t: &'a Value,
    all: bool,
    count: usize,
}

impl TaskCard<'_> {
    fn height(self, width: f32, recovery_actions: bool) -> f32 {
        let t = self.t;
        // Use the same vertical spacing as list(), surface() and the task header.
        let mut height = 12.
            + 38.
            + if pending(t) || t["canPause"] == true {
                34.
            } else {
                22.
            };
        if pending(t) && t["firstName"].is_string() {
            height += 29.;
        }
        if matches!(t["state"].as_str(), Some("传输中" | "已暂停")) {
            height += 15.;
        }
        // Budget for wrapped text without shaping off-screen cards.
        let label = |field: &str, prefix: f32| {
            let lines = t[field]
                .as_str()
                .unwrap_or("")
                .split('\n')
                .map(|line| {
                    let pixels = line
                        .chars()
                        .fold(prefix, |w, c| w + if c.is_ascii() { 8. } else { 14. });
                    (pixels / (width - 38.).max(1.)).ceil().max(1.)
                })
                .sum::<f32>();
            9. + lines * 19.
        };
        if recovery(t) {
            height += label("source", 54.) + label("folder", 68.);
            if recovery_actions {
                height += 44.;
            }
        }
        if t["warning"].is_string() {
            height += label("warning", 0.);
        }
        height
            + match self.count {
                0 => label("detail", 0.),
                1 => PATH_ROW,
                _ => PATH_ROW + PATH_NAV,
            }
    }
}

struct CardPage {
    start: usize,
    end: usize,
    spare: f32,
    groups: usize,
}

impl CardPage {
    // Reserve one path per task, then share spare height among multi-file tasks.
    // Switching path groups must never change which tasks fit on the page.
    fn paths(&self, count: usize, anchor: usize) -> Page {
        let extra = self.spare.max(0.) / self.groups.max(1) as f32;
        let mut height = PATH_ROW + extra;
        if count as f32 * PATH_ROW <= height + PATH_NAV {
            height += PATH_NAV;
        }
        Page::fit(count, anchor, height, PATH_ROW)
    }
}

fn task_pages(cards: &[TaskCard<'_>], height: f32, width: f32, actions: bool) -> Vec<CardPage> {
    let mut pages = Vec::new();
    let new_page = |start| CardPage {
        start,
        end: start,
        spare: height,
        groups: 0,
    };
    let mut page = new_page(0);
    for (index, card) in cards.iter().enumerate() {
        let needed = card.height(width, actions);
        if needed > page.spare && index > page.start {
            pages.push(page);
            page = new_page(index);
        }
        page.spare -= needed;
        page.groups += usize::from(card.count > 1);
        page.end = index + 1;
    }
    pages.push(page);
    pages
}

fn path_parts(path: &str) -> (&str, &str) {
    match path.rfind(['/', '\\']) {
        Some(i) if i + 1 < path.len() => path.split_at(i + 1),
        _ => ("", path),
    }
}

impl Hub {
    fn recovery_actions(&self, t: &Value, i: usize, cx: &mut Context<Self>) -> Div {
        let mut actions = row().gap(px(9.)).flex_wrap();
        for resume in [true, false] {
            if resume && t["canRecover"] != true {
                continue;
            }
            let id = s(&t["recoveryId"]);
            let args = json!({"recoveryId":id, "revision":t["revision"], "confirmed":true});
            let (op, label, message) = if resume {
                (
                    "recoverTransfer",
                    "恢复发送",
                    format!(
                        "剩余 {} 项 → {} · {}\n下一项  {}\n跳过已送达项。请核对目标，若已手动重发，请取消并移除记录。",
                        t["itemCount"],
                        s(&t["target"]),
                        s(&t["folder"]),
                        s(&t["firstName"])
                    ),
                )
            } else {
                (
                    "forgetTransfer",
                    "移除记录",
                    format!(
                        "{} · {}\n移除后无法恢复传输。源文件、已送达文件及远端临时文件都将保留。",
                        s(&t["target"]),
                        s(&t["firstName"])
                    ),
                )
            };
            let click = move |h: &mut Hub, _: &mut Window, cx: &mut Context<Hub>| {
                let args = args.clone();
                let id = id.clone();
                h.confirm(label, message.clone(), cx, move |h, cx| {
                    h.tasks.deciding = Some(id.clone());
                    h.call(op, args, cx, move |h, result, cx| {
                        if h.tasks.deciding.as_ref() == Some(&id) {
                            h.tasks.deciding = None;
                            if result.is_ok() && resume {
                                h.tasks.position.start(0);
                                h.tasks.trail.clear();
                            }
                        }
                        h.note = match result {
                            Err(e) => e,
                            Ok(_) if resume => "已提交恢复请求".into(),
                            Ok(_) => "已移除中断记录".into(),
                        };
                        h.refresh(cx);
                    });
                });
            };
            actions = if resume {
                actions.child(primary((op, i), label, cx, click))
            } else {
                actions.child(button((op, i), label, cx, click))
            };
        }
        actions
    }

    pub(super) fn enter_tasks(&mut self, cx: &mut Context<Self>) {
        self.check_file_tools(cx);
        self.tasks.position = Position::default();
        self.tasks.trail.clear();
        self.clear_task_query(cx);
    }

    pub(super) fn restore_tasks(&mut self, cx: &mut Context<Self>) {
        if !self.fields.contains_key(SEARCH) {
            self.bind_task_search(cx);
        }
    }

    fn clear_task_query(&mut self, cx: &mut Context<Self>) {
        self.tasks.search(String::new());
        self.page_scroll[1].set_offset(Default::default());
        self.bind_task_search(cx);
    }

    fn bind_task_search(&mut self, cx: &mut Context<Self>) {
        self.set(SEARCH, self.tasks.query.clone(), cx);
        cx.observe(&self.fields[SEARCH], |h, field, cx| {
            if h.fields.get(SEARCH) != Some(&field) {
                return;
            }
            let query = field.read(cx).value().trim().to_lowercase();
            if h.tasks.query != query {
                h.tasks.search(query);
                h.page_scroll[1].set_offset(Default::default());
                cx.notify();
            }
        })
        .detach();
    }

    fn visit_tasks(&mut self, update: impl FnOnce(&mut Position)) {
        if self.tasks.visit(update) {
            self.page_scroll[1].set_offset(Default::default());
            self.branch_navigation();
        }
    }

    pub(super) fn task_navigation(
        &mut self,
        direction: NavigationDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.tasks.step(direction) {
            return false;
        }
        self.page_scroll[1].set_offset(Default::default());
        cx.notify();
        true
    }

    pub(super) fn sent_to(&mut self, d: &Value, cx: &mut Context<Self>) {
        self.navigate(1, cx);
        self.visit_tasks(|p| p.device = Some((s(&d["id"]), s(&d["name"]))));
    }

    pub(super) fn task_status_bar(&self, cx: &mut Context<Self>) -> Div {
        let hint = if self.tasks.deciding.is_some() {
            "正在核对恢复记录…"
        } else if self.data["standalone"] == true && items(&self.data["tasks"]).iter().any(recovery)
        {
            "请从托盘打开传输任务以恢复或移除记录"
        } else {
            ""
        };
        status_bar()
            .child(self.setup.indicators(Some("sftp")))
            .child(text(hint, 13., QUIET).flex_1().min_w_0().truncate())
            .child(self.file_help(Some("sftp"), cx))
    }

    pub(super) fn transfers(&self, cx: &mut Context<Self>) -> Div {
        let q = self.tasks.query.as_str();
        let view = &self.tasks.position;
        let rows = view.visible(items(&self.data["tasks"]), q);
        let recovery_actions = self.data["standalone"] != true && self.tasks.deciding.is_none();
        // Tabs, search, one gap, bottom padding and 12 px of rounding/wrap slack.
        // The card budget already includes a gap before every card.
        let mut height = self.body_height - (34. + 39. + 24. + 20.);
        if view.device.is_some() {
            height -= 46.;
        }
        let pages = task_pages(&rows, height, self.body_width, recovery_actions);
        let index = pages.partition_point(|page| page.start <= view.anchor) - 1;
        let page = &pages[index];
        let has_interrupted = items(&self.data["tasks"]).iter().any(recovery);
        let mut tabs = row().gap(px(7.)).flex_wrap();
        for (i, label) in ["全部", "进行中", "已接收", "已发送", "需关注", "待恢复"]
            .into_iter()
            .enumerate()
        {
            if (view.device.is_some() && matches!(i, 2 | 3))
                || (i == 5 && !has_interrupted && view.filter != 5)
            {
                continue;
            }
            let selected = i == view.filter;
            tabs = tabs.child(
                action(("tab", i), cx, move |h, _, _| h.visit_tasks(|p| p.start(i)))
                    .px(px(9.))
                    .h(px(34.))
                    .border_1()
                    .border_color(rgb(if selected { TEAL } else { BORDER }))
                    .bg(rgb(if selected { 0xe3f3f0 } else { WHITE }))
                    .child(text(label, 14., if selected { TEAL } else { INK })),
            );
        }
        let mut body = list();
        if let Some((_, name)) = &view.device {
            body = body.child(
                row()
                    .gap(px(10.))
                    .child(
                        strong(format!("发往 {name}"), 15.)
                            .min_w_0()
                            .flex_1()
                            .truncate(),
                    )
                    .child(button("all-devices", "全部设备", cx, |h, _, _| {
                        h.visit_tasks(|p| *p = Position::default())
                    })),
            );
        }
        let mut search = row()
            .gap(px(10.))
            .child(self.field(SEARCH, "", cx).flex_1())
            .when(!q.is_empty(), |v| {
                v.child(button("clear-task-search", "清空", cx, |h, _, cx| {
                    h.clear_task_query(cx);
                }))
            });
        tabs = tabs
            .child(div().flex_1())
            .child(text(format!("{} 条", rows.len()), 13., QUIET));
        if pages.len() > 1 {
            if index > 0 {
                let prev = pages[index - 1].start;
                search = search.child(button("tasks-prev", "上一页", cx, move |h, _, _| {
                    h.visit_tasks(|p| p.anchor = prev)
                }));
            }
            search = search.child(text(format!("{} / {}", index + 1, pages.len()), 13., QUIET));
            if let Some(next) = pages.get(index + 1) {
                let next = next.start;
                search = search.child(button("tasks-next", "下一页", cx, move |h, _, _| {
                    h.visit_tasks(|p| p.anchor = next)
                }));
            }
        }
        body = body.child(tabs).child(search);
        if rows.is_empty() {
            return body.child(surface().child(text(
                if self.nas_busy() {
                    "NAS 传输进行中，进度见底栏"
                } else if q.is_empty() {
                    "暂无传输记录"
                } else {
                    "记录和路径预览中无匹配项"
                },
                14.,
                QUIET,
            )));
        }
        let visible = &rows[page.start..page.end];
        for &TaskCard { i, t, all, count } in visible {
            let incoming = t["direction"] == "in";
            let queued = t["state"] == "排队中";
            let paused = t["state"] == "已暂停";
            let active = t["state"] == "传输中";
            let mut head = row()
                .gap(px(10.))
                .child(
                    strong(
                        format!(
                            "{}  {}",
                            if incoming { "来自" } else { "发往" },
                            s(&t["target"])
                        ),
                        15.,
                    )
                    .flex_1()
                    .min_w_0()
                    .truncate(),
                )
                .child(text(s(&t["when"]), 12., QUIET))
                .child(text(
                    s(&t["state"]),
                    14.,
                    if matches!(t["state"].as_str(), Some("失败" | "已取消")) {
                        0xb33730
                    } else {
                        TEAL
                    },
                ));
            if t["canPause"] == true || paused {
                let args = json!({"index":t["index"]});
                head = head.child(button(
                    ("pause", i),
                    if paused { "继续" } else { "暂停" },
                    cx,
                    move |h, _, cx| {
                        h.run(if paused { "resume" } else { "pause" }, args.clone(), cx)
                    },
                ));
            }
            if active || paused || queued {
                let args = json!({"index":t["index"]});
                head = head.child(button(("cancel", i), "取消", cx, move |h, _, cx| {
                    h.run("cancel", args.clone(), cx)
                }));
            }
            let mut card = surface().gap(px(9.)).child(head);
            if pending(t)
                && let Some(name) = t["firstName"].as_str()
            {
                let count = t["itemCount"].as_u64().unwrap_or(1);
                let label = if count > 1 {
                    format!("{name} 等 {count} 项")
                } else {
                    name.to_owned()
                };
                card = card.child(strong(label, 14.).truncate());
            }
            if recovery(t) {
                card = card
                    .child(text(format!("下一项  {}", s(&t["source"])), 13., INK))
                    .child(text(format!("接收目录  {}", s(&t["folder"])), 13., INK));
            }
            if active || paused {
                let fraction =
                    (t["progress"].as_f64().unwrap_or_default() / 100.).clamp(0., 1.) as f32;
                card = card.child(
                    div()
                        .w_full()
                        .bg(rgb(BORDER))
                        .rounded_full()
                        .h(px(6.))
                        .child(
                            div()
                                .h_full()
                                .bg(rgb(TEAL))
                                .rounded_full()
                                .w(gpui::relative(fraction)),
                        ),
                );
            }
            if items(&t["paths"]).is_empty() {
                card = card.child(text(s(&t["detail"]), 13., QUIET))
            }

            let key = format!("{}-{}", incoming, s(&t["id"]));
            let anchor = view
                .path_anchor
                .as_ref()
                .filter(|(id, _)| *id == key)
                .map(|(_, p)| *p)
                .unwrap_or(0);
            let paths = page.paths(count, anchor);
            if paths.pages > 1 {
                let total = t["pathCount"]
                    .as_u64()
                    .unwrap_or(items(&t["paths"]).len() as u64);
                let prev = key.clone();
                let mut range = format!("{}–{} / {count} 项", paths.start + 1, paths.end);
                if total != count as u64 {
                    range.push_str(&format!("  ·  整批 {total} 项"));
                }
                let mut nav = row().gap(px(8.)).child(text(range, 13., QUIET).flex_1());
                if paths.index > 0 {
                    nav = nav.child(button(
                        ("paths-prev", i),
                        "上一组",
                        cx,
                        move |h, _, _| {
                            h.visit_tasks(|p| {
                                p.path_anchor = Some((prev.clone(), paths.previous()))
                            })
                        },
                    ));
                }
                if paths.index + 1 < paths.pages {
                    nav = nav.child(button(
                        ("paths-next", i),
                        "下一组",
                        cx,
                        move |h, _, _| {
                            h.visit_tasks(|p| p.path_anchor = Some((key.clone(), paths.next())))
                        },
                    ));
                }
                card = card.child(nav);
            }
            for (j, item) in matching_paths(t, all, q).skip(paths.start).take(paths.size) {
                let path = s(item);
                let copied = path.clone();
                let id = |action: &str| SharedString::from(format!("task-{i}-{j}-{action}"));
                let (parent, name) = path_parts(&path);
                let label = column()
                    .min_w_0()
                    .flex_1()
                    .child(strong(name.to_owned(), 14.).truncate())
                    .when(!parent.is_empty(), |v| {
                        v.child(text(parent.to_owned(), 13., QUIET).truncate())
                    });
                let mut entry = row()
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .pt(px(10.))
                    .gap(px(7.));
                if !incoming && self.data["standalone"] != true {
                    let task = json!({"deviceId":t["deviceId"],"id":t["id"],"target":t["target"]});
                    entry = entry.child(
                        action(id("browse"), cx, move |h, _, cx| {
                            h.browse_remote(task.clone(), path.clone(), cx)
                        })
                        .min_w_0()
                        .flex_1()
                        .child(label)
                        .child(text("›", 16., TEAL)),
                    );
                } else {
                    entry = entry.child(label);
                }
                entry = entry.child(icon_action(
                    id("copy"),
                    "copy",
                    "复制路径",
                    cx,
                    move |h, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                        h.note = "已复制路径".into();
                    },
                ));
                if incoming {
                    for (action, label, folder) in
                        [("locate", "定位", true), ("open", "打开", false)]
                    {
                        let args = json!({"record":t["id"],"index":j,"folder":folder});
                        entry = entry.child(button(id(action), label, cx, move |h, _, cx| {
                            h.run("openReceived", args.clone(), cx)
                        }));
                    }
                }
                card = card.child(entry);
            }

            if let Some(warning) = t["warning"].as_str() {
                card = card.child(text(warning.to_owned(), 13., 0xb85a13))
            }
            if recovery(t) && recovery_actions {
                card = card.child(self.recovery_actions(t, i, cx));
            }
            body = body.child(card);
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use NavigationDirection::{Back, Forward};

    #[test]
    fn path_labels_do_not_repeat_the_filename() {
        assert_eq!(path_parts("文档"), ("", "文档"));
        assert_eq!(path_parts("/文档/报告.txt"), ("/文档/", "报告.txt"));
        assert_eq!(path_parts(r"C:\inbox\报告.txt"), (r"C:\inbox\", "报告.txt"));
        assert_eq!(path_parts("/"), ("", "/"));
    }

    #[test]
    fn resized_task_pages_keep_the_anchor_and_cover_every_task_once() {
        let data = json!([
            {"state":"完成","paths":["a"]},
            {"state":"传输中","firstName":"report"},
            {"state":"失败","warning":"离线"},
            {"source":"data","folder":"out","recoveryId":"job","revision":"r1"},
            {"state":"完成","paths":["a","b","c","d"]},
            {"state":"完成","detail":"ok"}
        ]);
        let cards = Position::default().visible(items(&data), "");
        for height in [0., 225., 550., 1000.] {
            let pages = task_pages(&cards, height, 700., true);
            let indices = pages.iter().flat_map(|p| p.start..p.end);
            assert!(indices.eq(0..cards.len()));
            for page in &pages {
                assert!(page.end > page.start);
                assert!(page.spare >= 0. || page.end == page.start + 1);
            }
            let anchor = 4;
            let index = pages.partition_point(|p| p.start <= anchor) - 1;
            assert!((pages[index].start..pages[index].end).contains(&anchor));
        }
        assert!(
            task_pages(&cards, 225., 700., true).len() > task_pages(&cards, 550., 700., true).len()
        );
    }

    #[test]
    fn extra_space_expands_path_groups_without_losing_original_indices() {
        let data = json!([{"paths":["a","a1","b","a3","a4","a5","a6","a7"]}]);
        let cards = Position::default().visible(items(&data), "a");
        let card = cards[0];
        assert_eq!(card.count, 7);
        let base = card.height(700., true);
        let small = task_pages(&cards, base, 700., true)[0].paths(card.count, 3);
        let large = task_pages(&cards, base + 2. * PATH_ROW, 700., true)[0].paths(card.count, 3);
        assert_eq!((small.start, small.end), (3, 4));
        assert_eq!((large.start, large.end), (3, 6));
        let indices = matching_paths(card.t, card.all, "a")
            .skip(large.start)
            .take(large.size)
            .map(|(i, _)| i);
        assert!(indices.eq([4, 5, 6]));
    }

    #[test]
    fn task_history_restores_filters_and_pages_without_replaying_recovery() {
        let mut tasks = TaskView::default();
        let scope = Some(("one".into(), "Ubuntu".into()));
        assert!(tasks.visit(|p| p.device = scope.clone()));
        assert!(tasks.visit(|p| p.start(4)));
        assert!(tasks.visit(|p| p.anchor = 2));
        assert!(tasks.visit(|p| p.path_anchor = Some(("out-1".into(), 1))));
        tasks.query = "资料".into();
        tasks.deciding = Some("active".into());
        assert!(tasks.step(Back));
        assert_eq!(tasks.position.anchor, 2);
        assert!(tasks.position.path_anchor.is_none());
        assert!(tasks.step(Back));
        assert_eq!(tasks.position.anchor, 0);
        assert_eq!(tasks.position.filter, 4);
        assert!(tasks.step(Back));
        assert_eq!(tasks.position.filter, 0);
        assert_eq!(tasks.position.device, scope);
        assert!(tasks.step(Back));
        assert!(tasks.position.device.is_none());
        assert!(!tasks.step(Back));
        for _ in 0..4 {
            assert!(tasks.step(Forward));
        }
        assert_eq!(tasks.position.path_anchor, Some(("out-1".into(), 1)));
        assert!(!tasks.step(Forward));
        assert_eq!(tasks.query, "资料");
        assert_eq!(tasks.deciding.as_deref(), Some("active"));
    }

    #[test]
    fn changed_task_views_branch_but_repeated_tabs_do_not() {
        let mut tasks = TaskView::default();
        assert!(tasks.visit(|p| p.start(1)));
        assert!(tasks.step(Back));
        assert!(!tasks.visit(|p| p.start(0)));
        assert!(tasks.step(Forward));
        assert!(tasks.step(Back));
        assert!(tasks.visit(|p| p.start(2)));
        assert!(!tasks.step(Forward));
        assert!(tasks.step(Back));
        assert!(!tasks.step(Back));
    }

    #[test]
    fn new_search_keeps_tab_history_but_skips_stale_pages() {
        let mut tasks = TaskView::default();
        tasks.visit(|p| p.start(2));
        tasks.visit(|p| p.anchor = 1);
        tasks.visit(|p| p.path_anchor = Some(("in-1".into(), 1)));
        tasks.search("reports".into());
        assert!(tasks.step(Back));
        assert_eq!(tasks.position.filter, 0);
        assert!(tasks.step(Forward));
        assert_eq!(tasks.position.filter, 2);
        assert!(!tasks.step(Forward));
        assert_eq!(tasks.position.anchor, 0);
        assert!(tasks.position.path_anchor.is_none());
        assert_eq!(tasks.query, "reports");
    }

    #[test]
    fn recovery_filter_excludes_active_rows_and_searches_source() {
        let rows = json!([
            {"index":1,"recoveryId":"one","state":"排队中","firstName":"任务.PDF"},
            {"recoveryId":"two","revision":"v","source":"/资料/图集.txt"},
            {"recoveryId":"three","state":"失败"}]);
        let mut view = Position::default();
        assert_eq!(view.visible(items(&rows), "任务.pdf").len(), 1);
        view.start(5);
        assert_eq!(view.visible(items(&rows), "").len(), 1);
        assert_eq!(view.visible(items(&rows), "资料")[0].i, 1);
    }
    #[test]
    fn selecting_visible_path_keeps_receipt_index() {
        let rows =
            json!([{"direction":"in","target":"Lab","paths":["a","b","c","目录/结果.XLSX"]}]);
        let view = Position::default();
        let hits = view.visible(items(&rows), "结果.xlsx");
        let TaskCard { t, all, .. } = hits[0];
        assert_eq!(matching_paths(t, all, "结果.xlsx").next().unwrap().0, 3);
        assert!(view.visible(items(&rows), "lab")[0].all);
    }

    #[test]
    fn scoped_tasks_use_identity_and_show_paused_or_partial() {
        let rows = json!([
            {"deviceId":"a","direction":"out","state":"排队中"},
            {"deviceId":"a","direction":"out","state":"已暂停"},
            {"deviceId":"a","direction":"out","state":"完成","warning":"部分送达"},
            {"deviceId":"b","direction":"out","state":"失败"},
            {"deviceId":"a","direction":"in","state":"已接收"}]);
        let mut view = Position {
            device: Some(("a".into(), "demo".into())),
            ..Default::default()
        };
        view.start(1);
        assert_eq!(view.visible(items(&rows), "").len(), 2);
        view.start(4);
        assert_eq!(view.visible(items(&rows), "")[0].i, 2);
        view.device = None;
        assert_eq!(view.visible(items(&rows), "").len(), 2);
    }
}
