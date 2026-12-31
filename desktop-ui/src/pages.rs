use super::*;
use crate::pagination::Page;
use gpui::{ExternalPaths, PathPromptOptions};

const DEVICE_TOOLS: f32 = 34.;
const CLIPBOARD_CARD: f32 = 64.;

#[derive(Clone, Copy)]
struct DeviceSpacing {
    gap: f32,
    pad: f32,
    row_gap: f32,
}

impl DeviceSpacing {
    // Two header lines, the folder action, both borders and the divider.
    fn stride(self) -> f32 {
        43. + 30. + 3. + 2. * (self.pad + self.row_gap) + self.gap
    }
}

fn device_page(
    total: usize,
    anchor: usize,
    height: f32,
    share_height: f32,
) -> (Page, DeviceSpacing) {
    let fit = |spacing: DeviceSpacing| {
        let extra = if share_height > 0. {
            share_height + spacing.gap
        } else {
            0.
        };
        // The final card has no trailing gap.
        let room = height - DEVICE_TOOLS - CLIPBOARD_CARD - spacing.gap - extra;
        Page::fit(total, anchor, room, spacing.stride())
    };
    let normal = DeviceSpacing {
        gap: 12.,
        pad: 9.,
        row_gap: 6.,
    };
    let page = fit(normal);
    if page.pages > 1 {
        let compact = DeviceSpacing {
            gap: 8.,
            pad: 4.,
            row_gap: 3.,
        };
        let denser = fit(compact);
        if denser.size > page.size {
            return (denser, compact);
        }
    }
    (page, normal)
}

fn items(data: &Value) -> &[Value] {
    data.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(super) fn paired(data: &Value) -> impl Iterator<Item = &Value> {
    items(&data["devices"])
        .iter()
        .filter(|d| d["paired"] == true && d["id"].as_str().is_some_and(|id| !id.is_empty()))
}

// Recheck public pairing fields before granting access. Only the tray has the
// certificate. Ignore unrelated activity like inbox status changes.
pub(super) fn current_pair<'a>(data: &'a Value, peer: &Value) -> Option<&'a Value> {
    if data["standalone"] == true || peer["paired"] != true {
        return None;
    }
    paired(data).find(|d| {
        ["id", "name", "role", "endpoint"]
            .iter()
            .all(|&key| d[key] == peer[key])
    })
}

fn clipboard_matches(data: &Value, peer: &Value) -> bool {
    current_pair(data, peer).is_some_and(|d| {
        ["direction", "text", "image"]
            .iter()
            .all(|&key| d[key] == peer[key])
    })
}

fn clipboard_route(peer: &Value) -> String {
    let side = match peer["role"].as_str() {
        Some("listen") => "本机监听",
        Some("connect") => "连接对方",
        _ => return "请核对配对信息".into(),
    };
    match s(&peer["endpoint"]).parse::<std::net::SocketAddr>() {
        Ok(endpoint) => format!("{side} {endpoint}"),
        Err(_) => "配对地址无效，请重新配对".into(),
    }
}

impl Hub {
    fn confirm_clipboard(&mut self, peer: Value, cx: &mut Context<Self>) {
        self.confirm(
            format!("启用剪贴板同步 · {}", s(&peer["name"])),
            "密码、令牌和截图也可能传给对方。请在两端都开启同步，连接后再复制新内容。键鼠共享需单独开启。",
            cx,
            move |h, cx| {
                h.close(cx);
                if clipboard_matches(&h.data, &peer) {
                    h.run("activate", json!({"deviceId":peer["id"]}), cx);
                } else {
                    h.note = "配对或同步设置已变化，请重新选择设备。".into();
                    h.refresh(cx);
                }
            },
        )
    }

