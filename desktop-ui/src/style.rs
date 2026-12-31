use super::*;

pub(super) const TITLE_HEIGHT: f32 = 36.;
pub(super) fn sidebar_width(narrow: bool) -> f32 {
    if narrow { 76. } else { 200. }
}
pub(super) fn client_decorations(window: &Window) -> bool {
    #[cfg(target_os = "linux")]
    return matches!(
        window.window_decorations(),
        gpui::Decorations::Client { .. }
    ) && !window.is_fullscreen();
    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
        false
    }
}

// GNOME on Wayland delegates the title bar and all resize edges to the client.
#[cfg(target_os = "linux")]
pub(super) fn client_frame(content: Stateful<Div>, window: &Window, cx: &mut Context<Hub>) -> Div {
    use gpui::{CursorStyle as Cursor, MouseButton, ResizeEdge as Edge};
    let title = row()
        .h(px(TITLE_HEIGHT))
        .flex_shrink_0()
        .bg(rgb(0x122c39))
        .pr(px(6.))
        .child(
            row()
                .flex_1()
                .h_full()
                .pl(px(20.))
                .on_mouse_down(MouseButton::Left, |event, window, _| {
                    if event.click_count == 2 {
                        window.zoom_window();
                    } else {
                        window.start_window_move();
                    }
                })
                .on_mouse_down(MouseButton::Right, |event, window, _| {
                    window.show_window_menu(event.position)
                })
                .child(text("LANHub", 14., WHITE).font_weight(FontWeight::BOLD)),
        )
        .child(
            action("minimize", cx, |_, w, _| w.minimize_window())
                .w(px(38.))
                .h(px(28.))
                .hover(|v| v.bg(rgb(0x315260)))
                .child(text("−", 17., WHITE)),
        )
        .child(
            action("maximize", cx, |_, w, _| w.zoom_window())
                .w(px(38.))
                .h(px(28.))
                .hover(|v| v.bg(rgb(0x315260)))
                .child(text(
                    if window.is_maximized() { "❐" } else { "□" },
                    16.,
                    WHITE,
                )),
        )
        .child(
            action("close-window", cx, |h, w, cx| {
                if h.allow_file_close(cx) {
                    w.remove_window();
                }
            })
            .w(px(38.))
            .h(px(28.))
            .hover(|v| v.bg(rgb(0xbf4048)))
            .child(text("×", 18., WHITE)),
        );
    let frame = column()
        .relative()
        .size_full()
        .child(title)
        .child(content.flex_1().min_h_0());
    if window.is_maximized() {
        return frame;
    }
    let edge = |edge, cursor| {
        div().absolute().occlude().cursor(cursor).on_mouse_down(
            MouseButton::Left,
            move |_, window, cx| {
                cx.stop_propagation();
                window.start_window_resize(edge);
            },
        )
    };
    frame
        .child(
            edge(Edge::Left, Cursor::ResizeLeftRight)
                .left_0()
                .w(px(4.))
                .h_full(),
        )
        .child(
            edge(Edge::Right, Cursor::ResizeLeftRight)
                .right_0()
                .w(px(4.))
                .h_full(),
        )
        .child(
            edge(Edge::Top, Cursor::ResizeUpDown)
                .top_0()
                .h(px(4.))
                .w_full(),
        )
        .child(
            edge(Edge::Bottom, Cursor::ResizeUpDown)
                .bottom_0()
                .h(px(4.))
                .w_full(),
        )
        .child(
            edge(Edge::TopLeft, Cursor::ResizeUpLeftDownRight)
                .top_0()
                .left_0()
                .size(px(8.)),
        )
        .child(
            edge(Edge::TopRight, Cursor::ResizeUpRightDownLeft)
                .top_0()
                .right_0()
                .size(px(8.)),
        )
        .child(
            edge(Edge::BottomLeft, Cursor::ResizeUpRightDownLeft)
                .bottom_0()
                .left_0()
                .size(px(8.)),
        )
        .child(
            edge(Edge::BottomRight, Cursor::ResizeUpLeftDownRight)
                .bottom_0()
                .right_0()
                .size(px(8.)),
        )
}

