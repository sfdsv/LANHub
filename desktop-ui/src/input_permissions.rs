//! The dashboard can request a macOS prompt on a click. Only the OS can grant it.
//! Sessions always use the tray's separately validated, existing peer grant.
use super::*;
use std::path::{Path, PathBuf};

const PANEL: &str = "permissions-设置 Mac 键鼠权限";
const CONTROL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
const MONITOR: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent";

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
}

#[derive(Default)]
pub(super) struct Guide {
    shown_for: Option<String>,
    access: [bool; 2],
    requested: [bool; 2],
    checking: bool,
    awaiting_helper: Option<Instant>,
}

fn permissions() -> [bool; 2] {
    // SAFETY: side-effect-free checks. No dialog, key or pointer input.
    unsafe {
        [
            AXIsProcessTrusted() && CGPreflightPostEventAccess(),
            CGPreflightListenEventAccess(),
        ]
    }
}

fn app_path(exe: &Path) -> Option<PathBuf> {
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(Path::to_owned)
}

pub(super) fn blocked(data: &Value) -> Option<&str> {
    let share = &data["inputShare"];
    let msg = share["message"].as_str()?;
    if data["standalone"] == true
        || share["available"] != true
        || share["enabled"] != true
        || share["running"] != false
        || !(share["state"] == "permissions"
            || (share["state"] == "error"
                && (msg.contains("辅助功能") || msg.contains("输入监控"))))
    {
        return None;
    }
    input_share::target(data)?["id"].as_str()
}

impl Hub {
    pub(super) fn open_permission_guide(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = blocked(&self.data) {
            self.permissions.shown_for = Some(id.to_owned());
            self.permissions.access = permissions();
            self.begin(PANEL, cx);
        }
    }

    // TCC preflights use synchronous OS IPC. Do not repeat them on snapshot ticks.
    pub(super) fn refresh_permissions(&mut self, cx: &mut Context<Self>) {
        if self.modal == PANEL {
            self.permissions.access = permissions();
            cx.notify();
        }
    }

    // Open once on the device page. Never interrupt another dialog, a file
    // picker or a transfer. Dismissal lasts until a new grant or UI launch.
    pub(super) fn update_permission_guide(&mut self, cx: &mut Context<Self>) {
        let share = &self.data["inputShare"];
        if share["enabled"] != true {
            self.permissions = Guide::default();
        }
        if self.modal == PANEL {
            // Launch acknowledgement precedes the helper's own permission
            // check. Its first "waiting" snapshot is not proof of success.
            if share["state"] == "waiting"
                && share["deviceId"].as_str() == self.permissions.shown_for.as_deref()
                && self
                    .permissions
                    .awaiting_helper
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
            {
                return;
            }
            self.permissions.awaiting_helper = None;
            if share["enabled"] != true
                || share["deviceId"].as_str() != self.permissions.shown_for.as_deref()
                || share["running"] == true
                || blocked(&self.data).is_none()
            {
                self.close(cx);
                return;
            }
            return;
        }
        if self.page == 0
            && self.modal.is_empty()
            && self.confirm_box.is_none()
            && !self.picking
            && self.note.is_empty()
            && let Some(id) = blocked(&self.data)
            && self.permissions.shown_for.as_deref() != Some(id)
        {
            self.open_permission_guide(cx);
        }
    }

    fn permission_step(&self, index: usize, cx: &mut Context<Self>) -> Div {
        let (title, desc, url) = if index == 0 {
            (
                "1   控制这台 Mac",
                "若只看到「无项目」和「实时活动」，点「完成」。这里没有全选。返回「系统与 App 保护覆盖」主列表。",
                CONTROL,
            )
        } else {
            (
                "2   输入监控",
                "在「输入监控」里打开 LANHub。若列表里没有它，点左下角「＋」添加当前应用。",
                MONITOR,
            )
        };
        let ok = self.permissions.access[index];
        let mut head = row().gap(px(10.)).child(strong(title, 15.)).child(spacer());
        if ok {
            head = head.child(text("已允许", 14., TEAL));
        } else if !self.permissions.requested[index] {
            head = head.child(button(
                ("request-input", index),
                "请求授权",
                cx,
                move |h, _, cx| {
                    if blocked(&h.data).is_none() {
                        return;
                    }
                    // SAFETY: this click explicitly requests the selected OS dialog.
                    // macOS may suppress repeat requests, so keep Settings available.
                    h.permissions.requested[index] = true;
                    unsafe {
                        if index == 0 {
                            CGRequestPostEventAccess();
                        } else {
                            CGRequestListenEventAccess();
                        }
                    }
                    h.permissions.access = permissions();
                    if !h.permissions.access[index] {
                        h.note = "如果系统没有弹窗，请点这一项右侧的「打开设置」。".into();
                    }
                    cx.notify();
                },
            ));
        } else {
            head = head.child(text("待允许", 13., 0xb85a13));
        }
        head = head.child(button(
            ("privacy", index),
            "打开设置",
            cx,
            move |_, _, cx| cx.open_url(url),
        ));
        let mut card = surface().p(px(14.)).gap(px(7.)).child(head);
        if !ok {
            card = card.child(text(desc, 14., INK));
            if index == 0 {
                card=card
                    .child(text("主列表中若已有仅限部分 App 的 LANHub，选中它点「−」，再点「＋」添加当前 LANHub.app。",14.,INK))
                    .child(text("在添加时的弹窗，点左下角「覆盖系统保护」。右侧「选取 App」只允许逐个指定。",14.,TEAL))
                    .child(text("逐项阅读并确认 5 项风险，再点「允许系统与 App 保护覆盖」并验证身份。旧版系统直接打开「辅助功能」中的 LANHub。",13.,QUIET));
            }
        }
        card
    }

