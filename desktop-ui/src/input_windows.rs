//! Windows input setup. Reuse the tray's signed-in session and existing grant.
//! No probing the peer, simulating input, elevating, or changing firewall rules.
use super::*;

#[derive(Debug, Eq, PartialEq)]
enum Step {
    LaunchTray,
    RestoreHelper,
    Pair,
    ChoosePeer,
    Confirm,
    Review,
    Retry,
    PeerPermission,
    DisplayCheck,
    Network,
    Connected,
    Starting,
}

fn step(data: &Value) -> Step {
    let share = &data["inputShare"];
    if data["standalone"] == true {
        return Step::LaunchTray;
    }
    if share["available"] != true {
        return Step::RestoreHelper;
    }
    let granted = share["enabled"] == true || share["running"] == true;
    if input_share::target(data).is_none() {
        return if granted {
            Step::Review
        } else if data["devices"].as_array().is_some_and(|ds| {
            ds.iter()
                .any(|d| d["paired"] == true && d["id"].as_str().is_some_and(|id| !id.is_empty()))
        }) {
            Step::ChoosePeer
        } else {
            Step::Pair
        };
    }
    if !granted {
        return Step::Confirm;
    }
    if matches!(
        share["state"].as_str(),
        Some("permissions" | "peer-permissions")
    ) {
        return Step::PeerPermission;
    }
    if share["running"] == false {
        return Step::Retry;
    }
    match share["state"].as_str() {
        Some("display-check") => Step::DisplayCheck,
        Some("waiting") => Step::Network,
        Some("ready" | "sending" | "receiving") if share["running"] == true => Step::Connected,
        _ => Step::Starting,
    }
}

fn network_hint(role: &Value) -> &'static str {
    match role.as_str() {
        Some("listen") => {
            "本机等待连接。先在对方开启共享。若仍未连上，在「Windows 安全中心 → 防火墙和网络保护」检查 lanhub-kvm.exe 的 TCP 47524 入站规则。请管理员仅放行可信专用网络中的对端。"
        }
        Some("connect") => {
            "本机主动连接。请在对方开启共享并检查对方是否允许 TCP 47524 入站。本机无需新增入站规则。对方是 Mac 时，请核对 lanhub-kvm 的防火墙传入连接提示，并在 LANHub 单独完成键鼠授权。"
        }
        _ => "请确认两端选择了彼此，并在同一局域网开启共享。检查监听端是否允许 TCP 47524 入站。",
    }
}

