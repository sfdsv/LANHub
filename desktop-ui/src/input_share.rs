//! Keyboard and mouse sharing has its own persistent device grant.
//! Selecting a clipboard target never changes this grant.
use super::*;

const RELEASE: &str = if cfg!(target_os = "macos") {
    "Control + Option + Esc"
} else {
    "Ctrl + Alt + Esc"
};

const DISPLAY_KEYS: &str = if cfg!(target_os = "macos") {
    "⌃⌥1 / 2"
} else {
    "Ctrl+Alt+1 / 2"
};

fn controls_hint(share: &Value) -> String {
    if share["followDisplay"] == true {
        format!("跟随显示器快捷键 {DISPLAY_KEYS} 切换，按 {RELEASE} 收回。")
    } else {
        format!("将鼠标移出屏幕右侧即可控制对方，按 {RELEASE} 返回本机。")
    }
}

pub(super) fn connection(share: &Value) -> Option<String> {
    if share["running"] != true
        || !matches!(
            share["state"].as_str(),
            Some("ready" | "sending" | "receiving")
        )
    {
        return None;
    }
    let ip = share["peerIp"].as_str()?.parse::<std::net::IpAddr>().ok()?;
    Some(match share["latencyMs"].as_f64().filter(|ms| *ms >= 0.) {
        Some(ms) if ms < 1. => format!("{ip}  ·  <1 ms"),
        Some(ms) => format!("{ip}  ·  {ms:.0} ms"),
        None => ip.to_string(),
    })
}

