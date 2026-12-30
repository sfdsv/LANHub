use super::*;
use gpui::{ExternalPaths, PathPromptOptions};

fn items(data: &Value) -> &[Value] {
    data.as_array().map(Vec::as_slice).unwrap_or_default()
}

impl Hub {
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
            for (op, label, warning) in [
                (
                    "activate",
                    "切换剪贴板",
                    "启用同步后，密码、令牌和截图也可能发送给这台设备。",
                ),
                (
                    "unpair",
                    "解除配对",
                    "解除剪贴板配对，保留该设备的文件发送权限。",
                ),
                (
                    "remove",
                    "删除设备",
                    "从本机移除设备和配对信息，保留 SSH 配置。",
                ),
            ] {
                if op != "remove" && d["paired"] != true {
                    continue;
                }
                if op == "activate"
                    && self.data["active"] == d["id"]
                    && self.data["enabled"] == true
                {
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
        let active = devices.iter().find(|d| d["id"] == self.data["active"]);
        let enabled = self.data["enabled"] == true;
        let state = match self.data["status"].as_str() {
            Some("connected") => "已连接",
            Some("waiting") => "连接中",
            Some("stopped") => "已停止",
            Some("disconnected") => "连接中断",
            _ => "未连接",
        };
        let mut body = list()
            .child(
                surface().child(
                    row()
                        .gap(px(12.))
                        .child(icon(
                            "clipboard",
                            22.,
                            if state == "已连接" { TEAL } else { QUIET },
                        ))
                        .child(info(
                            format!("剪贴板 · {state}"),
                            active
                                .map(|d| s(&d["name"]))
                                .unwrap_or_else(|| "未选择设备".into()),
                        ))
                        .child(button("host", "发起配对", cx, |h, _, cx| {
                            h.pair_device(json!({}), true, cx)
                        }))
                        .child(button("join", "输入配对码", cx, |h, _, cx| {
                            h.pair_device(json!({}), false, cx)
                        }))
                        .when(active.is_some() && enabled, |v| {
                            v.child(
                                action("refresh", cx, |h, _, cx| {
                                    h.run("enable", json!({"value":true}), cx)
                                })
                                .size(px(36.))
                                .child(icon("refresh", 19., QUIET)),
                            )
                        })
                        .when(active.is_some(), |v| {
                            v.child(switch("clip", enabled, cx, move |h, _, cx| {
                                h.run("enable", json!({"value":!enabled}), cx)
                            }))
                        }),
                ),
            )
            .when(!devices.is_empty(), |v| {
                v.child(
                    row()
                        .justify_between()
                        .child(text(format!("{} 台设备", devices.len()), 13., QUIET))
                        .when(
                            devices.iter().any(|d| d["send"] == true)
                                && self.data["standalone"] != true,
                            |v| v.child(text("拖到设备上发送", 13., QUIET)),
                        ),
                )
            });
        for (i, d) in devices.iter().enumerate() {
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
                    .gap(px(8.))
                    .py(px(12.))
                    .child(top)
                    .child(
                        row()
                            .gap(px(10.))
                            .border_t_1()
                            .border_color(rgb(BORDER))
                            .pt(px(8.))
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
        body.when(devices.is_empty(), |v| {
            v.child(surface().child(text("暂无设备，可添加 SSH 主机或配对。", 14., QUIET)))
        })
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
