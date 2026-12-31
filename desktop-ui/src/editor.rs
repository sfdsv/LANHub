//! File sending and clipboard trust are separate grants. Browsing reads a
//! directory; only the explicit write test may create a missing destination.
use super::*;
use crate::navigation::Trail;
use gpui::NavigationDirection::{self, Back};

fn new_device(host: &str) -> Value {
    json!({
        "id":"", "host":host, "name":"", "user":"", "port":0,
        "folder":"~/LANHub", "send":false, "menu":false, "text":true,
        "image":true, "direction":"both", "reconnect":true
    })
}

fn endpoint_changed(original: &Value, draft: &Value) -> bool {
    original["paired"] == true
        && ["host", "user", "port"]
            .iter()
            .any(|k| original[*k] != draft[*k])
}

fn port_value(s: &str) -> Result<u16, &'static str> {
    let s = s.trim();
    if s.is_empty() {
        Ok(0)
    } else {
        s.parse::<u16>()
            .ok()
            .filter(|v| *v > 0)
            .ok_or("端口请输入 1–65535，留空可使用 SSH 默认值。")
    }
}

fn port_text(device: &Value) -> String {
    match device["port"].as_u64().unwrap_or_default() {
        0 => String::new(),
        port => port.to_string(),
    }
}

fn containing_dir(path: &str) -> &str {
    path.rsplit_once('/')
        .map(|(d, _)| d)
        .filter(|d| !d.is_empty())
        .unwrap_or("/")
}

fn join_path(folder: &str, entry: &str) -> String {
    format!("{}/{entry}", folder.trim_end_matches('/'))
}

#[derive(Default)]
pub(super) struct EditorState {
    original: Value,
    grants: Value,
    only_folder: bool,
    aliases: Vec<String>,
    choosing_alias: bool,
    transfer: Option<(Value, String)>,
    busy: Option<&'static str>,
    message: String,
    failed: bool,
    listing: Option<Listing>,
    trail: Trail<String>,
    generation: usize,
}

struct Listing {
    // A reply for a previous host must never show up under a newly typed one.
    source: Value,
    path: String,
    parent: String,
    entries: Vec<(String, bool)>,
    selected: Option<usize>,
}

impl Listing {
    fn matches(&self, source: &Value) -> bool {
        ["host", "port", "user", "folder"]
            .iter()
            .all(|key| self.source[*key] == source[*key])
    }

    fn new(response: Value, source: Value, selected: &str) -> Self {
        let path = s(&response["path"]);
        let mut entries = vec![];
        for key in ["folders", "files"] {
            for name in response[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                entries.push((name.to_owned(), key == "folders"));
            }
        }
        let index = entries
            .iter()
            .position(|(name, _)| join_path(&path, name) == selected);
        if let Some(i) = index {
            entries[..=i].rotate_right(1);
        }
        Self {
            source,
            path,
            parent: s(&response["parent"]),
            entries,
            selected: index.map(|_| 0),
        }
    }
}

impl EditorState {
    fn clear_listing(&mut self) {
        self.listing = None;
        self.trail.clear();
    }

    // A directory may contain thousands of entries. Keep only paths and
    // commit a move after a successful response from the same destination.
    fn show_listing(&mut self, next: Listing, travel: Option<NavigationDirection>) {
        if let Some(old) = self.listing.take() {
            if !old.matches(&next.source) {
                self.clear_listing();
            } else if old.path != next.path {
                if let Some(direction) = travel {
                    let _ = self.trail.step(old.path, direction);
                } else {
                    self.trail.visit(old.path);
                }
            }
        }
        self.listing = Some(next);
        self.generation += 1;
    }

    fn report(&mut self, message: impl Into<String>, failed: bool) {
        self.message = message.into();
        self.failed = failed;
    }
    fn set_grant(&mut self, key: &str, on: bool) {
        if key == "menu" && self.grants["send"] != true {
            return;
        }
        self.grants[key] = on.into();
        if key == "send" && !on {
            self.grants["menu"] = false.into();
        }
    }
}

impl Hub {
    fn editor_changed(&self, cx: &App) -> bool {
        let e = &self.editor;
        let original = if s(&e.original["id"]).is_empty() {
            new_device(&s(&e.original["host"]))
        } else {
            e.original.clone()
        };
        // Compare raw inputs too, so even an unfinished invalid port is protected.
        e.grants != original
            || ["host", "user", "folder", "name"]
                .iter()
                .any(|key| self.get(key, cx) != s(&original[*key]))
            || self.get("port", cx) != port_text(&original)
    }