fn paired(data: &Value) -> impl Iterator<Item = &Value> {
    data["devices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["paired"] == true && d["id"].as_str().is_some_and(|id| !id.is_empty()))
}

// Keep the assigned peer visible when a permission failure stops the helper.
pub(super) fn target(data: &Value) -> Option<&Value> {
    let mut peers = paired(data);
    let share = &data["inputShare"];
    if share["enabled"] == true || share["running"] == true {
        peers.find(|d| d["id"] == share["deviceId"])
    } else {
        let single = peers.next()?;
        peers.next().is_none().then_some(single)
    }
}

fn may_start(data: &Value, id: &Value) -> bool {
    let share = &data["inputShare"];
    share["available"] == true
        && share["running"] == false
        && (share["enabled"] == false || (share["enabled"] == true && share["deviceId"] == *id))
        && paired(data).any(|d| d["id"] == *id)
}

pub(super) fn status(data: &Value, peer: Option<&Value>) -> (&'static str, String, u32) {
    let share = &data["inputShare"];
    let state = share["state"].as_str();
    if state == Some("error") || share["available"] != true {
        let (label, fallback) = if share["available"] == true {
            ("共享异常", "请检查两端的键鼠共享设置。")
        } else {
            ("暂不可用", "未找到键鼠共享组件。")
        };
        let reason = share["message"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback);
        let label = if reason.contains("辅助功能") || reason.contains("输入监控") {
            "等待授权"
        } else {
            label
        };
        return (label, reason.to_owned(), 0xb85a13);
    }
    if share["running"] == true {
        return match state {
            Some("waiting") => (
                "等待连接",
                "请在另一台电脑上开启键鼠共享，确保两端在同一局域网。".into(),
                QUIET,
            ),
            Some("ready") => ("已就绪", controls_hint(share), TEAL),
            Some("sending") if share["followDisplay"] == true => {
                ("正在控制对方", controls_hint(share), TEAL)
            }
            Some("sending") => ("正在控制对方", format!("按 {RELEASE} 返回本机。"), TEAL),
            Some("receiving") if share["followDisplay"] == true => (
                "对方正在控制本机",
                format!("按 {DISPLAY_KEYS} 切换显示器和键鼠，关闭右侧开关即可停止共享。"),
                TEAL,
            ),
            Some("receiving") => (
                "对方正在控制本机",
                "关闭右侧开关即可停止共享。".into(),
                TEAL,
            ),
            _ => ("启动中", "正在准备键鼠共享。".into(), QUIET),
        };
    }
    if share["enabled"] == true {
        return (
            "已中断",
            "可重试连接或关闭右侧开关取消自动启动。".into(),
            QUIET,
        );
    }
    let hint = if peer.is_some() {
        "两端都开启后，可用任一套键鼠控制另一台电脑。"
    } else if paired(data).next().is_some() {
        "在目标设备的「⋮」菜单中选择「开启键鼠共享」。"
    } else {
        "请先配对设备。"
    };
    ("已关闭", hint.into(), QUIET)
}

impl Hub {
    fn confirm_input_share(&mut self, id: Value, name: String, cx: &mut Context<Self>) {
        let share = &self.data["inputShare"];
        let guide = if share["followDisplay"] == true {
            format!(
                "按 {DISPLAY_KEYS} 一起切换显示器输入源和键鼠，按 {RELEASE} 收回键鼠。此模式下，鼠标移出屏幕边缘不会切换设备。"
            )
        } else {
            format!("{}显示器输入源需另行切换。", controls_hint(share))
        };
        self.confirm(
            "开启键鼠共享？",
            format!("本机与「{name}」将能互相控制。控制对方时，输入的密码等敏感内容也会传给对方。\n\n共享会随 LANHub 启动，关闭窗口后继续运行。可在「我的设备」中关闭。\n\n{guide}"),
            cx,
            move |h, cx| {
                h.close(cx);
                if may_start(&h.data, &id) && paired(&h.data).any(|d| d["id"] == id && d["name"] == name) {
                    h.run("inputStart", json!({"deviceId":id}), cx);
                } else {
                    h.note = "共享状态或配对信息已变化，请重新选择设备。".into();
                }
            },
        )
    }

    pub(super) fn input_share_action(
        &self,
        device: &Value,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let share = &self.data["inputShare"];
        if share["enabled"] == true || share["running"] == true {
            if device["id"] != share["deviceId"] {
                return None;
            }
            return Some(button(
                "device-input",
                "关闭键鼠共享",
                cx,
                |h, _, cx| {
                    h.close(cx);
                    h.run("inputStop", json!({}), cx)
                },
            ));
        }
        let id = device["id"].clone();
        if !may_start(&self.data, &id) {
            return None;
        }
        let name = s(&device["name"]);
        Some(button(
            "device-input",
            "开启键鼠共享",
            cx,
            move |h, _, cx| h.confirm_input_share(id.clone(), name.clone(), cx),
        ))
    }

    pub(super) fn input_share_card(&self, cx: &mut Context<Self>) -> Div {
        let share = &self.data["inputShare"];
        let device = target(&self.data);
        let enabled = share["enabled"] == true || share["running"] == true;
        let (state, hint, color) = status(&self.data, device);
        let mut title = format!("键鼠共享  ·  {state}");
        if let Some(d) = device {
            title.push_str(&format!("  ·  {}", s(&d["name"])));
        }
        let network = connection(share);
        let details = column()
            .flex_1()
            .min_w_0()
            .gap(px(3.))
            .child(
                row()
                    .gap(px(8.))
                    .child(strong(title, 15.).min_w_0().truncate())
                    .when_some(network, |v, label| {
                        v.child(text(label, 12., QUIET).truncate())
                    }),
            )
            .child(text(hint, 13., QUIET));
        let mut controls = row()
            .gap(px(12.))
            .child(icon("mouse", 22., color))
            .child(details);
        let start = device.filter(|d| may_start(&self.data, &d["id"]));
        if enabled {
            if let Some(d) = start {
                let id = d["id"].clone();
                #[cfg(target_os = "macos")]
                if share["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("输入监控") || m.contains("辅助功能"))
                {
                    controls = controls.child(button("input-accessibility", "辅助功能", cx, |_, _, cx| {
                        cx.open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility");
                    })).child(button("input-monitoring", "输入监控", cx, |_, _, cx| {
                        cx.open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent");
                    }));
                }
                controls = controls.child(button("input-retry", "重试", cx, move |h, _, cx| {
                    h.run("inputStart", json!({"deviceId":id,"retry":true}), cx)
                }));
            }
            controls = controls.child(switch("input-share", true, cx, |h, _, cx| {
                h.run("inputStop", json!({}), cx)
            }));
        } else if let Some(d) = start {
            let id = d["id"].clone();
            let name = s(&d["name"]);
            controls = controls.child(switch("input-share", false, cx, move |h, _, cx| {
                h.confirm_input_share(id.clone(), name.clone(), cx)
            }));
        }
        surface().child(controls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_requires_an_available_engine_and_a_paired_target() {
        let mut data = json!({
            "active":"a", "enabled":true,
            "devices":[{"id":"a","paired":true},{"id":"b","paired":false}],
            "inputShare":{"enabled":false,"running":false,"available":false}
        });
        assert!(!may_start(&data, &json!("a")));
        data["inputShare"]["available"] = json!(true);
        assert!(may_start(&data, &json!("a")));
        assert!(!may_start(&data, &json!("b")));
        assert_eq!(target(&data).unwrap()["id"], "a");
        data["devices"][1]["paired"] = json!(true);
        assert!(target(&data).is_none());
        data["inputShare"] = json!({"available":true,"enabled":true,"running":true,"deviceId":"b"});
        assert_eq!(target(&data).unwrap()["id"], "b");
        assert!(!may_start(&data, &json!("a")));
        assert!(!may_start(&data, &json!("b")));
        data["devices"][1]["paired"] = json!(false);
        assert!(target(&data).is_none());
    }

    #[test]
    fn permissions_error_keeps_retry_bound_to_the_granted_peer() {
        let mut data = json!({
            "devices":[{"id":"a","paired":true},{"id":"b","paired":true}],
            "inputShare":{"available":true,"enabled":true,"running":false,"deviceId":"b","state":"error","message":"需要辅助功能和输入监控权限"}
        });
        assert_eq!(target(&data).unwrap()["id"], "b");
        assert_eq!(status(&data, target(&data)).1, "需要辅助功能和输入监控权限");
        assert!(may_start(&data, &json!("b")));
        assert!(!may_start(&data, &json!("a")));
        data["devices"][1]["paired"] = json!(false);
        assert!(!may_start(&data, &json!("b")));
        assert!(target(&data).is_none());
    }

    #[test]
    fn display_shortcuts_replace_edge_help_and_link_stats_expire() {
        let mut share = json!({"followDisplay":true,"running":true,"state":"ready","peerIp":"192.168.1.2","latencyMs":2.4});
        assert!(controls_hint(&share).contains(DISPLAY_KEYS));
        assert!(!controls_hint(&share).contains("右侧"));
        assert_eq!(connection(&share).unwrap(), "192.168.1.2  ·  2 ms");
        share["latencyMs"] = json!(0);
        assert!(connection(&share).unwrap().ends_with("<1 ms"));
        share["followDisplay"] = json!(false);
        assert!(controls_hint(&share).contains("右侧"));
        share["state"] = json!("waiting");
        assert!(connection(&share).is_none());
    }
}
