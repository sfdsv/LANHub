use super::*;
use gpui::{ClipboardItem, PathPromptOptions};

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
                .child(button(
                    "edit",
                    "编辑设备与权限",
                    cx,
                    move |h, _, cx| h.edit_device(edit.clone(), cx),
                ))
                .child(button(
                    "pair",
                    "发起或加入配对",
                    cx,
                    move |h, _, cx| h.start_pairing(pair.clone(), cx),
                ));
            #[cfg(any(windows, target_os = "macos"))]
            if let Some(action) = self.input_share_action(d, cx) {
                form = form.child(action);
            }
            if d["paired"] == true {
                let peer = d.clone();
                form = form.child(button(
                    "activate",
                    "切换剪贴板到此设备",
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

    pub(super) fn devices(&self, cx: &mut Context<Self>) -> Div {
        let devices = items(&self.data["devices"]);
        let active = paired(&self.data).find(|d| d["id"] == self.data["active"]);
        let standalone = self.data["standalone"] == true;
        let can_select = !standalone && paired(&self.data).any(|d| d["id"] != self.data["active"]);
        let enabled = self.data["enabled"] == true;
        let state = connections::clipboard_state(&self.data);
        let detail = match active {
            _ if standalone => "请从 LANHub 托盘管理同步。".into(),
            Some(d) if enabled && state != "已连接" => format!(
                "{}  ·  {}。请确认对方已开启同步。",
                s(&d["name"]),
                clipboard_route(d)
            ),
            Some(d) => s(&d["name"]),
            None if enabled => "原设备不可用，请关闭同步或选择其他设备。".into(),
            None if can_select => "选择已配对设备，在两端分别开启同步。".into(),
            None => "请先完成设备配对。".into(),
        };
        let body = list().child(
            surface().child(
                row()
                    .gap(px(12.))
                    .child(icon(
                        "clipboard",
                        22.,
                        if state == "已连接" { TEAL } else { QUIET },
                    ))
                    .child(info(format!("剪贴板同步  ·  {state}"), detail))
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
                    .when(!standalone && active.is_some() && enabled, |v| {
                        v.child(button("refresh", "重连", cx, |h, _, cx| {
                            h.run("reconnect", json!({}), cx)
                        }))
                    })
                    .when(!standalone && (active.is_some() || enabled), |v| {
                        let selected = active.cloned();
                        v.child(switch("clip", enabled, cx, move |h, _, cx| {
                            if enabled {
                                h.run("enable", json!({"value":false}), cx)
                            } else if let Some(peer) = selected.clone() {
                                h.confirm_clipboard(peer, cx)
                            }
                        }))
                    }),
            ),
        );
        #[cfg(any(windows, target_os = "macos"))]
        let body = body.child(self.input_share_card(cx));
        let mut body = body
            .child(
                row()
                    .gap(px(10.))
                    .child(button("host", "发起配对", cx, |h, _, cx| {
                        h.pair_device(json!({}), true, cx)
                    }))
                    .child(button("join", "输入配对码", cx, |h, _, cx| {
                        h.pair_device(json!({}), false, cx)
                    }))
                    .child(spacer())
                    .when(self.data["inputShare"]["followDisplay"] == true, |v| {
                        v.child(button("display-link", "显示器", cx, |h, _, cx| {
                            h.begin("display-显示器接线", cx)
                        }))
                    })
                    .child(button(
                        "connection-details",
                        "连接详情",
                        cx,
                        |h, _, cx| h.begin("connections-连接详情", cx),
                    )),
            )
            .child(text(format!("已配置设备  ·  {}", devices.len()), 13., QUIET).mt(px(6.)));
        for (i, d) in devices.iter().enumerate() {
            let can_send = d["send"] == true;
            let mut labels = vec![];
            if d["name"] != d["host"] && !s(&d["host"]).is_empty() {
                labels.push(s(&d["host"]))
            }
            labels.push(
                if !can_send {
                    "文件发送已关闭"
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
            let mut top = row()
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
                );
            if d["host"].as_str().is_some_and(|v| !v.is_empty()) {
                let target = edit.clone();
                let browse = edit.clone();
                top = top
                    .child(button(
                        ("ssh-shell", i),
                        "SSH 终端",
                        cx,
                        move |h, _, cx| h.open_terminal(terminal::Client::Ssh, &target, cx),
                    ))
                    .child(button(
                        ("sftp-files", i),
                        "SFTP 浏览",
                        cx,
                        move |h, _, cx| h.open_sftp((*browse).clone(), cx),
                    ));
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
            top = top.child(
                action(("menu", i), cx, move |h, _, cx| {
                    h.selected = (*menu).clone();
                    h.begin("device-设备操作", cx)
                })
                .size(px(32.))
                .child(icon("more", 20., QUIET)),
            );
            body = body.child(
                surface().gap(px(12.)).child(top).child(
                    row()
                        .gap(px(10.))
                        .border_t_1()
                        .border_color(rgb(BORDER))
                        .pt(px(10.))
                        .child(text("接收目录", 13., QUIET))
                        .child(
                            text(s(&d["folder"]), 14., INK)
                                .flex_1()
                                .min_w_0()
                                .truncate(),
                        )
                        .child(
                            text(s(&d["inboxStatus"]), 12., TEAL)
                                .max_w(px(120.))
                                .truncate(),
                        )
                        .child(
                            action(("path", i), cx, move |h, _, cx| {
                                h.edit_folder((*edit).clone(), cx)
                            })
                            .px(px(7.))
                            .h(px(30.))
                            .child(text("修改目录", 14., TEAL)),
                        ),
                ),
            );
        }
        body.when(devices.is_empty(), |v| {
            v.child(surface().child(text(
                "点击「添加设备」配置文件发送目标，或发起设备配对。",
                14.,
                QUIET,
            )))
        })
    }

    pub(super) fn transfers(&self, cx: &mut Context<Self>) -> Div {
        let mut tabs = row().gap(px(10.));
        for (i, label) in ["全部", "已接收", "已发送"].into_iter().enumerate() {
            let selected = i == self.filter;
            tabs = tabs.child(
                action(("tab", i), cx, move |h, _, _| h.filter = i)
                    .px(px(16.))
                    .h(px(34.))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .bg(rgb(if selected { 0xcce5e1 } else { WHITE }))
                    .child(text(label, 14., INK)),
            );
        }
        let mut body = list().child(tabs);
        let mut count = 0;
        for (i, t) in items(&self.data["tasks"]).iter().enumerate() {
            let incoming = t["direction"] == "in";
            if self.filter != 0 && (self.filter == 1) != incoming {
                continue;
            }
            count += 1;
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
                    if t["state"] == "失败" {
                        0xb33730
                    } else {
                        TEAL
                    },
                ));
            if t["canPause"] == true || paused {
                let args = json!({"index":t["index"]});
                head = head.child(button(
                    ("pause", i),
                    if paused { "继续传输" } else { "暂停" },
                    cx,
                    move |h, _, cx| {
                        h.run(if paused { "resume" } else { "pause" }, args.clone(), cx)
                    },
                ));
            }
            if active || paused {
                let args = json!({"index":t["index"]});
                head = head.child(button(("cancel", i), "取消", cx, move |h, _, cx| {
                    h.run("cancel", args.clone(), cx)
                }));
            }
            let mut card = surface().gap(px(9.)).child(head);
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
            for (j, item) in items(&t["paths"]).iter().enumerate() {
                let path = s(item);
                let copied = path.clone();
                let id = |action: &str| SharedString::from(format!("task-{i}-{j}-{action}"));
                let mut entry = row()
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .pt(px(10.))
                    .gap(px(7.))
                    .child(
                        column()
                            .min_w_0()
                            .flex_1()
                            .child(
                                strong(
                                    path.rsplit(['/', '\\']).next().unwrap_or("").to_owned(),
                                    14.,
                                )
                                .truncate(),
                            )
                            .child(text(path.clone(), 13., QUIET).truncate()),
                    )
                    .child(button(id("copy"), "复制路径", cx, move |h, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                        h.note = "已复制路径".into();
                    }));
                if incoming {
                    for (action, label, folder) in
                        [("locate", "定位", true), ("open", "打开", false)]
                    {
                        let args = json!({"record":t["id"],"index":j,"folder":folder});
                        entry = entry.child(button(id(action), label, cx, move |h, _, cx| {
                            h.run("openReceived", args.clone(), cx)
                        }));
                    }
                } else if self.data["standalone"] != true {
                    let task = json!({"deviceId":t["deviceId"],"id":t["id"],"target":t["target"]});
                    entry = entry.child(button(
                        id("remote"),
                        "查看远程目录",
                        cx,
                        move |h, _, cx| h.browse_remote(task.clone(), path.clone(), cx),
                    ));
                }
                card = card.child(entry);
            }
            if let Some(warning) = t["warning"].as_str() {
                card = card.child(text(warning.to_owned(), 13., 0xb85a13))
            }
            body = body.child(card);
        }
        body.when(count == 0, |v| {
            v.child(surface().child(text("暂无传输记录", 14., QUIET)))
        })
    }
    pub(super) fn settings(&self, cx: &mut Context<Self>) -> Div {
        let auto = self.data["auto"] == true;
        let portable = self.data["portable"] == true;
        list().child(surface().py(px(28.)).child(row().gap(px(14.)).child(icon("power",22.,QUIET))
            .child(info("登录后自动启动",if portable{"便携版不注册登录自启和右键菜单"}else{"关闭窗口后保留托盘和后台传输"}))
            .when(!portable,|v|v.child(switch("auto",auto,cx,move|h,_,cx|h.run("auto",json!({"value":!auto}),cx))))))
          .child(surface().py(px(28.)).child(row().gap(px(14.)).child(icon("shield",22.,QUIET))
            .child(info("剪贴板隐私","同步期间，密码、令牌和截图也可能发送至当前设备。可在设备菜单中限制方向、文字和图片。"))))
          .child(text(format!("LANHub {}   ·   Rust / GPUI",env!("CARGO_PKG_VERSION")),13.,QUIET))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
