//! A context click snapshots its targets. An unselected row is always
//! independent of checkboxes on this or another page.
use super::*;

pub(super) struct DiskMenu {
    pub(super) at: gpui::Point<gpui::Pixels>,
    pub(super) target: MenuTarget,
}

pub(super) enum MenuTarget {
    Items(Vec<Entry>),
    Blocked(PathBuf, &'static str),
    #[cfg(any(windows, test))]
    Inspect(PathBuf),
}

impl Analyzer {
    pub(super) fn menu_target(&self, entry: &Entry, blocked: Option<&'static str>) -> MenuTarget {
        if let Some(reason) = blocked {
            MenuTarget::Blocked(entry.path.clone(), reason)
        } else if self.selected.iter().any(|e| e.path == entry.path) {
            MenuTarget::Items(self.selected.clone())
        } else {
            MenuTarget::Items(vec![entry.clone()])
        }
    }

    pub(crate) fn menu_open(&self) -> bool {
        self.menu.is_some()
    }

    pub(crate) fn dismiss_menu(&mut self) -> bool {
        self.menu.take().is_some()
    }
}

fn item(
    label: &'static str,
    color: u32,
    cx: &mut Context<Hub>,
    apply: impl Fn(&mut Hub, MenuTarget, &mut Context<Hub>) + 'static,
) -> Stateful<Div> {
    action(label, cx, move |h, _, cx| {
        if let Some(menu) = h.analyzer.menu.take() {
            apply(h, menu.target, cx);
        }
    })
    .w_full()
    .h(px(35.))
    .px(px(10.))
    .justify_start()
    .hover(move |s| s.bg(rgb(if color == WARNING { 0xffede3 } else { 0xe3f3f0 })))
    .child(text(label, 14., color))
}

impl Hub {
    pub(crate) fn disk_menu(&self, cx: &mut Context<Self>) -> Option<Div> {
        let menu = self.analyzer.menu.as_ref()?;
        let panel = column()
            .occlude()
            .w(px(194.))
            .rounded(px(11.))
            .border_1()
            .border_color(rgb(BORDER))
            .bg(rgb(WHITE))
            .shadow_lg()
            .p(px(5.))
            .on_scroll(cx.listener(|h, _, _, cx| {
                h.analyzer.dismiss_menu();
                cx.stop_propagation();
                cx.notify();
            }))
            .on_mouse_down_out(cx.listener(|h, event: &gpui::MouseDownEvent, _, cx| {
                h.analyzer.dismiss_menu();
                if event.button == gpui::MouseButton::Left {
                    cx.stop_propagation();
                }
                cx.notify();
            }));
        let hint = |label: String| text(label, 13., QUIET).truncate().px(px(10.)).py(px(6.));
        let panel = match &menu.target {
            MenuTarget::Items(entries) => {
                let title = if entries.len() == 1 {
                    readable(Path::new(entries[0].path.file_name().unwrap_or_default()))
                } else {
                    format!("已选 {} 项", entries.len())
                };
                let cleanup = |permanent| {
                    move |h: &mut Hub, target, cx: &mut Context<Hub>| {
                        if let MenuTarget::Items(entries) = target {
                            h.confirm_cleanup(entries, permanent, cx);
                        }
                    }
                };
                panel
                    .child(hint(title))
                    .child(item("移入回收站", INK, cx, cleanup(false)))
                    .when(entries.iter().all(cleanup::can_purge), |p| {
                        p.child(item("永久删除", WARNING, cx, cleanup(true)))
                    })
            }
            MenuTarget::Blocked(path, reason) => {
                let path = path.clone();
                panel.child(hint((*reason).into())).child(item(
                    "在文件管理器中显示",
                    INK,
                    cx,
                    move |_, _, cx| cx.reveal_path(&path),
                ))
            }
            #[cfg(any(windows, test))]
            MenuTarget::Inspect(_) => panel.child(item(
                "在普通扫描中查看",
                INK,
                cx,
                |h, target, cx| {
                    if let MenuTarget::Inspect(path) = target {
                        h.inspect_fast_item(path, cx);
                    }
                },
            )),
        };
        Some(
            div().absolute().child(
                gpui::deferred(
                    gpui::anchored()
                        .position(menu.at)
                        .snap_to_window_with_margin(px(8.))
                        .child(panel),
                )
                .priority(1),
            ),
        )
    }
}