pub(super) fn row() -> Div {
    div().flex().items_center()
}
pub(super) fn column() -> Div {
    div().flex().flex_col()
}
pub(super) fn spacer() -> Div {
    div().flex_1()
}
pub(super) fn icon(name: &'static str, sz: f32, color: u32) -> Svg {
    svg()
        .path(name)
        .size(px(sz))
        .flex_shrink_0()
        .text_color(rgb(color))
}
pub(super) fn text(label: impl Into<gpui::SharedString>, sz: f32, color: u32) -> Div {
    div()
        .text_size(px(sz))
        .text_color(rgb(color))
        .line_height(px(sz * 1.42))
        .child(label.into())
}
pub(super) fn strong(label: impl Into<gpui::SharedString>, sz: f32) -> Div {
    text(label, sz, INK).font_weight(FontWeight::BOLD)
}
pub(super) fn surface() -> Div {
    column()
        .w_full()
        .flex_shrink_0()
        .rounded(px(14.))
        .border_1()
        .border_color(rgb(BORDER))
        .bg(rgb(WHITE))
        .p(px(18.))
}

pub(super) fn action(
    id: impl Into<gpui::ElementId>,
    cx: &mut Context<Hub>,
    apply: impl Fn(&mut Hub, &mut Window, &mut Context<Hub>) + 'static,
) -> Stateful<Div> {
    row()
        .id(id)
        .cursor_pointer()
        .rounded(px(9.))
        .gap(px(8.))
        .justify_center()
        .on_click(cx.listener(move |this, _, window, cx| {
            this.note.clear();
            apply(this, window, cx);
            cx.notify();
        }))
}

pub(super) fn switch(
    id: impl Into<gpui::ElementId>,
    on: bool,
    cx: &mut Context<Hub>,
    click: impl Fn(&mut Hub, &mut Window, &mut Context<Hub>) + 'static,
) -> Stateful<Div> {
    action(id, cx, click)
        .w(px(52.))
        .h(px(32.))
        .rounded_full()
        .border_1()
        .border_color(rgb(if on { TEAL } else { 0x83918f }))
        .bg(rgb(if on { TEAL } else { 0xf4f6f5 }))
        .hover(move |s| s.bg(rgb(if on { 0x00655b } else { 0xd8e6e4 })))
        .when(on, |s| s.justify_end().pr(px(4.)))
        .when(!on, |s| s.justify_start().pl(px(7.)))
        .child(
            div()
                .size(px(if on { 24. } else { 16. }))
                .rounded_full()
                .bg(rgb(if on { WHITE } else { 0x718180 })),
        )
}

impl Hub {
    pub(super) fn sidebar(&self, narrow: bool, compact: bool, cx: &mut Context<Self>) -> Div {
        let mut bar = column()
            .w(px(sidebar_width(narrow)))
            .flex_shrink_0()
            .h_full()
            .bg(rgb(0x122c39))
            .px(px(12.))
            .py(px(if compact { 10. } else { 22. }))
            .child(
                row()
                    .h(px(33.))
                    .mb(px(if compact { 8. } else { 20. }))
                    .pl(px(if narrow { 11. } else { 8. }))
                    .gap(px(6.))
                    .child(icon("hub", 30., MINT))
                    .when(!narrow, |s| {
                        s.child(text("LANHub", 23., WHITE).font_weight(FontWeight::BOLD))
                    }),
            );
        for (index, (glyph, label)) in NAV.iter().copied().enumerate() {
            if index == NAV.len() - 1 {
                bar = bar.child(spacer());
            }
            let selected = index == self.page;
            let entry = action(("page", index), cx, move |p, _, cx| p.navigate(index, cx))
                .h(px(if compact { 36. } else { 47. }))
                .flex_shrink_0()
                .rounded(px(10.))
                .gap(px(6.))
                .px(px(8.))
                .justify_start()
                .when(index != NAV.len() - 1, |s| {
                    s.mb(px(if compact { 3. } else { 5. }))
                })
                .when(narrow, |s| s.justify_center())
                .when(selected, |s| s.bg(rgb(0x254958)))
                .hover(|s| s.bg(rgb(0x214453)))
                .child(row().w(px(30.)).justify_center().child(icon(
                    glyph,
                    21.,
                    if selected { MINT } else { 0xb9c8ce },
                )))
                .when(!narrow, |s| {
                    s.child(text(label, 15., if selected { WHITE } else { 0xb9c8ce }))
                });
            bar = bar.child(entry);
        }
        bar.when(!narrow, |s| {
            s.child(
                text(format!("LANHub   /   {}", build_version()), 12., 0x9db4bd)
                    .pl(px(23.))
                    .mt(px(10.)),
            )
        })
    }
}