    pub(super) fn permission_dialog(&self, cx: &mut Context<Self>) -> Div {
        let path = std::env::current_exe().ok().and_then(|exe| app_path(&exe));
        let mut footer = row().gap(px(8.)).flex_shrink_0();
        if let Some(path) = path {
            footer = footer.child(button(
                "locate-app",
                "在访达中显示 LANHub",
                cx,
                move |_, _, cx| cx.reveal_path(&path),
            ));
        }
        footer = footer
            .child(button("guide-image","按钮位置图",cx,|_,_,cx|{
                cx.open_url("https://resource.logitech.com/content/dam/support/logi-options-plus/macos-permissions/logi-options-override-system-protections.png");
            }))
            .child(spacer())
            .child(button("guide-later", "稍后", cx, |h, _, cx| h.close(cx)));
        if self.permissions.checking || self.permissions.awaiting_helper.is_some() {
            footer = footer.child(text("正在检测…", 14., TEAL));
        } else {
            footer = footer.child(primary(
                "guide-check",
                "重新检测并连接",
                cx,
                |h, _, cx| {
                    let Some(id) = blocked(&h.data).map(str::to_owned) else {
                        h.close(cx);
                        return;
                    };
                    if h.permissions.shown_for.as_deref() != Some(id.as_str())
                        || h.permissions.checking
                    {
                        return;
                    }
                    h.refresh_permissions(cx);
                    h.permissions.checking = true;
                    h.call(
                        "inputStart",
                        json!({"deviceId":id,"retry":true}),
                        cx,
                        |h, reply, cx| {
                            h.permissions.checking = false;
                            if let Err(e) = reply {
                                h.note = e;
                            } else {
                                h.permissions.awaiting_helper = Some(Instant::now());
                            }
                            h.refresh(cx);
                        },
                    );
                },
            ));
        }
        column().gap(px(12.)).w_full()
            .child(text("共享键鼠需要控制整个桌面并读取键盘和鼠标输入。权限涉及密码等敏感信息，请只在信任 LANHub 和配对电脑时允许。",14.,QUIET))
            .child(self.permission_step(0,cx))
            .child(self.permission_step(1,cx))
            .when(input_share::target(&self.data).is_some_and(|d|d["role"]=="listen"),|v|{
                v.child(text("本机还需接收连接。若防火墙询问 lanhub-kvm，请核对它来自 LANHub，再允许传入连接。此项与上面两种权限相互独立。",13.,INK))
            })
            .child(text("按系统提示重启应用。两端就绪后，在 Windows 按 Ctrl + Alt + 1 控制 Mac。",13.,QUIET)
               .when(self.data["inputShare"]["followDisplay"]!=true,|v|v.hidden().h(px(0.))))
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_requires_a_live_grant_and_a_permission_error() {
        let data = json!({"devices":[{"id":"x","paired":true}],
            "inputShare":{"enabled":true,"available":true,"running":false,"deviceId":"x","state":"error","message":"请开启输入监控"}});
        assert_eq!(blocked(&data), Some("x"));
        for (key, value) in [
            ("available", json!(false)),
            ("running", json!(true)),
            ("enabled", json!(false)),
            ("deviceId", json!("y")),
            ("state", json!("waiting")),
            ("message", json!("无法绑定端口")),
        ] {
            let mut other = data.clone();
            other["inputShare"][key] = value;
            assert_eq!(blocked(&other), None);
        }
        let mut blocked_helper = data.clone();
        blocked_helper["inputShare"]["state"] = json!("permissions");
        blocked_helper["inputShare"]["message"] = json!("尚未允许控制这台 Mac");
        assert_eq!(blocked(&blocked_helper), Some("x"));
        let mut standalone = data;
        standalone["standalone"] = json!(true);
        assert!(blocked(&standalone).is_none());
    }

    #[test]
    fn finder_reveals_the_enclosing_app_not_the_helper() {
        assert_eq!(
            app_path(Path::new("/User Apps/LANHub.app/Contents/MacOS/ui/lanhub")),
            Some(PathBuf::from("/User Apps/LANHub.app"))
        );
        assert!(app_path(Path::new("/tmp/debug/ui/lanhub")).is_none());
    }
}