    fn confirm_drop(&mut self, device: &Value, files: &ExternalPaths, cx: &mut Context<Self>) {
        if self.page != 0
            || self.picking
            || self.confirm_box.is_some()
            || !self.modal.is_empty()
            || device["send"] != true
            || self.data["standalone"] == true
        {
            return;
        }
        let paths = files.paths();
        if paths.is_empty()
            || paths.iter().any(|p| {
                !p.is_absolute()
                    || p.file_name().is_none()
                    || p.to_str().is_none_or(|s| s.chars().any(char::is_control))
            })
        {
            self.note = "请拖入本地文件或文件夹，路径须为有效文字。".into();
            cx.notify();
            return;
        }
        // No stat or canonicalization on the render thread, even for a
        // disconnected network drive. The transfer worker checks every node.
        let preview = paths
            .iter()
            .take(4)
            .map(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                if name.chars().count() > 72 {
                    format!("{}…", name.chars().take(72).collect::<String>())
                } else {
                    name.into_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let folder = device["folder"]
            .as_str()
            .filter(|f| !f.is_empty())
            .unwrap_or("~/LANHub");
        let message = format!(
            "目标设备　{}（{}）\n接收目录　{folder}\n\n{preview}{}\n\n同名项目会自动重命名。",
            s(&device["name"]),
            s(&device["host"]),
            if paths.len() > 4 {
                format!("\n另有 {} 项", paths.len() - 4)
            } else {
                String::new()
            }
        );
        let args = json!({"deviceId":device["id"],"paths":paths,
            "expected":{"host":device["host"],"port":device["port"],"user":device["user"],"folder":device["folder"]}});
        self.confirm(
            format!("发送 {} 项", paths.len()),
            message,
            cx,
            move |h, cx| h.run("send", args, cx),
        );
    }

    pub(super) fn inbox(&mut self, cx: &mut Context<Self>) {
        let entries = items(&self.data["inboxes"]);
        if let Some(first) = entries.first() {
            if entries.iter().any(|v| v["path"] != first["path"]) {
                self.begin("inbox-选择接收目录", cx)
            } else {
                self.run("inbox", json!({"deviceId":first["deviceId"]}), cx)
            }
        } else {
            self.run("inbox", json!({}), cx)
        }
    }

    pub(super) fn choose_device(&mut self, folder: bool, cx: &mut Context<Self>) {
        self.folder = folder;
        self.begin("send-选择发送目标", cx);
    }
    fn pick(&mut self, id: Value, folder: bool, cx: &mut Context<Self>) {
        if self.picking {
            return;
        }
        self.picking = true;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: !folder,
            prompt: Some(
                if folder {
                    "发送文件夹"
                } else {
                    "发送文件"
                }
                .into(),
            ),
        });
        cx.spawn(async move |this, cx| {
            let result = picker.await;
            let _ = this.update(cx, |h, cx| {
                h.picking = false;
                match result {
                    Ok(Ok(Some(paths))) if !paths.is_empty() => {
                        if paths.iter().any(|p| p.to_str().is_none()) {
                            h.note = "选择的路径含无法显示的字符。".into();
                        } else {
                            h.run("send", json!({"deviceId":id,"paths":paths}), cx);
                        }
                    }
                    Ok(Ok(_)) => (),
                    _ => h.note = "无法打开系统文件选择器，请检查桌面会话。".into(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn choices(&self, cx: &mut Context<Self>) -> Div {
        let mut form = column().gap(px(9.));
        if self.modal.starts_with("clipboard-") {
            if paired(&self.data).next().is_none() {
                return form.child(text("没有可用的配对设备，请先完成配对。", 14., QUIET));
            }
            for (i, d) in paired(&self.data).enumerate() {
                let target = d.clone();
                form = form.child(
                    action(("clip-target", i), cx, move |h, _, cx| {
                        h.confirm_clipboard(target.clone(), cx)
                    })
                    .border_1()
                    .border_color(rgb(BORDER))
                    .p(px(12.))
                    .child(info(s(&d["name"]), clipboard_route(d)))
                    .child(text("选择", 14., TEAL)),
                );
            }
            return form;
        }
        if self.modal.starts_with("device-") {
            let d = &self.selected;
            let edit = d.clone();
            let pair = d.clone();
            form = form
                .child(strong(s(&d["name"]), 16.))
                .when(d["send"] == true, |v| {
                    let target = d.clone();
                    v.child(button(
                        "browse-inbox",
                        "浏览接收目录",
                        cx,
                        move |h, _, cx| {
                            h.close(cx);
                            h.open_inbox_sftp(target.clone(), cx)
                        },
                    ))
                })
                .child({
                    let target = d.clone();
                    button("device-sent", "发送记录", cx, move |h, _, cx| {
                        h.close(cx);
                        h.sent_to(&target, cx)
                    })
                })
                .when(d["host"].as_str().is_some_and(|v| !v.is_empty()), |v| {
                    let target = d.clone();
                    v.child(button(
                        "sftp-terminal",
                        "SFTP 终端",
                        cx,
                        move |h, _, cx| {
                            h.close(cx);
                            h.open_terminal(terminal::Client::Sftp, &target, cx)
                        },
                    ))
                })
                .child(button("edit", "编辑设备", cx, move |h, _, cx| {
                    h.edit_device(edit.clone(), cx)
                }))
                .child(button(
                    "pair",
                    if d["paired"] == true {
                        "重新配对"
                    } else {
                        "配对"
                    },
                    cx,
                    move |h, _, cx| h.start_pairing(pair.clone(), cx),
                ));
            #[cfg(any(windows, target_os = "macos"))]
            if let Some(action) = self.input_share_action(d, cx) {
                form = form.child(action);
            }
            if d["paired"] == true
                && !(self.data["active"] == d["id"] && self.data["enabled"] == true)
            {
                let peer = d.clone();
                form = form.child(button(
                    "activate",
                    "切换剪贴板",
                    cx,
                    move |h, _, cx| h.confirm_clipboard(peer.clone(), cx),
                ));
            }
            for (op, label, warning) in [
                (
                    "unpair",
                    "解除配对",
                    "停止与此设备的剪贴板和键鼠共享，保留文件发送权限。",
                ),
                (
                    "remove",
                    "删除设备",
                    "从本机移除设备和配对信息，停止与此设备的共享，保留 SSH 配置。",
                ),
            ] {
                if op != "remove" && d["paired"] != true {
                    continue;
                }
                let args = json!({"deviceId":d["id"]});
                let name = s(&d["name"]);
                form = form.child(button(op, label, cx, move |h, _, cx| {
                    let args = args.clone();
                    h.confirm(
                        format!("{} · {}", label, name),
                        warning,
                        cx,
                        move |h, cx| {
                            h.close(cx);
                            h.run(op, args, cx)
                        },
                    );
                }));
            }
            return form;
        }
        let sending = self.modal.starts_with("send-");
        let mut count = 0;
        for (i, d) in items(&self.data[if sending { "devices" } else { "inboxes" }])
            .iter()
            .enumerate()
        {
            if sending && d["send"] != true {
                continue;
            }
            count += 1;
            let id = d[if sending { "id" } else { "deviceId" }].clone();
            form = form.child(
                action(("choose", i), cx, move |h, _, cx| {
                    h.close(cx);
                    if sending {
                        h.pick(id.clone(), h.folder, cx)
                    } else {
                        h.run("inbox", json!({"deviceId":id}), cx)
                    }
                })
                .border_1()
                .border_color(rgb(BORDER))
                .p(px(12.))
                .child(icon("inbox", 21., TEAL))
                .child(info(
                    s(&d["name"]),
                    s(&d[if sending { "folder" } else { "path" }]),
                )),
            );
        }
        if count == 0 {
            form = form.child(text("请先添加设备并允许文件发送。", 14., QUIET));
        }
        form
    }

    fn clipboard_bar(&self, cx: &mut Context<Self>) -> (Div, Option<Div>) {
        let active = paired(&self.data).find(|d| d["id"] == self.data["active"]);
        let standalone = self.data["standalone"] == true;
        let can_select = !standalone && paired(&self.data).any(|d| d["id"] != self.data["active"]);
        let enabled = self.data["enabled"] == true;
        let state = connections::clipboard_state(&self.data);
        let detail = match active {
            _ if standalone => "请从托盘管理同步".into(),
            Some(d) if enabled && state != "已连接" => {
                format!("{} · {}", s(&d["name"]), clipboard_route(d))
            }
            Some(d) => s(&d["name"]),
            None if enabled => "原设备不可用，请关闭同步或切换设备".into(),
            None if can_select => "请选择同步设备".into(),
            None => "请先配对设备".into(),
        };
        let color = match state {
            "已连接" => TEAL,
            "连接中断" => 0xb84233,
            _ => QUIET,
        };
        let secondary = row()
            .gap(px(8.))
            .flex_shrink_0()
            .when(can_select, |v| {
                v.child(button(
                    "clip-choose",
                    if active.is_some() {
                        "切换设备"
                    } else {
                        "选择设备"
                    },
                    cx,
                    |h, _, cx| h.begin("clipboard-选择剪贴板同步设备", cx),
                ))
            })
            .child(
                action("connection-details", cx, |h, _, cx| {
                    h.begin("connections-连接详情", cx)
                })
                .h(px(30.))
                .px(px(6.))
                .flex_shrink_0()
                .child(text("连接详情 ›", 13., TEAL)),
            );
        // Keep pairing and the sync switch together when the sidebar expands.
        let (inline, below) = if self.body_width >= 720. {
            (Some(secondary), None)
        } else {
            (None, Some(secondary))
        };
        let card = surface()
            .py(px(8.))
            .h(px(CLIPBOARD_CARD))
            .justify_center()
            .child(
                row()
                    .gap(px(10.))
                    .child(icon("clipboard", 22., color))
                    .child(
                        column()
                            .min_w_0()
                            .flex_1()
                            .gap(px(3.))
                            .child(strong(format!("剪贴板同步  ·  {state}"), 15.).truncate())
                            .child(text(detail, 13., QUIET).truncate()),
                    )
                    .children(inline)
                    .child(button("host", "发起配对", cx, |h, _, cx| {
                        h.pair_device(json!({}), true, cx)
                    }))
                    .child(button("join", "输入配对码", cx, |h, _, cx| {
                        h.pair_device(json!({}), false, cx)
                    }))
                    .when(!standalone && active.is_some() && enabled, |v| {
                        v.child(icon_action(
                            "refresh",
                            "refresh",
                            "重新连接",
                            cx,
                            |h, _, cx| h.run("reconnect", json!({}), cx),
                        ))
                    })
                    .when(!standalone && (active.is_some() || enabled), |v| {
                        let selected = active.cloned();
                        v.child(
                            switch("clip", enabled, cx, move |h, _, cx| {
                                if enabled {
                                    h.run("enable", json!({"value":false}), cx)
                                } else if let Some(peer) = selected.clone() {
                                    h.confirm_clipboard(peer, cx)
                                }
                            })
                            .flex_shrink_0(),
                        )
                    }),
            );
        (card, below)
    }

    pub(super) fn devices(&self, cx: &mut Context<Self>) -> Div {
        let devices = items(&self.data["devices"]);
        #[cfg(any(windows, target_os = "macos"))]
        let share_height = 120.;
        #[cfg(not(any(windows, target_os = "macos")))]
        let share_height = 0.;
        let (page, spacing) = device_page(
            devices.len(),
            self.device_anchor,
            self.body_height,
            share_height,
        );
        let pager = self.disk_pager(page, devices.len(), cx, |h, anchor| {
            h.device_anchor = anchor;
            h.device_scroll.set_offset(Default::default());
        });
        let visible = &devices[page.start..page.end];
        let can_drop = self.data["standalone"] != true && visible.iter().any(|d| d["send"] == true);
        let (clipboard, secondary) = self.clipboard_bar(cx);
        let show_tools = !devices.is_empty()
            || secondary.is_some()
            || self.data["inputShare"]["followDisplay"] == true;
        let toolbar = row()
            .gap(px(8.))
            .h(px(DEVICE_TOOLS))
            .flex_shrink_0()
            .children(secondary)
            .when(self.data["inputShare"]["followDisplay"] == true, |v| {
                v.child(button("display-link", "显示器", cx, |h, _, cx| {
                    h.begin("display-显示器接线", cx)
                }))
            })
            .when(
                !devices.is_empty() && (pager.is_none() || self.body_width < 940.),
                |v| v.child(text(format!("{} 台设备", devices.len()), 13., QUIET).flex_shrink_0()),
            )
            .child(spacer())
            .when(
                can_drop && (self.body_width >= 720. || pager.is_none()),
                |v| v.child(text("拖到设备上发送", 13., QUIET).flex_shrink_0()),
            )
            .children(pager);
        let mut body = column()
            .id("device-list")
            .track_scroll(&self.device_scroll)
            .flex_1()
            .min_h_0()
            .gap(px(spacing.gap))
            .overflow_y_scroll();
        for (offset, d) in visible.iter().enumerate() {
            let i = page.start + offset;
            let can_send = d["send"] == true;
            let mut labels = vec![];
            if d["name"] != d["host"] && !s(&d["host"]).is_empty() {
                labels.push(s(&d["host"]))
            }
            labels.push(
                if !can_send {
                    "未启用发送"
                } else if d["menu"] == true {
                    "右键可发送"
                } else {
                    "允许发送"
                }
                .into(),
            );
            if d["paired"] == true {
                labels.push("已配对".into())
            }
            // Share one immutable snapshot between the card's click handlers.
            let edit = std::rc::Rc::new(d.clone());
            let menu = edit.clone();
            let details = action(("device-details", i), cx, move |h, _, cx| {
                h.selected = (*menu).clone();
                h.begin("device-设备操作", cx)
            })
            .flex_1()
            .min_w_0()
            .gap(px(10.))
            .child(
                row()
                    .size(px(38.))
                    .flex_shrink_0()
                    .rounded(px(10.))
                    .justify_center()
                    .bg(rgb(0xe4f3f1))
                    .child(icon(
                        if d["paired"] == true {
                            "screen"
                        } else {
                            "server"
                        },
                        21.,
                        TEAL,
                    )),
            )
            .child(
                column()
                    .flex_1()
                    .min_w_0()
                    .child(strong(s(&d["name"]), 16.).truncate())
                    .child(text(labels.join("  ·  "), 13., QUIET).truncate()),
            )
            .child(icon("more", 18., QUIET));
            let mut top = row().gap(px(10.)).child(details);
            if d["host"].as_str().is_some_and(|v| !v.is_empty()) {
                let target = edit.clone();
                let browse = edit.clone();
                top = top
                    .child(button(("ssh-shell", i), "SSH", cx, move |h, _, cx| {
                        h.open_terminal(terminal::Client::Ssh, &target, cx)
                    }))
                    .child(button(("sftp-files", i), "SFTP", cx, move |h, _, cx| {
                        h.open_sftp((*browse).clone(), cx)
                    }));
            }
            if can_send {
                let folder = d["id"].clone();
                let file = folder.clone();
                top = top
                    .child(
                        action(("folder", i), cx, move |h, _, cx| {
                            h.pick(folder.clone(), true, cx)
                        })
                        .size(px(34.))
                        .child(icon("folder", 20., TEAL)),
                    )
                    .child(button(("send", i), "发送文件", cx, move |h, _, cx| {
                        h.pick(file.clone(), false, cx)
                    }));
            }
            let drop_target = edit.clone();
            let inspect = edit.clone();
            body = body.child(
                surface()
                    .id(("target", i))
                    .when(can_send && self.data["standalone"] != true, |v| {
                        v.drag_over::<ExternalPaths>(|style, _, _, _| {
                            style.bg(rgb(0xe3f3f0)).border_color(rgb(TEAL))
                        })
                        .on_drop(cx.listener(
                            move |h, files: &ExternalPaths, _, cx| {
                                h.confirm_drop(&drop_target, files, cx)
                            },
                        ))
                    })
                    .gap(px(spacing.row_gap))
                    .py(px(spacing.pad))
                    .child(top)
                    .child(
                        row()
                            .gap(px(10.))
                            .border_t_1()
                            .border_color(rgb(BORDER))
                            .pt(px(spacing.row_gap))
                            .child(
                                action(("path", i), cx, move |h, _, cx| {
                                    h.edit_folder((*edit).clone(), cx)
                                })
                                .flex_1()
                                .min_w_0()
                                .px(px(7.))
                                .h(px(30.))
                                .child(icon("inbox", 17., QUIET))
                                .child(
                                    text(s(&d["folder"]), 14., INK)
                                        .flex_1()
                                        .min_w_0()
                                        .truncate(),
                                )
                                .child(text("修改目录", 14., TEAL).flex_shrink_0()),
                            )
                            .when_some(
                                d["inboxStatus"].as_str().filter(|s| !s.is_empty()),
                                |v, status| {
                                    v.child(
                                        text(status.to_owned(), 12., TEAL)
                                            .max_w(px(120.))
                                            .truncate(),
                                    )
                                },
                            )
                            .when(can_send && self.data["standalone"] != true, |v| {
                                v.child(
                                    action(("check-inbox", i), cx, move |h, _, cx| {
                                        h.check_inbox(&inspect, cx)
                                    })
                                    .px(px(7.))
                                    .h(px(30.))
                                    .child(text(
                                        "检查空间",
                                        14.,
                                        TEAL,
                                    )),
                                )
                            }),
                    ),
            );
        }
        let body = body.when(devices.is_empty(), |v| {
            v.child(surface().child(text("暂无设备，可添加 SSH 主机或配对。", 14., QUIET)))
        });
        let panel = column()
            .h(px(self.body_height))
            .gap(px(spacing.gap))
            .child(clipboard);
        #[cfg(any(windows, target_os = "macos"))]
        let panel = panel.child(
            column()
                .id("device-input-share")
                .max_h(px(share_height))
                .flex_shrink_0()
                .overflow_y_scroll()
                .child(self.input_share_card(cx).py(px(8.))),
        );
        panel.when(show_tools, |p| p.child(toolbar)).child(body)
    }

    pub(super) fn settings(&self, cx: &mut Context<Self>) -> Div {
        let auto = self.data["auto"] == true;
        let portable = self.data["portable"] == true;
        let startup = if portable {
            info("便携模式", "不注册登录自启和右键菜单")
        } else {
            info("登录自启", "关闭窗口后保留托盘和后台传输")
        };
        list()
            .child(
                surface().child(
                    row()
                        .gap(px(14.))
                        .child(icon("power", 22., QUIET))
                        .child(startup)
                        .when(!portable, |v| {
                            v.child(switch("auto", auto, cx, move |h, _, cx| {
                                h.run("auto", json!({"value":!auto}), cx)
                            }))
                        }),
                ),
            )
            .child(
                surface().child(
                    row()
                        .gap(px(14.))
                        .child(icon("shield", 22., QUIET))
                        .child(info(
                            "剪贴板隐私",
                            "密码、令牌和截图可能被同步。可在「编辑设备」限制方向和内容。",
                        )),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_spacing_fits_another_device_without_shrinking_controls() {
        let (page, spacing) = device_page(16, 0, 598., 0.);
        assert_eq!(page.end, 5);
        let (single, normal) = device_page(4, 0, 598., 0.);
        assert_eq!(single.pages, 1);
        assert!(spacing.stride() < normal.stride());
    }

    #[test]
    fn device_pages_keep_cards_below_clipboard_and_toolbar() {
        for height in [366., 440., 562., 597., 930., 1120.] {
            for extra in [0., 120.] {
                let mut seen = Vec::new();
                let mut anchor = 0;
                loop {
                    let (page, spacing) = device_page(41, anchor, height, extra);
                    let used = DEVICE_TOOLS
                        + CLIPBOARD_CARD
                        + extra
                        + (page.end - page.start) as f32 * spacing.stride()
                        + if extra > 0. {
                            2. * spacing.gap
                        } else {
                            spacing.gap
                        };
                    assert!(used <= height);
                    seen.extend(page.start..page.end);
                    let (resized, _) = device_page(41, anchor, height + 172., extra);
                    assert!((resized.start..resized.end).contains(&anchor));
                    if page.next() == page.start {
                        break;
                    }
                    anchor = page.next();
                }
                assert_eq!(seen, (0..41).collect::<Vec<_>>());
                assert_eq!(device_page(2, anchor, height, extra).0.end, 2);
                assert_eq!(device_page(0, anchor, height, extra).0.end, 0);
            }
        }
    }

    #[test]
    fn switching_peers_rechecks_visible_grants_but_ignores_unrelated_activity() {
        let peer = json!({"id":"paired","name":"Mac","paired":true,"role":"connect",
            "endpoint":"192.0.2.2:47521","text":true,"direction":"both","image":false});
        let mut data =
            json!({"devices":[peer,{"id":"other","paired":false},{"id":"","paired":true}]});
        assert_eq!(paired(&data).count(), 1);
        data["devices"][0]["inboxStatus"] = "ok".into();
        assert!(clipboard_matches(&data, &peer));
        data["devices"][0]["image"] = true.into();
        assert!(!clipboard_matches(&data, &peer));
        assert!(current_pair(&data, &peer).is_some());
        data["devices"][0]["endpoint"] = "192.0.2.8:47521".into();
        assert!(current_pair(&data, &peer).is_none());
        data["devices"][0] = peer.clone();
        data["standalone"] = true.into();
        assert!(!clipboard_matches(&data, &peer));
    }

    #[test]
    fn clipboard_uses_the_pairing_endpoint_instead_of_the_ssh_port() {
        let mut peer = json!({"role":"listen","endpoint":"192.0.2.1:47521","port":22});
        assert_eq!(clipboard_route(&peer), "本机监听 192.0.2.1:47521");
        peer["role"] = "connect".into();
        assert_eq!(clipboard_route(&peer), "连接对方 192.0.2.1:47521");
        peer["endpoint"] = "unexpected data".into();
        assert!(!clipboard_route(&peer).contains("unexpected"));
    }
}
