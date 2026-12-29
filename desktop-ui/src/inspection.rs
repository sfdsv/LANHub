//! On-demand checks are scoped to the dialog that requested them.
use super::disks::size_label;
use super::*;

impl Hub {
    pub(super) fn check_inbox(&mut self, device: &Value, cx: &mut Context<Self>) {
        self.selected = device.clone();
        self.begin("inspect-检查接收目录与空间", cx);
        let epoch = self.epoch;
        self.call(
            "inspectInbox",
            json!({"deviceId":device["id"]}),
            cx,
            move |h, result, _| {
                if h.epoch == epoch {
                    h.inspection = Some(result);
                }
            },
        );
    }

    pub(super) fn inspection_panel(&self, cx: &mut Context<Self>) -> Div {
        let device = self.selected.clone();
        let mut panel = column().gap(px(14.)).child(strong(s(&device["name"]), 16.));
        match self.inspection.as_ref() {
            None => return panel.child(text("正在通过 SFTP 检查接收目录…", 14., TEAL)),
            Some(Err(error)) => panel = panel.child(text(error.clone(), 14., 0xb33730)),
            Some(Ok(report)) => {
                let exists = report["exists"] == true;
                panel = panel
                    .child(text(
                        format!(
                            "{}   ·   SFTP 已连接   ·   握手 {} ms",
                            s(&report["endpoint"]),
                            report["handshakeMs"]
                        ),
                        14.,
                        TEAL,
                    ))
                    .child(text(
                        if exists {
                            "接收目录已存在"
                        } else {
                            "接收目录尚未创建，发送时将尝试创建"
                        },
                        14.,
                        INK,
                    ))
                    .child(text(s(&report["path"]), 14., QUIET));
                if !exists {
                    panel = panel.child(text(
                        format!("按已有父目录估算空间  ·  {}", s(&report["volumePath"])),
                        13.,
                        QUIET,
                    ));
                }
                if let (Some(total), Some(avail)) = (
                    report["volume"]["total"].as_u64(),
                    report["volume"]["available"].as_u64(),
                ) && total > 0
                {
                    let used = 1. - (avail.min(total) as f64 / total as f64) as f32;
                    let color = if used > 0.9 { 0xbb491b } else { TEAL };
                    panel = panel
                        .child(
                            row()
                                .justify_between()
                                .child(strong(format!("可用 {}", size_label(avail)), 16.))
                                .child(text(format!("总计 {}", size_label(total)), 14., QUIET)),
                        )
                        .child(
                            div()
                                .w_full()
                                .h(px(7.))
                                .rounded_full()
                                .bg(rgb(BORDER))
                                .child(
                                    div()
                                        .h_full()
                                        .rounded_full()
                                        .w(gpui::relative(used))
                                        .bg(rgb(color)),
                                ),
                        );
                } else {
                    panel = panel.child(text(
                        report["capacityError"]
                            .as_str()
                            .unwrap_or("服务端未提供磁盘容量信息。")
                            .to_owned(),
                        14.,
                        QUIET,
                    ));
                }
                panel = panel.child(text(
                    "只读检查，不验证写入权限。可用空间以所在文件系统为准，账号配额可能更低。",
                    13.,
                    QUIET,
                ));
            }
        }
        let browse = device.clone();
        let can_browse = self
            .inspection
            .as_ref()
            .is_some_and(|r| r.as_ref().is_ok_and(|v| v["exists"] == true));
        panel.child(
            row()
                .gap(px(10.))
                .justify_end()
                .child(button(
                    "retry-inspection",
                    "重新检查",
                    cx,
                    move |h, _, cx| h.check_inbox(&device, cx),
                ))
                .when(can_browse, |v| {
                    v.child(primary(
                        "browse-checked",
                        "浏览目录",
                        cx,
                        move |h, _, cx| {
                            h.close(cx);
                            h.open_inbox_sftp(browse.clone(), cx);
                        },
                    ))
                }),
        )
    }
}