#[cfg(windows)]
fn desktop_error() -> Option<i32> {
    use std::ffi::c_void;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> *mut c_void;
        fn CloseDesktop(desktop: *mut c_void) -> i32;
    }
    const DESKTOP_READOBJECTS: u32 = 1;
    // SAFETY: one read-only desktop handle, never assigned to a thread. This
    // neither reads input nor asserts the helper can inject events into apps.
    unsafe {
        let handle = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if handle.is_null() {
            return Some(std::io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        CloseDesktop(handle);
    }
    None
}

#[cfg(windows)]
impl Hub {
    pub(super) fn open_windows_input_guide(&mut self, cx: &mut Context<Self>) {
        self.begin("wininput-Windows 键鼠共享向导", cx);
        self.input_desktop_error = desktop_error();
        self.refresh(cx);
    }

    pub(super) fn windows_input_guide(&self, cx: &mut Context<Self>) -> Div {
        let data = &self.data;
        let share = &data["inputShare"];
        let peer = input_share::target(data);
        let current = step(data);
        let (label, hint, color) = input_share::status(data, peer);
        let name = peer
            .and_then(|d| d["name"].as_str())
            .unwrap_or("尚未选择设备");
        let desktop = if let Some(code) = self.input_desktop_error {
            text(
                format!(
                    "无法读取当前输入桌面（Windows 错误 {code}）。请在本机解锁桌面，完成系统提示后重新检测。"
                ),
                14.,
                0xb85a13,
            )
        } else {
            text(
                "当前窗口可访问输入桌面。请在普通应用中测试键鼠，管理员窗口、锁屏和 UAC 提示需用本机键鼠操作。",
                14.,
                INK,
            )
        };
        let engine = match current {
            Step::LaunchTray => "请从 LANHub 托盘启动完整应用。",
            Step::RestoreHelper => {
                "未检测到键鼠组件。请从同一版本的完整安装包恢复 lanhub-tray.exe 旁的 lanhub-kvm.exe，再重启托盘。"
            }
            _ if share["running"] == true => "键鼠组件正在运行",
            _ => "已找到键鼠组件",
        };
        let local = surface()
            .p(px(14.))
            .gap(px(6.))
            .child(strong(format!("1   本机  ·  {engine}"), 15.))
            .child(desktop);
        let mut remote = surface().p(px(14.)).gap(px(7.)).child(
            row()
                .gap(px(10.))
                .child(
                    strong(format!("2   {name}"), 15.)
                        .min_w_0()
                        .flex_1()
                        .truncate(),
                )
                .child(text(label, 14., color).flex_shrink_0()),
        );
        let advice = match current {
            Step::LaunchTray | Step::RestoreHelper => "先恢复本机组件，再检查共享设备。",
            Step::Pair => {
                "一端发起配对，另一端输入配对码，核对校验码后在两端确认。配对后需要分别开启键鼠共享。"
            }
            Step::ChoosePeer => "关闭向导，在「我的设备」点击目标设备名称，选择「开启键鼠共享」。",
            Step::Confirm => {
                "此设备已配对。请在两端分别确认允许对方控制键鼠。剪贴板和文件传输的设置互不影响。"
            }
            Step::Review => "原授权设备已不可用。请关闭共享，核对配对信息后再选择设备。",
            Step::Network => network_hint(peer.map(|d| &d["role"]).unwrap_or(&Value::Null)),
            Step::PeerPermission => {
                "请在对方 Mac 的「我的设备」中打开「授权向导」，按提示批准控制这台 Mac 和输入监控，再点「重新检测并连接」。Windows 端可保持等待。"
            }
            Step::DisplayCheck | Step::Retry | Step::Starting | Step::Connected => hint.as_str(),
        };
        remote = remote.child(text(advice.to_owned(), 14., INK));
        let mut actions = row().gap(px(8.)).flex_wrap();
        match current {
            Step::Pair => {
                actions = actions
                    .child(button("win-pair", "发起配对", cx, |h, _, cx| {
                        h.pair_device(json!({}), true, cx)
                    }))
                    .child(button("win-join", "输入配对码", cx, |h, _, cx| {
                        h.pair_device(json!({}), false, cx)
                    }));
            }
            Step::Network => {
                actions = actions.child(button("win-network", "网络设置", cx, |_, _, cx| {
                    cx.open_url("ms-settings:network-status")
                }));
                if peer.is_some_and(|d| d["role"] == "listen") {
                    actions = actions.child(button(
                        "win-security",
                        "Windows 安全中心",
                        cx,
                        |_, _, cx| cx.open_url("ms-settings:windowsdefender"),
                    ));
                }
            }
            Step::DisplayCheck if share["followDisplay"] == true => {
                actions =
                    actions.child(button("win-display", "校准显示器", cx, |h, _, cx| {
                        if h.data["inputShare"]["followDisplay"] == true {
                            h.begin("display-显示器接线", cx)
                        }
                    }));
            }
            Step::Retry => {
                if let Some(id) = peer.map(|p| p["id"].clone()) {
                    actions =
                        actions.child(button("win-retry", "重试连接", cx, move |h, _, cx| {
                            if step(&h.data) == Step::Retry
                                && h.data["inputShare"]["deviceId"] == id
                            {
                                h.run("inputStart", json!({"deviceId":id,"retry":true}), cx)
                            }
                        }));
                }
            }
            _ => {}
        }
        if current == Step::Confirm
            && let Some(action) = peer.and_then(|d| self.input_share_action(d, cx))
        {
            actions = actions.child(action);
        } else if share["enabled"] == true || share["running"] == true {
            actions = actions.child(button("win-stop", "关闭键鼠共享", cx, |h, _, cx| {
                h.close(cx);
                h.run("inputStop", json!({}), cx)
            }));
        }
        if current == Step::Connected {
            remote = remote.child(text("在普通文本编辑器中试输几个字母。用发送端键盘按 Ctrl + Alt + Esc 收回，Mac 上按 Control + Option + Esc。",13.,QUIET));
        }
        column()
            .gap(px(12.))
            .w_full()
            .child(local)
            .child(remote.child(actions))
            .child(
                row()
                    .gap(px(8.))
                    .child(
                        text("仅检测本机桌面和托盘状态，未更改系统设置。", 13., QUIET)
                            .min_w_0()
                            .flex_1(),
                    )
                    .child(button("win-later", "关闭", cx, |h, _, cx| h.close(cx)))
                    .child(primary("win-check", "重新检测", cx, |h, _, cx| {
                        h.input_desktop_error = desktop_error();
                        h.refresh(cx)
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suggested_peer_is_not_a_grant_or_a_retry() {
        let mut data =
            json!({"devices":[],"inputShare":{"available":true,"enabled":false,"running":false}});
        assert_eq!(step(&data), Step::Pair);
        data["devices"] = json!([{"id":"a","paired":true}]);
        assert_eq!(step(&data), Step::Confirm);
        data["devices"] = json!([{"id":"a","paired":true},{"id":"b","paired":true}]);
        assert_eq!(step(&data), Step::ChoosePeer);
        data["inputShare"]["enabled"] = true.into();
        data["inputShare"]["deviceId"] = "missing".into();
        assert_eq!(step(&data), Step::Review);
        data["inputShare"]["deviceId"] = "b".into();
        assert_eq!(step(&data), Step::Retry);
        data["inputShare"]["available"] = false.into();
        assert_eq!(step(&data), Step::RestoreHelper);
        data["standalone"] = true.into();
        assert_eq!(step(&data), Step::LaunchTray);
    }

    #[test]
    fn listener_and_client_get_different_network_advice() {
        let mut data = json!({"devices":[{"id":"a","paired":true}],"inputShare":{
            "deviceId":"a","enabled":true,"available":true,"running":true,"state":"waiting"}});
        assert_eq!(step(&data), Step::Network);
        assert!(network_hint(&json!("listen")).contains("lanhub-kvm.exe"));
        assert!(network_hint(&json!("connect")).contains("无需新增入站规则"));
        data["inputShare"]["state"] = "peer-permissions".into();
        assert_eq!(step(&data), Step::PeerPermission);
        data["inputShare"]["state"] = "display-check".into();
        assert_eq!(step(&data), Step::DisplayCheck);
        data["inputShare"]["state"] = "receiving".into();
        assert_eq!(step(&data), Step::Connected);
    }
}
