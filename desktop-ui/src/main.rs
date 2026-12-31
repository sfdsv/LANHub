#![cfg_attr(windows, windows_subsystem = "windows")]
mod analyzer;
mod bridge;
mod cleanup;
mod connections;
mod disks;
mod display_link;
mod editor;
mod file_io;
mod files;
mod ftp;
mod icons;
mod input;
#[cfg(target_os = "macos")]
mod input_permissions;
#[cfg(any(windows, target_os = "macos"))]
mod input_share;
#[cfg(any(windows, all(test, target_os = "macos")))]
mod input_windows;
mod inspection;
mod navigation;
mod pagination;
mod pairing;
mod probe;
mod publish;
mod remote_space;
mod setup;
mod sites;
mod task_view;
mod terminal;
mod usage;
mod usage_cache;
use lanhub_sftp as sftp;
mod ssh;
mod style;
use gpui::{Entity, SharedString};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use style::*;
mod pages;

use gpui::{
    App, Bounds, Context, Div, FontWeight, Stateful, Svg, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, prelude::*, px, rgb, size, svg,
};
use gpui_platform::application;

const INK: u32 = 0x172e3e;
const QUIET: u32 = 0x607482;
const TEAL: u32 = 0x00786c;
const MINT: u32 = 0x67e4c7;
const BORDER: u32 = 0xdde6e9;
const WHITE: u32 = 0xffffff;

fn build_version() -> &'static str {
    let package = env!("CARGO_PKG_VERSION");
    option_env!("GITHUB_REF_NAME")
        .and_then(|s| s.strip_prefix('v'))
        .filter(|s| {
            s.starts_with(package)
                && s.len() <= 40
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        })
        .unwrap_or(package)
}
const NAV: [(&str, &str); 8] = [
    ("devices", "我的设备"),
    ("tasks", "传输任务"),
    ("terminal", "SSH 管理"),
    ("disk", "网络磁盘"),
    ("usage", "磁盘分析"),
    ("remote", "远程文件"),
    ("settings", "设置"),
    ("inbox", "本机接收目录"),
];

type Choice = Box<dyn FnOnce(&mut Hub, &mut Context<Hub>)>;
type Reply = Box<dyn FnOnce(&mut Hub, Result<Value, String>, &mut Context<Hub>)>;
struct Confirm {
    title: String,
    message: String,
    destructive: bool,
    accept: Choice,
}
struct Hub {
    body_height: f32,
    body_width: f32,
    root_focus: gpui::FocusHandle,
    focus_epoch: u64,
    client: bridge::Client,
    data: Value,
    serial: u64,
    pending: HashMap<u64, (Instant, bool, Reply)>,
    refreshing: bool,
    page: usize,
    page_history: navigation::Trail<usize>,
    page_scroll: [gpui::ScrollHandle; NAV.len()],
    pub(crate) device_anchor: usize,
    pub(crate) device_scroll: gpui::ScrollHandle,
    tasks: task_view::TaskView,
    picking: bool,
    modal: &'static str,
    epoch: u64,
    note: String,
    confirm_box: Option<Confirm>,
    fields: HashMap<&'static str, Entity<input::TextInput>>,
    ssh: ssh::SshState,
    disks: disks::DiskState,
    analyzer: analyzer::Analyzer,
    sites: sites::Sites,
    browser: files::Browser,
    editor: editor::EditorState,
    pairing: pairing::PairState,
    setup: setup::Checks,
    #[cfg(windows)]
    input_desktop_error: Option<i32>,
    #[cfg(target_os = "macos")]
    permissions: input_permissions::Guide,
    selected: Value,
    inspection: Option<Result<Value, String>>,
    folder: bool,
}

