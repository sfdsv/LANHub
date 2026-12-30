//! The worker owns authentication and discovery. Nearby names are suggestions;
//! they grant no permissions, and activation is a separate opt-in after pairing.
use super::*;
use std::net::Ipv4Addr;

fn check_pair_inputs(address: &str, pin: &str) -> Result<(), &'static str> {
    let ip = address.trim().parse::<Ipv4Addr>().ok();
    if ip.is_none_or(|ip| ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast()) {
        Err("请填写有效的局域网 IPv4 地址")
    } else if pin.len() != 6 || !pin.bytes().all(|b| b.is_ascii_digit()) {
        Err("请输入 6 位数字配对码")
    } else {
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct PairState {
    device: Value,
    hosting: Option<bool>,
    state: Value,
    pending: Option<&'static str>,
    queued: Option<&'static str>,
    validation: String,
}

impl PairState {
    fn stage(&self) -> &str {
        self.state["stage"].as_str().unwrap_or("loading")
    }
    fn failed(&mut self, message: String) {
        self.state["stage"] = "error".into();
        self.state["error"] = message.into();
        self.state["pin"] = "".into();
        self.queued = None;
    }
    fn valid_action(&self, op: &str) -> bool {
        matches!(
            (op, self.stage()),
            ("pairBegin", "loading" | "error")
                | ("pairStart", "ready")
                | ("pairConfirm", "verify")
                | ("pairStatus", "ready" | "waiting" | "verify" | "confirmed")
        )
    }
    fn available(&self) -> bool {
        self.queued.is_none() && matches!(self.pending, None | Some("pairStatus"))
    }
}

fn pair_code(label: &'static str, code: String) -> Div {
    column()
        .items_center()
        .w_full()
        .rounded(px(12.))
        .gap(px(5.))
        .py(px(14.))
        .bg(rgb(0xe8f5f2))
        .child(text(label, 13., QUIET))
        .child(text(code, 28., TEAL).font_weight(FontWeight::BOLD))
}

impl Hub {
    pub(super) fn pairing_navigation(
        &mut self,
        direction: gpui::NavigationDirection,
        cx: &mut Context<Self>,
    ) {
        if direction != gpui::NavigationDirection::Back {
            return;
        }
        if self.pairing.hosting.is_none() {
            self.close(cx);
        } else if !self.pairing.available() {
            self.note = "正在处理配对请求，请稍后再试。".into();
        } else {
            self.confirm_leave(cx);
        }
    }

    pub(super) fn start_pairing(&mut self, device: Value, cx: &mut Context<Self>) {
        self.begin("pairing", cx);
        self.pairing = PairState {
            device,
            ..Default::default()
        };
    }

    pub(super) fn pair_device(&mut self, device: Value, hosting: bool, cx: &mut Context<Self>) {
        let replacing = device["paired"] == true;
        let name = s(&device["name"]);
        let start = move |h: &mut Hub, cx: &mut Context<Hub>| {
            h.begin("pairing", cx);
            h.pairing = PairState {
                device,
                hosting: Some(hosting),
                ..Default::default()
            };
            h.pair_request("pairBegin", cx);
        };
        if replacing {
            self.confirm(
                "替换已有配对？",
                format!("配对成功后将更新「{name}」的配对信息。证书或连接地址变化时需重新开启剪贴板和键鼠共享。文件发送权限保持不变。"),
                cx,
                start,
            );
        } else {
            start(self, cx);
        }
    }

    pub(super) fn poll_pairing(&mut self, cx: &mut Context<Self>) {
        let p = &self.pairing;
        if self.modal == "pairing"
            && p.pending.is_none()
            && p.hosting.is_some()
            && !(p.stage() == "ready" && p.hosting == Some(true))
        {
            self.pair_request("pairStatus", cx);
        }
    }

    fn release_session(&mut self, session: String, cx: &mut Context<Self>) {
        if !session.is_empty() {
            self.call("pairCancel", json!({"session":session}), cx, |_, _, _| {});
        }
    }

    pub(super) fn cancel_pairing(&mut self, cx: &mut Context<Self>) {
        let p = std::mem::take(&mut self.pairing);
        if p.stage() != "done" {
            self.release_session(s(&p.state["session"]), cx);
        }
    }

    // A UI click that coincides with a status request is processed after that
    // reply, and only if the new stage still permits it.
    fn pair_request(&mut self, op: &'static str, cx: &mut Context<Self>) {
        if self.modal != "pairing" || !self.pairing.valid_action(op) {
            return;
        }
        if let Some(pending) = self.pairing.pending {
            if pending == "pairStatus" && op != "pairStatus" {
                self.pairing.queued = Some(op)
            }
            return;
        }
        let Some(hosting) = self.pairing.hosting else {
            return;
        };
        let session = s(&self.pairing.state["session"]);
        let mut args = json!({"session":session});
        if op == "pairBegin" {
            self.release_session(session.clone(), cx);
            self.pairing.state = Value::Null;
            args = json!({"hosting":hosting});
            let id = s(&self.pairing.device["id"]);
            if !id.is_empty() {
                args["deviceId"] = id.into();
            }
        } else if op == "pairStart" {
            let address = self.get("pair-address", cx).trim().to_string();
            let pin = if hosting {
                s(&self.pairing.state["pin"])
            } else {
                self.get("pair-pin", cx)
            };
            if let Err(e) = check_pair_inputs(&address, &pin) {
                self.pairing.validation = e.into();
                return;
            }
            args["address"] = address.into();
            args["pin"] = pin.into();
        }
        self.pairing.pending = Some(op);
        if op != "pairStatus" {
            self.pairing.validation.clear()
        }
        let epoch = self.epoch;
        self.call(op, args, cx, move |h, result, cx| {
            if h.epoch != epoch || h.modal != "pairing" {
                if op == "pairBegin"
                    && let Ok(late) = result
                {
                    h.release_session(s(&late["session"]), cx);
                }
                return;
            }
            h.pairing.pending = None;
            let result = match result {
                Ok(v) => v,
                Err(e) => return h.pairing.failed(e),
            };
            if s(&result["session"]).is_empty()
                || (op != "pairBegin" && result["session"] != session)
            {
                return h.pairing.failed("配对会话已变更，请重新发起。".into());
            }
            if op == "pairBegin" {
                // Keep the manually entered address on retry, never the old PIN.
                let address = if hosting {
                    s(&result["address"])
                } else {
                    h.get("pair-address", cx)
                };
                h.set("pair-address", address, cx);
                h.set("pair-pin", "", cx);
            }
            if op == "pairStart" {
                h.set("pair-pin", "", cx);
            }
            h.pairing.state = result;
            if h.pairing.stage() == "done" {
                h.complete_pairing(cx);
            } else if let Some(action) = h.pairing.queued.take() {
                h.pair_request(action, cx);
            }
        });
    }

    fn complete_pairing(&mut self, cx: &mut Context<Self>) {
        let name = s(&self.pairing.state["name"]);
        let id = s(&self.pairing.state["deviceId"]);
        self.close(cx);
        self.refresh(cx);
        if id.is_empty() {
            self.note = "配对已结束，请刷新设备列表。".into();
            return;
        }
        self.confirm(
            "配对成功 · 启用剪贴板同步？",
            format!("已与「{name}」配对。同步后密码、令牌和截图也可能发送给对方。两端都显示「已连接」后再复制新内容。键鼠共享需单独开启。"),
            cx,
            move |h, cx| {
                h.call("activate", json!({"deviceId":id}), cx, |h, r, cx| {
                    h.note = match r {
                        Ok(_) => "本机已开启同步，请在对方也开启。".into(),
                        Err(e) => e,
                    };
                    h.refresh(cx);
                })
            },
        );
    }

    fn pair_fields(&self, hosting: bool, cx: &mut Context<Self>) -> Div {
        let p = &self.pairing;
        let mut content = column().gap(px(12.));
        if !hosting {
            let peers = p.state["peers"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            let hint = if p.state["discovery"] != true {
                "附近设备发现不可用（UDP 47523），可直接输入对方的 IP。"
            } else if peers.is_empty() {
                "查找附近设备中，也可输入 IP。"
            } else {
                "附近设备 · 点击填入 IP"
            };
            content = content.child(text(hint, 14., QUIET));
            if !peers.is_empty() {
                let mut list = column()
                    .id("pair-peers")
                    .max_h(px(150.))
                    .overflow_y_scroll();
                for (i, peer) in peers.iter().enumerate() {
                    let ip = s(&peer["ip"]);
                    let label = ip.clone();
                    list = list.child(
                        action(("pair-peer", i), cx, move |h, window, cx| {
                            if h.pairing.available() {
                                h.set("pair-address", ip.clone(), cx);
                                h.pairing.validation.clear();
                                if let Some(pin) = h.fields.get("pair-pin") {
                                    gpui::Focusable::focus_handle(pin, cx).focus(window, cx);
                                }
                            }
                        })
                        .justify_start()
                        .h(px(46.))
                        .flex_shrink_0()
                        .px(px(10.))
                        .w_full()
                        .child(icon("devices", 18., TEAL))
                        .child(strong(s(&peer["name"]), 14.).min_w_0().flex_1().truncate())
                        .child(text(label, 14., TEAL)),
                    );
                }
                content = content.child(list);
            }
        }
        content = content.child(self.field(
            "pair-address",
            if hosting {
                "本机局域网 IPv4"
            } else {
                "对方局域网 IPv4"
            },
            cx,
        ));
        if hosting {
            content = content
                .child(pair_code("一次性配对码", s(&p.state["pin"])))
                .child(text(
                    "等待连接后请告知对方配对码。仅在所选局域网广播主机名，不广播配对码。",
                    13.,
                    QUIET,
                ));
        } else {
            content = content
                .child(
                    self.field("pair-pin", "6 位一次性配对码", cx)
                        .id("pair-pin-field")
                        .on_key_down(cx.listener(|h, key: &gpui::KeyDownEvent, _, cx| {
                            if key.keystroke.key == "enter" {
                                h.pair_request("pairStart", cx);
                                cx.stop_propagation();
                                cx.notify();
                            }
                        })),
                )
                .child(text(
                    "请让对方先点「等待连接」。附近设备未经验证，请核对身份。",
                    13.,
                    QUIET,
                ));
        }
        content.when(!p.validation.is_empty(), |c| {
            c.child(text(p.validation.clone(), 13., 0xad312c))
        })
    }

    fn pair_progress(&self, hosting: bool, cx: &mut Context<Self>) -> Div {
        let state = &self.pairing.state;
        let stage = self.pairing.stage();
        let mut body = column().gap(px(12.));
        if matches!(stage, "verify" | "confirmed") {
            let fingerprint = s(&state["fingerprint"]);
            let display = fingerprint
                .chars()
                .collect::<Vec<_>>()
                .chunks(32)
                .map(|chars| chars.iter().collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            body = body
                .child(strong(format!("对方设备 · {}", s(&state["name"])), 16.))
                .child(pair_code("双方校验码", s(&state["code"])))
                .child(text("请核对两端设备名，校验码须完全一致。", 14., INK))
                .child(
                    row()
                        .child(text("对方证书 SHA-256", 13., QUIET))
                        .child(spacer())
                        .child(button(
                            "copy-fingerprint",
                            "复制指纹",
                            cx,
                            move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    fingerprint.clone(),
                                ));
                            },
                        )),
                )
                .child(text(display, 13., QUIET));
        } else {
            if hosting {
                body = body.child(pair_code("一次性配对码", s(&state["pin"])))
            }
            let side = if hosting { "本机" } else { "对方" };
            body = body.child(strong(format!("{side} IP · {}", s(&state["address"])), 15.));
            if hosting {
                body = body.child(text(
                    if state["discovery"] == true {
                        "对方可在「输入配对码」中选择本机。"
                    } else {
                        "请让对方手动输入本机 IP。"
                    },
                    13.,
                    QUIET,
                ));
            }
        }
        let remaining = state["remaining"].as_u64().unwrap_or(0).min(120);
        let hint = match stage {
            "confirmed" => "等待对方确认",
            "verify" => "等待双方核对",
            _ if hosting => "等待对方连接",
            _ => "正在连接",
        };
        body.child(text(format!("{hint} · 剩余 {remaining} 秒"), 14., QUIET))
            .child(
                div()
                    .w_full()
                    .h(px(5.))
                    .rounded_full()
                    .bg(rgb(0xddecea))
                    .child(
                        div()
                            .h_full()
                            .rounded_full()
                            .bg(rgb(TEAL))
                            .w(gpui::relative(remaining as f32 / 120.)),
                    ),
            )
    }

    pub(super) fn pairing_dialog(&self, cx: &mut Context<Self>) -> Div {
        let p = &self.pairing;
        let stage = p.stage();
        let mut body = column().gap(px(14.)).w_full();
        let name = s(&p.device["name"]);
        if !name.is_empty() {
            body = body.child(strong(format!("关联到 · {name}"), 15.))
        }
        let Some(hosting) = p.hosting else {
            let a = p.device.clone();
            let b = a.clone();
            return body
                .child(text(
                    "一端发起，另一端输入配对码。核对校验码后双方确认。",
                    14.,
                    QUIET,
                ))
                .child(
                    row()
                        .justify_end()
                        .gap(px(10.))
                        .child(button(
                            "join-pair",
                            "输入配对码",
                            cx,
                            move |h, _, cx| h.pair_device(b.clone(), false, cx),
                        ))
                        .child(primary("host-pair", "发起配对", cx, move |h, _, cx| {
                            h.pair_device(a.clone(), true, cx)
                        })),
                );
        };
        body = body.child(match stage {
            "loading" => text("正在准备配对…", 14., QUIET),
            "ready" => self.pair_fields(hosting, cx),
            "error" => column().gap(px(6.))
                .child(text(s(&p.state["error"]), 14., 0xad312c))
                .child(text("请用新的配对码重试。若无法连接，核对发起端的局域网 IP 和 TCP 47522。搜不到设备时可手动输入 IP。",13.,QUIET)),
            _ => self.pair_progress(hosting, cx),
        });
        let mut buttons = row().gap(px(10.)).justify_end();
        if matches!(stage, "verify" | "waiting" | "confirmed") || !p.available() {
            buttons = buttons.child(button(
                "pair-cancel",
                if stage == "verify" {
                    "拒绝"
                } else {
                    "取消配对"
                },
                cx,
                |h, _, cx| h.close(cx),
            ));
        }
        let action = match stage {
            "ready" => Some((if hosting { "等待连接" } else { "连接" }, "pairStart")),
            "verify" => Some(("一致，确认配对", "pairConfirm")),
            "error" => Some((
                if hosting {
                    "重新发起"
                } else {
                    "重新加入"
                },
                "pairBegin",
            )),
            _ => None,
        };
        if let Some((label, op)) = action {
            buttons = buttons.child(
                primary("pair-next", label, cx, move |h, _, cx| {
                    h.pair_request(op, cx)
                })
                .when(!p.available(), |b| b.opacity(0.5)),
            );
        }
        body.child(buttons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pairing_requires_valid_address_and_six_ascii_digits() {
        for host in ["0.0.0.0", "255.255.255.255", "::1", "224.0.0.1", "bad"] {
            assert!(check_pair_inputs(host, "123456").is_err());
        }
        for pin in ["123", "１２３４５６", "1234ab"] {
            assert!(check_pair_inputs("192.168.1.2", pin).is_err());
        }
        assert!(check_pair_inputs("192.168.1.2", "000012").is_ok());
    }
    #[test]
    fn failed_pairing_clears_the_pin_and_any_queued_approval() {
        let mut p = PairState {
            state: json!({"stage":"verify","pin":"123456","session":"old"}),
            queued: Some("pairConfirm"),
            ..Default::default()
        };
        p.failed("连接失败".into());
        assert_eq!(p.state["pin"], "");
        assert!(p.queued.is_none());
        assert!(!p.valid_action("pairConfirm"));
        assert!(p.valid_action("pairBegin"));
    }

    #[test]
    fn confirmation_only_after_identity_check() {
        for stage in ["ready", "waiting", "verify", "confirmed", "error", "done"] {
            let p = PairState {
                state: json!({"stage":stage}),
                ..Default::default()
            };
            assert_eq!(p.valid_action("pairConfirm"), stage == "verify");
            assert_eq!(p.valid_action("pairStart"), stage == "ready");
        }
    }
}