    fn visible_listing(&self, cx: &App) -> Option<&Listing> {
        let tree = self.editor.listing.as_ref()?;
        if self.editor.transfer.is_some()
            || self
                .device_fields(cx)
                .is_ok_and(|draft| tree.matches(&draft))
        {
            Some(tree)
        } else {
            None
        }
    }

    pub(super) fn editor_navigation(
        &mut self,
        direction: NavigationDirection,
        cx: &mut Context<Self>,
    ) {
        if self.editor.busy.is_some() {
            self.note = "请等待当前设备操作完成。".into();
        } else if self.editor.choosing_alias {
            if direction == Back {
                self.editor.choosing_alias = false;
            }
        } else if self.visible_listing(cx).is_some() {
            if let Some(path) = self.editor.trail.target(direction).cloned() {
                self.read_directory(path, Some(direction), cx);
            } else if direction == Back {
                if self.editor.transfer.is_some() {
                    self.close(cx);
                } else {
                    self.editor.clear_listing();
                    self.editor.report("", false);
                }
            }
        } else if direction == Back {
            self.dismiss_editor(cx);
        }
    }

    pub(super) fn dismiss_editor(&mut self, cx: &mut Context<Self>) {
        if self.editor.busy.is_some() {
            self.note = "请等待当前设备操作完成。".into();
        } else if self.editor.transfer.is_some() || !self.editor_changed(cx) {
            self.close(cx);
        } else {
            self.confirm_leave(cx);
        }
    }

    pub(super) fn edit_device(&mut self, device: Value, cx: &mut Context<Self>) {
        self.show_device_editor(device, false, cx)
    }

    pub(super) fn edit_folder(&mut self, device: Value, cx: &mut Context<Self>) {
        self.show_device_editor(device, true, cx)
    }

    fn show_device_editor(&mut self, device: Value, only_folder: bool, cx: &mut Context<Self>) {
        let existing = !s(&device["id"]).is_empty();
        self.begin(
            if only_folder {
                "editor-修改接收目录"
            } else if existing {
                "editor-编辑设备与权限"
            } else {
                "editor-添加设备"
            },
            cx,
        );
        let grants = if existing {
            device.clone()
        } else {
            new_device(&s(&device["host"]))
        };
        for key in ["host", "name", "user", "folder"] {
            self.set(key, s(&grants[key]), cx)
        }
        self.set("port", port_text(&grants), cx);
        self.editor = EditorState {
            original: device,
            grants,
            only_folder,
            ..Default::default()
        };
        if !only_folder {
            let epoch = self.epoch;
            self.call("aliases", json!({}), cx, move |h, result, _| {
                if h.epoch != epoch {
                    return;
                }
                match result {
                    Ok(rows) => {
                        h.editor.aliases = rows
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    }
                    Err(e) => h.editor.report(e, true),
                }
            });
        }
    }