impl Hub {
    fn new(
        client: bridge::Client,
        data: Value,
        events: bridge::Events,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let root_focus = cx.focus_handle();
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |_, cx| {
            weak.update(cx, |hub, cx| hub.allow_file_close(cx))
                .unwrap_or(true)
        });
        cx.observe_window_activation(window, |hub, window, cx| {
            if window.is_window_active() {
                hub.refresh_nas_on_focus(cx);
            }
            if !window.is_window_active() && hub.analyzer.dismiss_menu() {
                cx.notify();
            }
            #[cfg(target_os = "macos")]
            if window.is_window_active() {
                hub.refresh_permissions(cx);
            }
        })
        .detach();
        window.focus(&root_focus, cx);
        let mut state = Self {
            body_height: 0.,
            body_width: 0.,
            root_focus,
            focus_epoch: 0,
            client,
            data,
            serial: 1,
            pending: HashMap::new(),
            refreshing: false,
            page: 0,
            page_history: Default::default(),
            page_scroll: Default::default(),
            device_anchor: 0,
            device_scroll: Default::default(),
            tasks: Default::default(),
            picking: false,
            modal: "",
            epoch: 0,
            note: String::new(),
            confirm_box: None,
            fields: HashMap::new(),
            ssh: Default::default(),
            disks: Default::default(),
            analyzer: Default::default(),
            sites: Default::default(),
            browser: Default::default(),
            editor: Default::default(),
            pairing: Default::default(),
            setup: Default::default(),
            #[cfg(windows)]
            input_desktop_error: None,
            #[cfg(target_os = "macos")]
            permissions: Default::default(),
            selected: Value::Null,
            inspection: None,
            folder: false,
        };
        state.open(&std::env::var("LANHUB_PAGE").unwrap_or_default(), cx);
        #[cfg(target_os = "macos")]
        state.update_permission_guide(cx);
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(mut msg) = events.recv().await {
                if this
                    .update_in(cx, |hub, window, cx| match msg["event"].as_str() {
                        Some("disconnected" | "request-close") => {
                            if msg["event"] == "disconnected" {
                                hub.client.disconnect();
                            }
                            if hub.allow_file_close(cx) {
                                window.remove_window();
                            } else {
                                window.activate_window();
                                if msg["event"] == "request-close" {
                                    hub.client.submit("quit-refused", 0, Value::Null);
                                }
                            }
                        }
                        Some("open") => {
                            window.activate_window();
                            if msg["page"] != "open" {
                                hub.open(&s(&msg["page"]), cx);
                            }
                            cx.notify();
                        }
                        _ => {
                            if let Some(id) = msg["id"].as_u64()
                                && let Some((_, repaint, cb)) = hub.pending.remove(&id)
                            {
                                let result = if let Some(error) = msg["error"].as_str() {
                                    Err(error.to_string())
                                } else {
                                    Ok(msg.get_mut("result").map(Value::take).unwrap_or_default())
                                };
                                cb(hub, result, cx);
                                if repaint {
                                    cx.notify();
                                }
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let mut tick = 0u32;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                tick = tick.wrapping_add(1);
                if this
                    .update(cx, |hub, cx| {
                        let now = Instant::now();
                        let expired: Vec<_> = hub
                            .pending
                            .iter()
                            .filter(|(_, v)| v.0 <= now)
                            .map(|(&id, _)| id)
                            .collect();
                        for id in expired {
                            if let Some((_, _, cb)) = hub.pending.remove(&id) {
                                cb(hub, Err("操作等待超时，请刷新后核对状态".into()), cx);
                                cx.notify();
                            }
                        }
                        if hub.modal == "pairing" {
                            hub.poll_pairing(cx);
                        }
                        if tick.is_multiple_of(4) || bridge::fast_poll(hub.page, &hub.data) {
                            hub.refresh(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        state
    }
    fn call(
        &mut self,
        op: &str,
        args: Value,
        cx: &mut Context<Self>,
        cb: impl FnOnce(&mut Self, Result<Value, String>, &mut Context<Self>) + 'static,
    ) {
        self.serial += 1;
        if self.pending.len() >= 32 || !self.client.submit(op, self.serial, args) {
            cb(self, Err("连接繁忙，请稍后重试".into()), cx);
            cx.notify();
            return;
        }
        let deadline =
            Instant::now() + Duration::from_secs(if op == "sshServerInstall" { 720 } else { 240 });
        // Unchanged snapshots must not trigger another GPU frame on every poll.
        self.pending
            .insert(self.serial, (deadline, op != "snapshot", Box::new(cb)));
    }
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.refreshing || !self.client.connected() {
            return;
        }
        self.refreshing = true;
        self.call("snapshot", json!({}), cx, |hub, result, cx| {
            hub.refreshing = false;
            match result {
                Ok(data) => {
                    let repaint = bridge::visible_change(hub.page, hub.modal, &hub.data, &data);
                    hub.data = data;
                    if repaint {
                        cx.notify()
                    }
                }
                Err(e) => {
                    hub.note = e;
                    cx.notify()
                }
            }
            #[cfg(target_os = "macos")]
            hub.update_permission_guide(cx);
        });
    }
    fn run(&mut self, op: &'static str, args: Value, cx: &mut Context<Self>) {
        self.call(op, args, cx, move |h, reply, cx| match reply {
            Err(e) => h.note = e,
            Ok(value) => {
                if op == "send" {
                    h.navigate(1, cx);
                }
                if op == "openReceived" && value == "revealed" {
                    h.note = "已在文件管理器中定位此文件。".into();
                }
                h.refresh(cx);
            }
        });
    }
    fn set(&mut self, key: &'static str, value: impl Into<String>, cx: &mut Context<Self>) {
        let hint = match key {
            "search-ssh" => "搜索别名或托管地址",
            "search-tasks" => "搜索设备、文件名或路径",
            _ => "",
        };
        let entity = cx.new(|cx| input::TextInput::new(value.into(), cx).with_placeholder(hint));
        cx.observe(&entity, |_, _, cx| cx.notify()).detach();
        self.fields.insert(key, entity);
    }
    fn get(&self, key: &str, cx: &App) -> String {
        self.fields
            .get(key)
            .map(|e| e.read(cx).value())
            .unwrap_or_default()
    }
    fn field(&self, key: &'static str, label: impl Into<SharedString>, _cx: &App) -> Div {
        let title = label.into();
        column()
            .min_w_0()
            .gap(px(4.))
            .when(!title.is_empty(), |v| v.child(text(title, 13., QUIET)))
            .when_some(self.fields.get(key), |v, f| v.child(f.clone()))
    }
    fn begin(&mut self, name: &'static str, cx: &mut Context<Self>) {
        self.analyzer.dismiss_menu();
        self.fields
            .retain(|&key, _| matches!(key, "search-ssh" | "search-tasks"));
        self.epoch += 1;
        self.modal = name;
        self.inspection = None;
        self.confirm_box = None;
        self.note.clear();
        cx.notify();
    }
    fn close(&mut self, cx: &mut Context<Self>) {
        if self.modal == "pairing" {
            self.cancel_pairing(cx);
        }
        if self.modal.starts_with("editor-") {
            self.editor = Default::default();
        }
        self.begin("", cx);
    }
    fn confirm(
        &mut self,
        title: impl Into<String>,
        message: impl Into<String>,
        cx: &mut Context<Self>,
        cb: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        self.confirm_box = Some(Confirm {
            title: title.into(),
            message: message.into(),
            destructive: false,
            accept: Box::new(cb),
        });
        cx.notify();
    }
    fn navigate(&mut self, page: usize, cx: &mut Context<Self>) {
        if page == 5 && self.page == 5 {
            self.remote_sites(cx);
            return;
        }
        if page == 1 {
            self.enter_tasks(cx);
        }
        if page == NAV.len() - 1 {
            self.inbox(cx);
            return;
        }
        self.visit_page(page);
        if page == 2 {
            self.enter_ssh(cx);
        }
        if page == 3 {
            self.enter_disks(cx);
        }
        if page == 4 {
            self.enter_analyzer(cx);
        }
        if page == 5 {
            self.load_sites(cx);
        }
        if page == 0 || page == 1 {
            self.refresh(cx)
        }
    }
    fn open(&mut self, action: &str, cx: &mut Context<Self>) {
        if self.modal.starts_with("permissions-") && matches!(action, "settings" | "open" | "") {
            return;
        }
        if !self.modal.is_empty() || self.confirm_box.is_some() {
            self.note = "请先完成当前操作。".into();
            return;
        }
        match action {
            "tasks" => self.navigate(1, cx),
            "pick-files" | "pick-folder" => self.choose_device(action == "pick-folder", cx),
            "inbox" => self.inbox(cx),
            _ => self.visit_page(0),
        }
    }
    fn dialog(&self, cx: &mut Context<Self>) -> Div {
        let (title, content) = if let Some(question) = &self.confirm_box {
            (
                question.title.clone(),
                column()
                    .gap(px(22.))
                    .child(text(question.message.clone(), 15., INK))
                    .child(
                        row()
                            .gap(px(8.))
                            .justify_end()
                            .child(button("back", "取消", cx, |h, _, _| h.confirm_box = None))
                            .child(
                                primary(
                                    "yes",
                                    if question.destructive {
                                        "永久删除"
                                    } else {
                                        "确认"
                                    },
                                    cx,
                                    |h, _, cx| {
                                        if let Some(q) = h.confirm_box.take() {
                                            (q.accept)(h, cx)
                                        }
                                    },
                                )
                                .when(question.destructive, |v| {
                                    v.bg(rgb(0xb33129)).hover(|s| s.bg(rgb(0x96221b)))
                                }),
                            ),
                    ),
            )
        } else {
            let (kind, title) = self
                .modal
                .split_once('-')
                .unwrap_or((self.modal, "设备配对"));
            let panel = match kind {
                #[cfg(target_os = "macos")]
                "permissions" => self.permission_dialog(cx),
                #[cfg(windows)]
                "wininput" => self.windows_input_guide(cx),
                "setup" => self.setup_dialog(cx),
                "display" => self.display_dialog(cx),
                "connections" => self.connection_details(),
                "editor" => self.editor_dialog(cx),
                "pairing" => self.pairing_dialog(cx),
                "cleanhelp" => self.maintenance_status_details(cx),
                "ssh" => self.ssh_dialog(cx),
                "disk" => self.disk_dialog(cx),
                "inspect" => self.inspection_panel(cx),
                "site" => self.site_dialog(cx),
                _ => self.choices(cx),
            };
            (title.into(), panel)
        };
        let key = format!("{}-{}", self.epoch, self.confirm_box.is_some());
        row()
            .absolute()
            .inset_0()
            .bg(gpui::rgba(0x09213068))
            .occlude()
            .on_any_mouse_down(cx.listener(Self::mouse_navigation))
            .justify_center()
            .child(
                column()
                    .w(px(610.))
                    .max_h(gpui::relative(0.9))
                    .gap(px(14.))
                    .p(px(22.))
                    .rounded(px(16.))
                    .bg(rgb(WHITE))
                    .shadow_lg()
                    .child(row().justify_between().child(strong(title, 20.)).when(
                        self.confirm_box.is_none(),
                        |header| {
                            header.child(
                                action("close", cx, |h, _, cx| {
                                    if h.modal.starts_with("editor-") {
                                        h.dismiss_editor(cx);
                                    } else {
                                        h.browse(gpui::NavigationDirection::Back, cx)
                                    }
                                })
                                .w(px(32.))
                                .h(px(32.))
                                .child(text("×", 22., QUIET)),
                            )
                        },
                    ))
                    .child(
                        column()
                            .id(SharedString::from(key))
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(content.flex_shrink_0()),
                    ),
            )
    }
}

impl Render for Hub {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_epoch != self.epoch {
            self.focus_epoch = self.epoch;
            window.focus(&self.root_focus, cx);
        }
        let viewport = window.viewport_size();
        let narrow = viewport.width < px(820.);
        let padding = if narrow { 16. } else { 30. };
        let frame_height = if client_decorations(window) {
            TITLE_HEIGHT
        } else {
            0.
        };
        let compact = viewport.height < px(590.);
        let top = if compact { 12. } else { 26. };
        let heading = 36.;
        let gap = if compact { 10. } else { 20. };
        self.body_height = f32::from(viewport.height) - frame_height - top - heading - gap;
        self.body_width = f32::from(viewport.width) - sidebar_width(narrow) - 2. * padding;
        let footer = match self.page {
            1 if self.nas_busy() => Some(self.nas_task_bar(cx)),
            1 => Some(self.task_status_bar(cx)),
            5 => self.remote_status_bar(cx),
            _ => None,
        };
        if footer.is_some() {
            self.body_height -= STATUS_HEIGHT;
        }
        let body = match self.page {
            0 => self.devices(cx),
            1 => self.transfers(cx),
            2 => self.ssh_page(cx),
            3 => self.disks_page(cx),
            4 => self.analyzer_page(cx),
            5 => self.files_page(cx),
            _ => self.settings(cx),
        };
        let header = row()
            .h(px(heading))
            .mb(px(gap))
            .flex_shrink_0()
            .child(strong(NAV[self.page].1, 25.))
            .child(spacer())
            .when(self.page == 4, |v| {
                v.child(button("setup", "权限与依赖", cx, |h, _, cx| {
                    h.open_setup(cx)
                }))
            })
            .when(self.page == 0, |v| {
                v.child(primary("add", "＋  添加设备", cx, |h, _, cx| {
                    h.edit_device(json!({}), cx)
                }))
            });
        let header = if self.page == 4 {
            self.maintenance_header(header, cx)
        } else {
            header
        };
        let content = div()
            .id("window")
            .track_focus(&self.root_focus)
            .relative()
            .size_full()
            .flex()
            .bg(rgb(0xf5f8fa))
            .text_color(rgb(INK))
            .font_family(if cfg!(windows) {
                "Microsoft YaHei UI"
            } else if cfg!(target_os = "macos") {
                "PingFang SC"
            } else {
                "Noto Sans CJK SC"
            })
            .on_any_mouse_down(cx.listener(Self::mouse_navigation))
            .on_scroll(cx.listener(|h, _, _, cx| {
                if h.analyzer.dismiss_menu() {
                    cx.notify();
                }
            }))
            .on_key_down(cx.listener(|h, event: &gpui::KeyDownEvent, window, cx| {
                if !event.is_held
                    && !event.prefer_character_input
                    && let Some(direction) =
                        navigation::key_direction(&event.keystroke.key, event.keystroke.modifiers)
                {
                    h.browse(direction, cx);
                }
                match event.keystroke.key.as_str() {
                    "escape"
                        if !event.is_held
                            && (h.analyzer.menu_open()
                                || h.confirm_box.is_some()
                                || !h.modal.is_empty()) =>
                    {
                        h.browse(gpui::NavigationDirection::Back, cx)
                    }
                    "tab" => {
                        if event.keystroke.modifiers.shift {
                            window.focus_prev(cx)
                        } else {
                            window.focus_next(cx)
                        }
                    }
                    _ => (),
                }
            }))
            .child(self.sidebar(narrow, compact, cx))
            .child(
                column()
                    .min_w_0()
                    .flex_1()
                    .h_full()
                    .pt(px(top))
                    .px(px(padding))
                    .child(header)
                    .child(
                        column()
                            .id(("scroll", self.page))
                            .track_scroll(match self.page {
                                4 => &self.analyzer.scroll,
                                5 => &self.browser.scroll,
                                _ => &self.page_scroll[self.page],
                            })
                            .min_h_0()
                            .flex_1()
                            .overflow_y_scroll()
                            .child(body.flex_shrink_0()),
                    )
                    .children(footer),
            )
            .when(
                self.page == 4 && self.modal.is_empty() && self.confirm_box.is_none(),
                |v| v.children(self.disk_menu(cx)),
            )
            .when(!self.modal.is_empty() || self.confirm_box.is_some(), |v| {
                v.child(self.dialog(cx))
            })
            .when(!self.note.is_empty(), |v| {
                v.child(
                    action("banner", cx, |h, _, _| h.note.clear())
                        .absolute()
                        .left(px(32.))
                        .right(px(32.))
                        .bottom(px(10.))
                        .py(px(10.))
                        .px(px(16.))
                        .shadow_lg()
                        .bg(rgb(0x254958))
                        .hover(|s| s.bg(rgb(0x163843)))
                        .child(text(self.note.clone(), 14., WHITE).flex_1())
                        .child(text("关闭", 13., MINT)),
                )
            });
        #[cfg(target_os = "linux")]
        if client_decorations(window) {
            return client_frame(content, window, cx).into_any_element();
        }
        content.into_any_element()
    }
}

fn main() -> anyhow::Result<()> {
    if remote_space::capacity_helper()? {
        return Ok(());
    }
    let (client, data, events) = bridge::Client::connect()?;
    application()
        .with_assets(icons::Icons)
        .run(move |cx: &mut App| {
            input::bind(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit()
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1060.), px(680.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(690.), px(460.))),
                    app_id: Some("io.github.sfdsv.lanhub".into()),
                    titlebar: Some(TitlebarOptions {
                        title: Some("LANHub".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                move |window, cx| cx.new(|cx| Hub::new(client, data, events, window, cx)),
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
    Ok(())
}
