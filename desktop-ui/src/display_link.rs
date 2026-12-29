//! Connection labels describe the two video cables, never the current picture.
use super::*;

fn port_name(port: &str) -> &'static str {
    match port {
        "dp1" => "DisplayPort 1",
        "hdmi1" => "HDMI 1",
        "hdmi2" => "HDMI 2",
        "hdmi" => "HDMI · 编号待确认",
        "auto" => "清除校准",
        _ => "未识别",
    }
}

fn hint(data: &Value) -> (&'static str, bool) {
    let map = &data["displayLink"];
    let local = &map["local"];
    let peer = &map["peer"];
    if local["present"] != true {
        return (
            "未找到唯一的 LG 显示器。请检查电源、视频线和本机的 LG 快捷键程序。",
            false,
        );
    }
    if map["conflict"] == true {
        return (
            "两台电脑指向同一个接口。请核对接线，在使用 HDMI 的电脑上修正编号。",
            false,
        );
    }
    if local["port"] == "hdmi" {
        return (
            "已识别 HDMI，显示器没有返回编号。请查看本机视频线连接的显示器插口。",
            false,
        );
    }
    if local["source"] == "unknown" {
        return ("本机接口无法判断，请检查转接器或重新接线。", false);
    }
    if peer["present"] != true {
        return (
            "还没有同一台屏幕的对端记录。请让两端都运行新版 LG 快捷键程序并开启相互授权的键鼠共享。",
            false,
        );
    }
    if peer["port"] == "hdmi" {
        return (
            "请在另一台电脑的「我的设备 → 显示器」中确认 HDMI 编号。",
            false,
        );
    }
    if peer["source"] == "unknown" {
        return ("对方没有识别接口，请在另一台电脑上检查接线。", false);
    }
    (
        "两端接口不同。若在 HDMI 1 和 HDMI 2 之间换线，请在连接 HDMI 的电脑上重新核对编号。",
        true,
    )
}
fn cable(label: &'static str, data: &Value) -> Div {
    let source = match data["source"].as_str() {
        Some("edid") => "自动识别",
        Some("manual") => "手动校准",
        _ if data["present"] == true => "待确认",
        _ => "无记录",
    };
    surface()
        .p(px(14.))
        .gap(px(8.))
        .child(
            row()
                .child(strong(label, 15.))
                .child(spacer())
                .child(text(source, 13., QUIET)),
        )
        .child(strong(port_name(&s(&data["port"])), 18.))
}

impl Hub {
    pub(super) fn display_dialog(&self, cx: &mut Context<Self>) -> Div {
        let map = &self.data["displayLink"];
        let mac = cfg!(target_os = "macos");
        let (message, ok) = hint(&self.data);
        let mut view=column().gap(px(12.)).w_full()
            .child(text("显示的是视频线接入的端口。对方一栏保留最近一次核对的记录，无法据此判断屏幕正在显示哪台电脑。",14.,QUIET))
            .child(cable(if mac{"本机 · Mac"}else{"本机 · Windows"},&map["local"]))
            .child(cable(if mac{"对方 · Windows"}else{"对方 · Mac"},&map["peer"]))
            .child(text(message,14.,if ok{TEAL}else{0xa04b0a}));
        if map["local"]["raw"] == "hdmi" {
            let mut choices = row().gap(px(8.)).child(strong("本机接口", 14.));
            for (i, port) in ["hdmi1", "hdmi2", "auto"].into_iter().enumerate() {
                if map["local"]["port"] == port
                    || (port == "auto" && map["local"]["source"] != "manual")
                {
                    continue;
                }
                let version = map["version"].clone();
                choices=choices.child(button(("cable",i),port_name(port),cx,move|h,_,cx|{
                    let label=if port=="auto"{"清除本机的 HDMI 编号。未能自动识别时，键鼠联动将暂停。".to_string()}else{format!("将本机在这台 LG 上的接口设为 {}。修改后两端将重新核对接线，不会立即切换画面。",port_name(port))};
                    let request=json!({"version":version,"port":port});
                    h.confirm("确认显示器接线",label,cx,move|h,cx|h.run("displaySet",request,cx));
                }));
            }
            view = view.child(choices);
        }
        view.child(
            row()
                .gap(px(8.))
                .child(button("refresh-cables", "刷新记录", cx, |h, _, cx| {
                    h.refresh(cx)
                }))
                .child(spacer())
                .child(primary("finish-cables", "完成", cx, |h, _, cx| {
                    h.close(cx)
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn calibration_guides_the_cable_owner() {
        let mut data = json!({"displayLink":{"local":{"present":true,"port":"dp1","source":"edid"},"peer":{"present":true,"port":"hdmi","source":"unknown"}}});
        assert!(hint(&data).0.contains("另一台"));
        data["displayLink"]["peer"] = json!({"present":true,"port":"hdmi1","source":"manual"});
        assert!(hint(&data).1);
        data["displayLink"]["conflict"] = json!(true);
        assert!(!hint(&data).1);
        assert!(!hint(&json!({})).1);
    }
}