    fn device_fields(&self, cx: &App) -> Result<Value, &'static str> {
        let mut d = self.editor.grants.clone();
        for key in ["host", "name", "user", "folder"] {
            d[key] = self.get(key, cx).trim().into();
        }
        d["port"] = port_value(&self.get("port", cx))?.into();
        if s(&d["host"]).is_empty() {
            return Err("请输入 SSH 目标或从 SSH 配置导入。");
        }
        Ok(d)
    }

    fn edit_request(&mut self, op: &'static str, cx: &mut Context<Self>) {
        if self.editor.busy.is_some() {
            return;
        }
        let draft = match self.device_fields(cx) {
            Ok(d) => d,
            Err(e) => return self.editor.report(e, true),
        };
        if op == "save" && draft["folder"] == "" {
            return self.editor.report("请填写接收目录", true);
        }
        let prompt = if op == "trust" {
            Some((
                "核对 SSH 指纹",
                format!(
                    "将用系统 SSH 在终端连接「{}」。请与管理员核对 SHA256 指纹后再输入 yes。",
                    s(&draft["host"])
                ),
            ))
        } else if op == "save" && endpoint_changed(&self.editor.original, &draft) {
            Some((
                "更改文件发送目标",
                "此操作会修改 SSH 目标，已配对的剪贴板端点保持不变。确认继续？".to_string(),
            ))
        } else {
            None
        };
        let epoch = self.epoch;
        let run = move |h: &mut Hub, cx: &mut Context<Hub>| {
            if h.epoch == epoch {
                h.editor_call(op, json!({"device":draft}), None, cx);
            }
        };
        if let Some((title, message)) = prompt {
            self.confirm(title, message, cx, run)
        } else {
            run(self, cx)
        }
    }

    fn editor_call(
        &mut self,
        op: &'static str,
        args: Value,
        travel: Option<NavigationDirection>,
        cx: &mut Context<Self>,
    ) {
        if self.editor.busy.is_some() {
            return;
        }
        let epoch = self.epoch;
        let source = if op == "browse" {
            self.device_fields(cx).unwrap_or_default()
        } else {
            Value::Null
        };
        self.editor.busy = Some(op);
        self.editor.choosing_alias = false;
        self.editor.report("", false);
        self.call(op, args, cx, move |h, result, cx| {
            if op == "save" && result.is_ok() {
                h.refresh(cx)
            }
            if h.epoch != epoch {
                return;
            }
            let e = &mut h.editor;
            e.busy = None;
            match result {
                Err(error) => e.report(error, true),
                Ok(_) if op == "save" => {
                    h.note = if !e.only_folder {
                        "设备已保存"
                    } else if e.original["paired"] == true && e.original["send"] == true {
                        "接收目录已保存，正在通知对方"
                    } else {
                        "接收目录已保存"
                    }
                    .to_string();
                    h.close(cx);
                }
                Ok(response) if matches!(op, "remote" | "browse") => {
                    let selected = e
                        .transfer
                        .as_ref()
                        .map(|(_, path)| path.as_str())
                        .unwrap_or_default();
                    let listing = Listing::new(response, source, selected);
                    e.show_listing(listing, travel);
                }
                Ok(_) if op == "trust" => e.report("已打开 SSH 终端，请核对指纹。", false),
                Ok(message) => e.report(s(&message), false),
            }
        });
    }

    pub(super) fn browse_remote(&mut self, task: Value, path: String, cx: &mut Context<Self>) {
        self.begin("editor-查看远程目录", cx);
        let folder = containing_dir(&path).to_string();
        self.editor = EditorState {
            transfer: Some((task, path)),
            ..Default::default()
        };
        self.read_directory(folder, None, cx);
    }

    fn read_directory(
        &mut self,
        path: String,
        travel: Option<NavigationDirection>,
        cx: &mut Context<Self>,
    ) {
        if let Some((task, _)) = &self.editor.transfer {
            self.editor_call(
                "remote",
                json!({"record":task["id"],"path":path}),
                travel,
                cx,
            );
        } else {
            let mut draft = match self.device_fields(cx) {
                Ok(draft) => draft,
                Err(e) => return self.editor.report(e, true),
            };
            draft["folder"] = path.into();
            self.editor_call("browse", json!({"device":draft}), travel, cx);
        }
    }

    fn select_folder(&mut self, path: String, cx: &mut Context<Self>) {
        if self.editor.busy.is_some() {
            return;
        }
        self.set("folder", path, cx);
        self.editor.clear_listing();
        self.editor.report("", false);
    }

    fn editor_feedback(&self) -> Div {
        let e = &self.editor;
        if let Some(op) = e.busy {
            return text(
                match op {
                    "browse" | "remote" => "正在读取远程目录…",
                    "save" => "正在保存…",
                    "probe" => "正在测试连接和写入…",
                    _ => "正在处理 SSH 请求…",
                },
                13.,
                TEAL,
            );
        }
        if e.message.is_empty() {
            div()
        } else {
            text(
                e.message.clone(),
                13.,
                if e.failed { 0xad312c } else { TEAL },
            )
        }
    }

    fn directory_listing(&self, cx: &mut Context<Self>) -> Div {
        let Some(tree) = self.visible_listing(cx) else {
            return div();
        };
        let remote = self.editor.transfer.is_some();
        let parent = tree.parent.clone();
        let path = tree.path.clone();
        let up = !parent.is_empty() && parent != path && path != "/";
        let header = row()
            .gap(px(8.))
            .w_full()
            .child(text(path.clone(), 13., INK).flex_1().min_w_0().truncate())
            .when(!remote, |r| {
                r.child(button(
                    "select-current",
                    "选择此目录",
                    cx,
                    move |h, _, cx| h.select_folder(path.clone(), cx),
                ))
            });
        let content = column().gap(px(6.)).child(header).when(up, |r| {
            r.child(
                parent_row("editor-up", cx, move |h, _, cx| {
                    h.read_directory(parent.clone(), None, cx)
                })
                .px(px(6.))
                .h(px(38.)),
            )
        });
        if tree.entries.is_empty() {
            return content.child(text(
                if remote {
                    "此目录为空"
                } else {
                    "没有子目录"
                },
                13.,
                QUIET,
            ));
        }
        // Render only visible rows. A server may return up to 5,000 names.
        let id = ("editor-items", self.editor.generation);
        let entries = gpui::uniform_list(
            id,
            tree.entries.len(),
            cx.processor(move |h, range: std::ops::Range<usize>, _, cx| {
                let Some(view) = h.editor.listing.as_ref() else {
                    return vec![];
                };
                range
                    .filter_map(|i| {
                        let (name, is_folder) = view.entries.get(i)?;
                        let full = join_path(&view.path, name);
                        let folder = full.clone();
                        let label = row()
                            .flex_1()
                            .min_w_0()
                            .gap(px(9.))
                            .child(icon(
                                if *is_folder { "folder" } else { "clipboard" },
                                17.,
                                if *is_folder { TEAL } else { QUIET },
                            ))
                            .child(text(name.clone(), 14., INK).truncate().flex_1());
                        let mut line = row()
                            .w_full()
                            .h(px(38.))
                            .gap(px(6.))
                            .px(px(6.))
                            .rounded(px(6.))
                            .when(view.selected == Some(i), |r| r.bg(rgb(0xe1f4f1)));
                        if *is_folder {
                            line = line.child(
                                action(("enter-folder", i), cx, move |h, _, cx| {
                                    h.read_directory(folder.clone(), None, cx)
                                })
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .child(label),
                            );
                        } else {
                            line = line.child(label);
                        }
                        Some(line.when(remote, |r| {
                            r.child(icon_action(
                                ("copy-path", i),
                                "copy",
                                "复制路径",
                                cx,
                                move |h, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        full.clone(),
                                    ));
                                    h.editor.report("已复制远程路径", false);
                                },
                            ))
                        }))
                    })
                    .collect()
            }),
        )
        .h(px(if remote { 280. } else { 152. }))
        .w_full()
        .flex_shrink_0();
        content.child(entries)
    }

    fn editor_grant(&self, key: &'static str, label: &'static str, cx: &mut Context<Self>) -> Div {
        let enabled =
            self.editor.busy.is_none() && (key != "menu" || self.editor.grants["send"] == true);
        let on = self.editor.grants[key] == true
            && (key != "menu" || self.editor.grants["send"] == true);
        row()
            .gap(px(8.))
            .when(!enabled, |r| r.opacity(0.45))
            .child(switch(key, on, cx, move |h, _, _| {
                if enabled {
                    h.editor.set_grant(key, !on)
                }
            }))
            .child(text(label, 13., INK))
    }

    fn editor_connection(&self, cx: &mut Context<Self>) -> Div {
        let e = &self.editor;
        let mut content = column().gap(px(10.)).child(
            row()
                .items_end()
                .gap(px(10.))
                .child(
                    column()
                        .flex_1()
                        .min_w_0()
                        .child(self.field("host", "SSH 别名或地址", cx)),
                )
                .child(button(
                    "aliases",
                    if e.choosing_alias {
                        "收起列表"
                    } else {
                        "从 SSH 导入"
                    },
                    cx,
                    |h, _, _| {
                        if h.editor.busy.is_none() {
                            h.editor.choosing_alias = !h.editor.choosing_alias;
                        }
                    },
                )),
        );
        if e.choosing_alias {
            if e.aliases.is_empty() {
                content = content.child(text("暂无别名，请输入主机地址。", 13., QUIET));
            } else {
                content = content.child(
                    gpui::uniform_list(
                        "alias-list",
                        e.aliases.len(),
                        cx.processor(|h, range: std::ops::Range<usize>, _, cx| {
                            range
                                .filter_map(|i| {
                                    let alias = h.editor.aliases.get(i)?.clone();
                                    let label = alias.clone();
                                    Some(
                                        action(("edit-alias", i), cx, move |h, _, cx| {
                                            h.set("host", alias.clone(), cx);
                                            h.editor.choosing_alias = false;
                                            h.editor.clear_listing();
                                            h.editor.report("", false);
                                        })
                                        .h(px(32.))
                                        .px(px(8.))
                                        .w_full()
                                        .justify_start()
                                        .child(text(label, 14., TEAL)),
                                    )
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .h(px((e.aliases.len().min(4) * 32) as f32))
                    .w_full()
                    .flex_shrink_0(),
                );
            }
        }
        content
            .child(
                row()
                    .gap(px(10.))
                    .child(column().flex_1().min_w_0().child(self.field(
                        "name",
                        "显示名称 · 可选",
                        cx,
                    )))
                    .child(
                        column()
                            .w(px(152.))
                            .child(self.field("user", "用户名 · 可选", cx)),
                    )
                    .child(
                        column()
                            .w(px(100.))
                            .child(self.field("port", "端口 · 自动", cx)),
                    ),
            )
            .child(
                row()
                    .gap(px(28.))
                    .child(self.editor_grant("send", "允许发送文件", cx))
                    .child(self.editor_grant("menu", "右键发送", cx)),
            )
    }

    fn editor_clipboard(&self, cx: &mut Context<Self>) -> Div {
        let e = &self.editor;
        let mut directions = row()
            .gap(px(7.))
            .child(strong("剪贴板同步", 15.))
            .child(spacer());
        for (key, label) in [("both", "双向"), ("send", "仅发送"), ("receive", "仅接收")] {
            let selected = e.grants["direction"] == key;
            directions = directions.child(
                action(
                    (
                        "sync-direction",
                        match key {
                            "send" => 1usize,
                            "receive" => 2,
                            _ => 0,
                        },
                    ),
                    cx,
                    move |h, _, _| {
                        if h.editor.busy.is_none() {
                            h.editor.grants["direction"] = key.into()
                        }
                    },
                )
                .h(px(32.))
                .px(px(11.))
                .rounded(px(8.))
                .when(selected, |r| r.bg(rgb(0xd9f1ec)))
                .child(text(label, 13., if selected { TEAL } else { QUIET })),
            );
        }
        column()
            .border_t_1()
            .border_color(rgb(BORDER))
            .pt(px(12.))
            .gap(px(10.))
            .child(directions)
            .child(
                row()
                    .gap(px(19.))
                    .child(self.editor_grant("text", "文本", cx))
                    .child(self.editor_grant("image", "图片", cx))
                    .child(self.editor_grant("reconnect", "自动重连", cx)),
            )
            .child(text(
                if e.original["paired"] == true {
                    format!("已配对端点  {}", s(&e.original["endpoint"]))
                } else {
                    "导入 SSH 不会开启同步，保存后需另行配对。".into()
                },
                13.,
                QUIET,
            ))
    }

    pub(super) fn editor_dialog(&self, cx: &mut Context<Self>) -> Div {
        let e = &self.editor;
        let content = column().w_full().gap(px(12.));
        if let Some((task, path)) = &e.transfer {
            let initial = containing_dir(path).to_owned();
            return content
                .child(strong(format!("发送到  {}", s(&task["target"])), 15.))
                .child(self.directory_listing(cx))
                .child(self.editor_feedback())
                .when(e.failed, |v| {
                    v.child(row().justify_end().child(button(
                        "retry-directory",
                        "返回发送目录",
                        cx,
                        move |h, _, cx| h.read_directory(initial.clone(), None, cx),
                    )))
                })
                .when(e.busy.is_some(), |v| {
                    v.child(row().justify_end().child(button(
                        "close-remote",
                        "停止等待",
                        cx,
                        |h, _, cx| h.close(cx),
                    )))
                });
        }
        let mut buttons = row().gap(px(10.));
        if !e.only_folder {
            buttons = buttons
                .child(button("resolve", "解析 SSH", cx, |h, _, cx| {
                    h.edit_request("resolve", cx)
                }))
                .child(button("trust", "核对指纹", cx, |h, _, cx| {
                    h.edit_request("trust", cx)
                }));
        } else {
            buttons = buttons.child(button(
                "default-folder",
                "恢复默认目录",
                cx,
                |h, _, cx| h.select_folder("~/LANHub".into(), cx),
            ));
        }
        buttons = buttons.child(button("probe", "测试连接和写入", cx, |h, _, cx| {
            h.edit_request("probe", cx)
        }));
        content
            .child(if e.only_folder {
                text(
                    format!(
                        "「{}」后续接收的文件将存入此目录，原有文件不移动。",
                        s(&e.original["name"])
                    ),
                    14.,
                    QUIET,
                )
            } else {
                self.editor_connection(cx)
            })
            .child(
                row()
                    .gap(px(10.))
                    .items_end()
                    .child(column().min_w_0().flex_1().child(self.field(
                        "folder",
                        "对方接收目录",
                        cx,
                    )))
                    .child(button("browse", "浏览", cx, |h, _, cx| {
                        h.edit_request("browse", cx)
                    })),
            )
            .child(text(
                "例如 ~/LANHub 或 D:/LANHub。发送和测试写入会创建缺失的目录。",
                13.,
                QUIET,
            ))
            .when(e.listing.is_some(), |d| d.child(self.directory_listing(cx)))
            .child(buttons)
            .when(e.busy.is_some() || !e.message.is_empty(), |d| {
                d.child(self.editor_feedback())
            })
            .when(!e.only_folder, |d| d.child(self.editor_clipboard(cx)))
            .child(
                row()
                    .gap(px(10.))
                    .justify_end()
                    .when(e.busy.is_some() && e.busy != Some("save"), |r| {
                        r.child(button("cancel-editor", "停止等待", cx, |h, _, cx| {
                            if h.editor_changed(cx) {
                                h.confirm_leave(cx)
                            } else {
                                h.close(cx)
                            }
                        }))
                    })
                    .when(e.busy.is_none(), |r| {
                        r.child(primary("save-editor", "保存", cx, |h, _, cx| {
                            h.edit_request("save", cx)
                        }))
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::NavigationDirection::Forward;

    fn directory(host: &str, path: &str) -> Listing {
        Listing::new(json!({"path":path}), new_device(host), "")
    }

    #[test]
    fn editor_browses_visited_directories_and_discards_an_abandoned_branch() {
        let mut e = EditorState::default();
        e.show_listing(directory("lab", "/a/b"), None);
        e.show_listing(directory("lab", "/a"), None);
        assert_eq!(e.trail.target(Back).unwrap(), "/a/b");
        e.show_listing(directory("lab", "/a/b"), Some(Back));
        assert!(e.trail.target(Back).is_none());
        assert_eq!(e.trail.target(Forward).unwrap(), "/a");
        e.show_listing(directory("lab", "/a"), Some(Forward));
        e.show_listing(directory("lab", "/a/b"), Some(Back));
        e.show_listing(directory("lab", "/a/b/资料"), None);
        assert!(e.trail.target(Forward).is_none());
        assert_eq!(e.trail.target(Back).unwrap(), "/a/b");
    }

    #[test]
    fn directory_history_is_scoped_to_the_current_device_and_picker() {
        let mut e = EditorState::default();
        e.show_listing(directory("lab", "/a"), None);
        e.show_listing(directory("lab", "/a/b"), None);
        e.show_listing(directory("office", "/a/b"), None);
        assert!(e.trail.target(Back).is_none());
        e.show_listing(directory("office", "/a"), None);
        e.clear_listing();
        assert!(e.listing.is_none());
        assert!(e.trail.target(Back).is_none());
    }

    #[test]
    fn imports_never_grant_sending_and_revocation_clears_menu() {
        let mut e = EditorState {
            grants: new_device("server"),
            ..Default::default()
        };
        assert_eq!(e.grants["host"], "server");
        assert_eq!(e.grants["send"], false);
        e.set_grant("menu", true);
        assert_eq!(e.grants["menu"], false);
        e.set_grant("send", true);
        e.set_grant("menu", true);
        assert_eq!(e.grants["menu"], true);
        e.set_grant("send", false);
        assert_eq!(e.grants["menu"], false);
    }

    #[test]
    fn only_ssh_retargeting_of_paired_devices_requires_consent() {
        let mut original = new_device("lab");
        original["paired"] = true.into();
        let mut d = original.clone();
        d["folder"] = "/数据".into();
        assert!(!endpoint_changed(&original, &d));
        d["port"] = 10040.into();
        assert!(endpoint_changed(&original, &d));
        assert_eq!(port_value(" "), Ok(0));
        assert!(port_value("65536").is_err());
    }

    #[test]
    fn remote_browse_retains_a_single_separator_and_finds_selected_file() {
        assert_eq!(containing_dir("/a"), "/");
        assert_eq!(join_path("/", "资料"), "/资料");
        let tree = Listing::new(
            json!({"path":"/D:/资料","parent":"/D:","folders":["目录"],"files":["a","中文 1"]}),
            Value::Null,
            "/D:/资料/中文 1",
        );
        assert_eq!(tree.selected, Some(0));
        assert_eq!(tree.entries[0], ("中文 1".into(), false));
        assert_eq!(tree.entries[1], ("目录".into(), true));
    }
}
