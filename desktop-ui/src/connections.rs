//! Show only the dashboard's existing snapshot. Opening the dialog never probes a peer.
use super::*;
use std::net::Ipv4Addr;

pub(super) fn clipboard_state(data: &Value) -> &'static str {
    match data["status"].as_str() {
        Some("connected") => "已连接",
        Some("waiting") => "连接中",
        Some("stopped") => "已停止",
        Some("disconnected") => "连接中断",
        _ => "未连接",
    }
}

fn local_address(data: &Value) -> Option<Ipv4Addr> {
    let ip = data["localIP"].as_str()?.parse::<Ipv4Addr>().ok()?;
    (!ip.is_unspecified() && !ip.is_loopback() && !ip.is_multicast() && !ip.is_broadcast())
        .then_some(ip)
}

fn clipboard_hint(data: &Value, peer: Option<&Value>) -> String {
    let Some(peer) = peer else {
        return if data["devices"]
            .as_array()
            .is_some_and(|ds| ds.iter().any(|d| d["paired"] == true))
        {
            "在设备菜单中选择「切换剪贴板到此设备」。"
        } else {
            "两端完成配对后，可分别开启剪贴板同步。"
        }
        .into();
    };
    if data["enabled"] != true {
        return "如需同步，请打开「剪贴板同步」开关。".into();
    }
    if data["status"] != "connected" {
        return "请确认对方也已开启同步，检查 TCP 47521，再点击剪贴板旁的重连按钮。".into();
    }
    let direction = match peer["direction"].as_str() {
        Some("send") => "仅发送",
        Some("receive") => "仅接收",
        _ => "双向同步",
    };
    let formats = match (peer["text"] == true, peer["image"] == true) {
        (true, true) => "文字和图片",
        (true, false) => "文字",
        (false, true) => "图片",
        _ => "未选择内容",
    };
    format!("{direction}  ·  {formats}。只同步连接后新复制的内容。")
}

#[cfg(any(windows, target_os = "macos"))]
fn input_hint(data: &Value, hint: String) -> String {
    let share = &data["inputShare"];
    if share["state"] == "waiting" && share["running"] == true {
        let same_peer = share["deviceId"]
            .as_str()
            .is_some_and(|id| !id.is_empty() && data["active"] == id);
        return if same_peer && data["status"] == "connected" {
            "此设备的剪贴板已连接。请确认对端已单独授权键鼠共享，并检查 TCP 47524 是否可达。"
        } else {
            "请核对双方授权的设备，确认两端在同一局域网，并检查 TCP 47524 是否可达。"
        }
        .into();
    }
    if share["state"] == "receiving" {
        return "如需停止对方控制，请在「我的设备」或托盘中关闭键鼠共享。".into();
    }
    hint
}

fn service(
    icon_name: &'static str,
    name: &str,
    peer: Option<&Value>,
    state: &str,
    color: u32,
    hint: String,
) -> Div {
    let target = peer
        .and_then(|d| d["name"].as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("未选择设备");
    surface()
        .p(px(14.))
        .gap(px(7.))
        .child(
            row()
                .gap(px(9.))
                .child(icon(icon_name, 19., color))
                .child(
                    strong(format!("{name}  ·  {target}"), 15.)
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                )
                .child(text(state.to_owned(), 14., color).flex_shrink_0()),
        )
        .child(text(hint, 14., QUIET))
}

impl Hub {
    pub(super) fn connection_details(&self) -> Div {
        let data = &self.data;
        let ip = local_address(data)
            .map(|a| a.to_string())
            .unwrap_or_else(|| "暂未获取".to_owned());
        let clipboard = data["devices"].as_array().and_then(|devices| {
            devices
                .iter()
                .find(|d| d["id"] == data["active"] && d["paired"] == true)
        });
        let panel = column()
            .gap(px(12.))
            .w_full()
            .child(
                row()
                    .gap(px(10.))
                    .child(icon("devices", 20., TEAL))
                    .child(text("本机局域网地址", 14., QUIET))
                    .child(strong(ip, 15.)),
            )
            .child(service(
                "clipboard",
                "剪贴板同步",
                clipboard,
                clipboard_state(data),
                if data["status"] == "connected" {
                    TEAL
                } else {
                    QUIET
                },
                clipboard_hint(data, clipboard),
            ));
        #[cfg(any(windows, target_os = "macos"))]
        let panel = {
            let share = &data["inputShare"];
            let target = input_share::target(data);
            // An unassigned sole paired device is only a suggestion in the dashboard.
            let selected = target.filter(|d| share["deviceId"] == d["id"]);
            let (label, hint, color) = input_share::status(data, target);
            let stats = input_share::connection(share);
            panel.child(
                service(
                    "mouse",
                    "键鼠共享",
                    selected,
                    label,
                    color,
                    input_hint(data, hint),
                )
                .when_some(stats, |v, line| {
                    v.child(text(format!("对端地址与往返延迟  ·  {line}"), 13., QUIET).truncate())
                }),
            )
        };
        panel.child(text("状态随托盘更新，未主动测试网络。", 13., QUIET))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_address_uses_only_valid_snapshot_ipv4() {
        for bad in ["", "127.0.0.1", "0.0.0.0", "192.168.0.10:47521", "hidden"] {
            assert!(local_address(&json!({"localIP":bad})).is_none());
        }
        assert_eq!(
            local_address(&json!({"localIP":"192.168.0.10"}))
                .unwrap()
                .octets(),
            [192, 168, 0, 10]
        );
    }

    #[test]
    fn clipboard_help_follows_grants_and_status() {
        let peer = json!({"paired":true, "direction":"send", "image":true, "text":false});
        let mut data = json!({"enabled":true,"status":"waiting","devices":[peer]});
        assert!(clipboard_hint(&data, None).contains("切换剪贴板"));
        assert!(clipboard_hint(&data, Some(&peer)).contains("47521"));
        data["status"] = "connected".into();
        assert!(clipboard_hint(&data, Some(&peer)).contains("仅发送  ·  图片"));
        data["enabled"] = false.into();
        assert!(clipboard_hint(&data, Some(&peer)).contains("开关"));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn waiting_for_input_only_relies_on_clipboard_status_for_same_peer() {
        let mut data = json!({"status":"connected","active":"a","inputShare":{"deviceId":"a","state":"waiting","running":true}});
        assert!(input_hint(&data, String::new()).contains("剪贴板已连接"));
        data["active"] = "b".into();
        let hint = input_hint(&data, String::new());
        assert!(!hint.contains("剪贴板已连接"));
        assert!(hint.contains("47524"));
        data["inputShare"]["state"] = "error".into();
        assert_eq!(input_hint(&data, "需要辅助功能".into()), "需要辅助功能");
    }
}