pub(super) fn info(title: impl Into<SharedString>, detail: impl Into<SharedString>) -> Div {
    column()
        .flex_1()
        .min_w_0()
        .gap(px(3.))
        .child(strong(title, 15.).truncate())
        .child(text(detail, 13., QUIET))
}
struct Hint(&'static str);

impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        text(self.0, 13., WHITE)
            .bg(rgb(INK))
            .rounded(px(6.))
            .px(px(9.))
            .py(px(5.))
    }
}

pub(super) fn icon_action(
    id: impl Into<gpui::ElementId>,
    glyph: &'static str,
    hint: &'static str,
    cx: &mut Context<Hub>,
    apply: impl Fn(&mut Hub, &mut Window, &mut Context<Hub>) + 'static,
) -> Stateful<Div> {
    action(id, cx, apply)
        .size(px(34.))
        .flex_shrink_0()
        .child(icon(glyph, 18., TEAL))
        .tooltip(move |_, cx| cx.new(|_| Hint(hint)).into())
}

// Keep navigation separate from real entries, selection and path validation.
pub(super) fn parent_row(
    id: &'static str,
    cx: &mut Context<Hub>,
    apply: impl Fn(&mut Hub, &mut Window, &mut Context<Hub>) + 'static,
) -> Stateful<Div> {
    action(id, cx, apply)
        .flex_shrink_0()
        .w_full()
        .h(px(44.))
        .justify_start()
        .hover(|s| s.bg(rgb(0xe5f4f1)))
        .child(icon("folder", 18., TEAL))
        .child(
            text("..", 16., INK)
                .font_weight(FontWeight::BOLD)
                .pb(px(6.)),
        )
        .tooltip(|_, cx| cx.new(|_| Hint("上一级")).into())
}

pub(super) fn refresh_button(
    cx: &mut Context<Hub>,
    apply: impl Fn(&mut Hub, &mut Window, &mut Context<Hub>) + 'static,
) -> Stateful<Div> {
    icon_action("refresh", "refresh", "刷新", cx, apply)
        .bg(rgb(0xe3f3f0))
        .hover(|s| s.bg(rgb(0xcce9e4)))
}

pub(super) fn button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    cx: &mut Context<Hub>,
    apply: impl Fn(&mut Hub, &mut Window, &mut Context<Hub>) + 'static,
) -> Stateful<Div> {
    action(id, cx, apply)
        .flex_shrink_0()
        .px(px(13.))
        .h(px(34.))
        .bg(rgb(0xe3f3f0))
        .hover(|s| s.bg(rgb(0xcce9e4)))
        .child(text(label, 14., TEAL).font_weight(FontWeight::MEDIUM))
}
pub(super) fn primary(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    cx: &mut Context<Hub>,
    apply: impl Fn(&mut Hub, &mut Window, &mut Context<Hub>) + 'static,
) -> Stateful<Div> {
    action(id, cx, apply)
        .flex_shrink_0()
        .px(px(19.))
        .h(px(35.))
        .bg(rgb(TEAL))
        .hover(|s| s.bg(rgb(0x006258)))
        .child(text(label, 14., WHITE).font_weight(FontWeight::BOLD))
}
pub(super) fn s(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}
pub(super) fn list() -> Div {
    column().w_full().flex_shrink_0().gap(px(12.)).pb(px(20.))
}

pub(super) const STATUS_HEIGHT: f32 = 42.;

pub(super) fn status_bar() -> Div {
    row()
        .gap(px(12.))
        .border_t_1()
        .border_color(rgb(BORDER))
        .h(px(STATUS_HEIGHT))
        .flex_shrink_0()
}

pub(super) fn status_indicator(label: impl Into<SharedString>, color: u32) -> Div {
    row()
        .gap(px(6.))
        .flex_shrink_0()
        .child(div().size(px(7.)).rounded_full().bg(rgb(color)))
        .child(text(label, 13., color))
}
