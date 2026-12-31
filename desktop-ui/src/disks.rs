//! Network disks. The worker owns the mount table and revalidates every
//! operation. Viewing saved parameters never connects to a remote host.
use super::*;
use crate::{pagination::Page, remote_space as space, usage::Volume};

#[path = "nas/mod.rs"]
mod nas;
#[path = "remote_report.rs"]
mod remote_report;

fn smb(entry: &Value) -> bool {
    entry["protocol"] == "smb"
}

fn protocol(entry: &Value) -> &'static str {
    if smb(entry) { "SMB" } else { "SSHFS" }
}

fn saved_source(entry: &Value) -> String {
    let alias = entry["alias"].as_str().unwrap_or_default();
    let remote = entry["remote"].as_str().unwrap_or_default();
    if smb(entry) {
        format!("//{alias}/{remote}")
    } else {
        format!("{alias}:{remote}")
    }
}

fn at_target<'a>(status: &'a Value, target: &str) -> Option<&'a Value> {
    status["mounts"].as_array()?.iter().find(|row| {
        if status["windows"] == true {
            row["target"]
                .as_str()
                .is_some_and(|v| v.eq_ignore_ascii_case(target))
        } else {
            row["target"] == target
        }
    })
}

fn free_drive(status: &Value, target: &str) -> bool {
    status["drives"]
        .as_array()
        .is_some_and(|drives| drives.iter().any(|v| v == target))
        && at_target(status, target).is_none()
}

// Finder can report an escaped SMB URI. Compare its bytes once, without
// changing the original mount identity used for opening and unmounting.
fn share_matches(live: &str, saved: &str) -> bool {
    let Some(uri) = live.strip_prefix("smb:") else {
        return live.eq_ignore_ascii_case(saved);
    };
    if uri.eq_ignore_ascii_case(saved) {
        return true;
    }
    let mut bytes = uri.as_bytes();
    for expected in saved.bytes() {
        let actual = match bytes {
            [b'%', hi, lo, rest @ ..] => {
                let (Some(hi), Some(lo)) = ((*hi as char).to_digit(16), (*lo as char).to_digit(16))
                else {
                    return false;
                };
                bytes = rest;
                (hi * 16 + lo) as u8
            }
            [byte, rest @ ..] => {
                bytes = rest;
                *byte
            }
            [] => return false,
        };
        if !actual.eq_ignore_ascii_case(&expected) {
            return false;
        }
    }
    bytes.is_empty()
}

fn same_share(status: &Value, source: &str) -> bool {
    status["mounts"].as_array().is_some_and(|rows| {
        rows.iter().any(|v| {
            smb(v)
                && v["source"]
                    .as_str()
                    .is_some_and(|s| share_matches(s, source))
        })
    })
}

/// The source and mount point must both match. A letter used by another
/// protocol is a conflict even when a saved alias still exists.
fn saved_target_issue(status: &Value, entry: &Value) -> Option<&'static str> {
    let windows = status["windows"] == true;
    let target = entry["target"].as_str()?;
    let source = saved_source(entry);
    let mounted = at_target(status, target);
    let same = if smb(entry) && !windows {
        same_share(status, &source)
    } else {
        mounted.is_some_and(|row| {
            if smb(row) != smb(entry) {
                return false;
            }
            let current = row["source"].as_str().unwrap_or_default();
            if smb(entry) {
                current.eq_ignore_ascii_case(&source)
            } else {
                current == source
                    || (entry["remote"] == "~" && Some(current) == source.strip_suffix('~'))
            }
        })
    };
    if same {
        Some("已挂载到此位置")
    } else if windows && !free_drive(status, target) {
        Some("原盘符已占用或不可用")
    } else if mounted.is_some() {
        Some("本机挂载点已占用")
    } else {
        None
    }
}

fn manage_args(entry: &Value) -> Option<Value> {
    if entry["owned"] != true {
        return None;
    }
    let mut args = json!({"source":entry["source"],"target":entry["target"]});
    if smb(entry) {
        args["protocol"] = json!("smb");
    }
    Some(args)
}

fn valid_server(host: &str) -> bool {
    if host.bytes().all(|v| v.is_ascii_digit() || v == b'.') {
        return host.parse::<std::net::Ipv4Addr>().is_ok();
    }
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn valid_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.split('/').any(|p| matches!(p, "." | ".."))
        && !path.chars().any(char::is_control)
}

/// On GNOME the share URI is derived by the worker. Never reuse an SSHFS
/// path, username or an implicitly substituted Windows drive.
fn mount_args(
    status: &Value,
    share: bool,
    alias: &str,
    remote: &str,
    target: &str,
) -> Result<Value, &'static str> {
    let windows = status["windows"] == true;
    let (alias, remote) = (alias.trim(), remote.trim());
    let target = if share && !windows { "" } else { target.trim() };
    if windows && !free_drive(status, target) {
        return Err("请重新选择空闲盘符。");
    }
    if share {
        if !valid_server(alias) {
            return Err("服务器请填写 DNS 名称或 IPv4 地址。");
        }
        if remote.is_empty()
            || remote.encode_utf16().count() > 80
            || remote.ends_with('.')
            || remote.contains(['\\', '/', ':', '?', '*', '"', '<', '>', '|'])
            || remote.chars().any(char::is_control)
        {
            return Err("请填写单个共享名，不含目录路径。");
        }
        if !windows && same_share(status, &format!("//{alias}/{remote}")) {
            return Err("此共享已挂载。");
        }
        return Ok(json!({"protocol":"smb","alias":alias,"remote":remote,"target":target}));
    }
    if alias.is_empty() {
        return Err("请选择 SSH 主机。");
    }
    if remote != "~" && (!valid_path(remote) || remote.contains([',', '\\', '"'])) {
        return Err("远程目录请使用 ~ 或绝对路径，例如 /data 或 /C:/Data。");
    }
    if !windows && (!valid_path(target) || target.trim_matches('/').is_empty()) {
        return Err("请填写本机挂载点的绝对路径。");
    }
    if at_target(status, target).is_some() {
        return Err("挂载点已占用，请选择其他位置。");
    }
    Ok(json!({"alias":alias,"remote":remote,"target":target}))
}

const NEW: &str = "disk-新建网络磁盘";
const EDIT: &str = "disk-修改挂载参数";
const DETAILS: &str = "disk-挂载状态";
const WARN: u32 = 0xab461f;

const GAP: f32 = 12.;
const TOOLBAR: f32 = 36.;
const LOCAL: f32 = 72.;
const MOUNT_HEIGHT: f32 = 100.;
const HISTORY_HEIGHT: f32 = 132.;
const PAGER_BREAKPOINT: f32 = 724.;

// An unavailable provider may also mean a failed session or driver check.
// The tray currently reports package failures through its diagnostic string.
fn needs_install(status: &Value, share: bool) -> bool {
    if share {
        return status["smbAvailable"] == false
            && cfg!(target_os = "linux")
            && status["smbMessage"]
                .as_str()
                .is_some_and(|message| message.contains("gvfs-backends"));
    }
    status["available"] == false
        && (cfg!(any(windows, target_os = "macos"))
            || status["message"]
                .as_str()
                .is_some_and(|message| message.contains("安装 SSHFS")))
}

fn mount_details_label(status: &Value) -> &'static str {
    if needs_install(status, false) || needs_install(status, true) {
        "安装说明 ›"
    } else if status["available"] == false || status["smbAvailable"] == false {
        "排查说明 ›"
    } else {
        "详情 ›"
    }
}

#[cfg(target_os = "linux")]
fn package_command(share: bool) -> &'static str {
    if share {
        "sudo apt install gvfs-backends libglib2.0-bin"
    } else {
        "sudo apt install sshfs fuse3 openssh-client"
    }
}

fn mount_help(share: bool, install: bool, cx: &mut Context<Hub>) -> Div {
    #[cfg(target_os = "linux")]
    {
        if !install {
            return text(
                if share {
                    "请在图形桌面会话中检查 GVfs 和会话总线，然后重新检测。"
                } else {
                    "请使用普通用户的桌面会话，检查 /dev/fuse 和用户级 systemd 服务。"
                },
                13.,
                QUIET,
            );
        }
        let command = package_command(share);
        row()
            .gap(px(8.))
            .flex_wrap()
            .child(text("Ubuntu", 13., QUIET))
            .child(strong(command, 13.))
            .child(button(
                if share {
                    "copy-smb-install"
                } else {
                    "copy-sshfs-install"
                },
                "复制命令",
                cx,
                move |hub, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(command.into()));
                    hub.note = "已复制安装命令".into();
                },
            ))
    }
    #[cfg(windows)]
    {
        let _ = install;
        if share {
            return text(
                "SMB 由 Windows 提供，请在资源管理器中检查共享连接和当前登录会话。",
                13.,
                QUIET,
            );
        }
        column()
            .gap(px(8.))
            .child(text(
                "先安装 WinFsp，再安装 SSHFS-Win。请核对发布者并按系统提示授权。",
                13.,
                INK,
            ))
            .child(
                row()
                    .gap(px(8.))
                    .child(button("winfsp", "WinFsp 发布页", cx, |_, _, cx| {
                        cx.open_url("https://github.com/winfsp/winfsp/releases")
                    }))
                    .child(button(
                        "sshfs-win",
                        "SSHFS-Win 发布页",
                        cx,
                        |_, _, cx| cx.open_url("https://github.com/winfsp/sshfs-win/releases"),
                    )),
            )
    }
    #[cfg(target_os = "macos")]
    {
        let _ = install;
        if share {
            return text(
                "SMB 由 macOS 提供，请在访达中检查共享和登录提示。",
                13.,
                QUIET,
            );
        }
        column().gap(px(8.))
            .child(text("先安装 macFUSE，再安装 SSHFS。请核对发布者并按系统提示授权。sshfs 应位于 /opt/homebrew/bin 或 /usr/local/bin。",13., INK))
            .child(row().child(button("macfuse", "macFUSE 与 SSHFS 下载页", cx, |_, _, cx| cx.open_url("https://macfuse.github.io/"))))
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (share, install, cx);
        text("请检查系统挂载组件和当前用户权限。", 13., QUIET)
    }
}

fn mount_page(history: bool, total: usize, anchor: usize, height: f32, width: f32) -> Page {
    let available = height - TOOLBAR - STATUS_HEIGHT - 2. * GAP;
    let (head, stride) = if history {
        (0., HISTORY_HEIGHT + GAP)
    } else {
        (LOCAL + GAP, MOUNT_HEIGHT + GAP)
    };
    let fit = |extra: f32| Page::fit(total, anchor, available - head + GAP - extra, stride);
    let page = fit(0.);
    if page.pages > 1 && width < PAGER_BREAKPOINT {
        fit(TOOLBAR + GAP)
    } else {
        page
    }
}

fn last_used(entry: &Value) -> String {
    let time = entry["lastUsed"]
        .as_i64()
        .and_then(|time| jiff::Timestamp::from_second(time).ok())
        .map(|time| {
            time.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "未知".into());
    let origin = if entry["imported"] == true {
        "终端记录"
    } else {
        "最近挂载"
    };
    format!("{origin}  {time}")
}

#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
enum DiskView {
    #[default]
    Mounted,
    Nas,
    History,
    Report,
}

#[derive(Default)]
pub(super) struct DiskState {
    nas: nas::State,
    remote: remote_report::State,
    volumes: HashMap<String, space::Reply<Volume>>,
    checking: Option<space::Job>,
    scan_instance: String,
    scan: Option<space::Job>,
    report: Option<space::Reply<space::Home>>,
    status: Value,
    aliases: Vec<String>,
    alias_error: String,
    busy: String,
    message: String,
    failed: bool,
    view: DiskView,
    mounted_anchor: usize,
    history_anchor: usize,
    scroll: gpui::ScrollHandle,
    trail: crate::navigation::Trail<DiskView>,
    draft: Draft,
}

#[derive(Default)]
struct Draft {
    previous: Value,
    smb: bool,
    alias: String,
    choosing_alias: bool,
    reopen_alias: bool,
    auto_target: String,
    drive: String,
    error: String,
}

impl Draft {
    fn navigate_alias(&mut self, direction: gpui::NavigationDirection) -> bool {
        use gpui::NavigationDirection::{Back, Forward};
        if self.smb || self.alias.is_empty() {
            return false;
        }
        match direction {
            Back if self.choosing_alias => {
                self.choosing_alias = false;
                self.reopen_alias = true;
            }
            Forward if self.reopen_alias => {
                self.choosing_alias = true;
                self.reopen_alias = false;
            }
            _ => return false,
        }
        true
    }
}

impl DiskState {
    fn status_line(&self) -> (&str, u32) {
        if !self.busy.is_empty() {
            return (&self.busy, TEAL);
        }
        if self.failed && !self.message.is_empty() {
            return (&self.message, WARN);
        }
        if self.status.is_null() {
            return ("挂载状态未知，请刷新", WARN);
        }
        if let Some(problem) = self.status["historyWarning"]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            return (problem, WARN);
        }
        if self.no_drive() {
            return ("没有空闲盘符", WARN);
        }
        if !needs_install(&self.status, false)
            && let Some(problem) = self.ssh_problem()
        {
            return (problem, WARN);
        }
        if !needs_install(&self.status, true)
            && let Some(problem) = self.status["smbMessage"].as_str().filter(|s| !s.is_empty())
        {
            return (problem, WARN);
        }
        if !self.message.is_empty() {
            return (&self.message, TEAL);
        }
        if self.rows("mounts").is_empty() {
            ("", QUIET)
        } else {
            ("修改或删除会影响远端原件", QUIET)
        }
    }

    fn report_entry(&self) -> Option<(usize, &Value)> {
        self.rows("mounts").iter().enumerate().find(|(_, entry)| {
            self.analysis_alias(entry).is_some() && entry["instance"] == self.scan_instance
        })
    }

    fn change_status(&mut self, status: Value, focus_new: bool) {
        // Keep the full inventory for mount ownership and conflict checks.
        if focus_new
            && let Some(after) = status["mounts"].as_array()
            && let Some(i) = after.iter().position(|entry| {
                entry["owned"] == true
                    && !self.rows("mounts").iter().any(|old| {
                        old["target"] == entry["target"] && old["source"] == entry["source"]
                    })
            })
        {
            self.mounted_anchor = i;
            self.scroll.set_offset(Default::default());
        }
        self.status = status;
        self.mounted_anchor = self
            .mounted_anchor
            .min(self.rows("mounts").len().saturating_sub(1));
        self.history_anchor = self
            .history_anchor
            .min(self.rows("history").len().saturating_sub(1));
    }

    fn go_to(&mut self, history: bool, anchor: usize) {
        if history {
            self.history_anchor = anchor;
        } else {
            self.mounted_anchor = anchor;
        }
        self.scroll.set_offset(Default::default());
    }

    fn visit(&mut self, next: DiskView) -> bool {
        if next == self.view
            || (next == DiskView::Report && self.scan.is_none() && self.report.is_none())
        {
            return false;
        }
        self.trail.visit(self.view);
        self.scroll.set_offset(Default::default());
        self.view = next;
        true
    }

    fn travel(&mut self, direction: gpui::NavigationDirection) -> bool {
        while let Some(view) = self.trail.step(self.view, direction) {
            if view != self.view {
                self.scroll.set_offset(Default::default());
                self.view = view;
                return true;
            }
        }
        false
    }

    // There is just one live job or cached reply. A remount or a new request
    // must not make old history entries point at another host's report.
    fn discard_report(&mut self) {
        self.scan = None;
        self.report = None;
        self.scan_instance.clear();
        self.remote = Default::default();
        if self.view == DiskView::Report {
            self.scroll.set_offset(Default::default());
            self.view = DiskView::Mounted;
        }
        self.trail.retain(|view| *view != DiskView::Report);
    }

    fn analysis_alias<'a>(&self, entry: &'a Value) -> Option<&'a str> {
        if entry["owned"] != true || smb(entry) {
            return None;
        }
        let (alias, _) = entry["source"].as_str()?.split_once(':')?;
        (space::safe_alias(alias) && self.aliases.iter().any(|a| a == alias)).then_some(alias)
    }

    fn windows(&self) -> bool {
        self.status["windows"] == true
    }

    fn rows(&self, key: &str) -> &[Value] {
        self.status[key]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn drives(&self) -> impl Iterator<Item = &str> {
        self.rows("drives")
            .iter()
            .filter_map(Value::as_str)
            .filter(|drive| at_target(&self.status, drive).is_none())
    }

    fn no_drive(&self) -> bool {
        self.windows() && self.drives().next().is_none()
    }

    fn ssh_problem(&self) -> Option<&str> {
        if self.status["available"] != true {
            Some(
                self.status["message"]
                    .as_str()
                    .filter(|v| !v.is_empty())
                    .unwrap_or("无法确认 SSHFS 状态，请重新检测。"),
            )
        } else if !self.alias_error.is_empty() {
            Some(&self.alias_error)
        } else if self.aliases.is_empty() {
            Some("请先在「SSH 管理」中添加 SSH 别名。")
        } else if !self.windows()
            && !self.status["home"]
                .as_str()
                .is_some_and(|v| v.starts_with('/'))
        {
            Some("无法确定本机用户目录，请刷新挂载状态。")
        } else {
            None
        }
    }

    fn available(&self, share: bool) -> bool {
        !self.no_drive()
            && if share {
                self.status["smbAvailable"] == true
            } else {
                self.ssh_problem().is_none()
            }
    }

    fn can_add(&self) -> bool {
        self.available(true) || self.available(false)
    }

    fn missing_alias(&self, entry: &Value) -> bool {
        !smb(entry)
            && self.alias_error.is_empty()
            && !self.aliases.iter().any(|v| entry["alias"] == v.as_str())
    }

    fn draft_for(&self, item: Option<&Value>) -> Draft {
        let mut draft = Draft::default();
        if let Some(item) = item {
            draft.previous = item.clone();
            draft.smb = smb(item);
            if !draft.smb && !self.missing_alias(item) {
                draft.alias = s(&item["alias"]);
            }
            let target = s(&item["target"]);
            if self.windows() && free_drive(&self.status, &target) {
                draft.drive = target;
            }
        } else {
            draft.smb =
                !self.available(false) || (self.view == DiskView::Nas && self.available(true));
            draft.drive = self.drives().next().unwrap_or_default().to_owned();
        }
        draft.choosing_alias = draft.alias.is_empty();
        draft
    }
}

impl Hub {
    pub(super) fn disk_dialog_navigation(
        &mut self,
        direction: gpui::NavigationDirection,
        cx: &mut Context<Self>,
    ) {
        if self.modal == DETAILS {
            if direction == gpui::NavigationDirection::Back {
                self.close(cx);
            }
            return;
        }
        if !matches!(self.modal, NEW | EDIT) || !self.disks.busy.is_empty() {
            return;
        }
        if self.disks.draft.navigate_alias(direction) {
            cx.notify();
        } else if direction == gpui::NavigationDirection::Back {
            self.confirm_leave(cx);
        }
    }

    fn display_disk_view(&mut self, view: DiskView, cx: &mut Context<Self>) {
        if self.disks.visit(view) {
            if view == DiskView::Report
                && let Some((index, _)) = self.disks.report_entry()
            {
                self.disks.mounted_anchor = index;
            }
            self.branch_navigation();
            cx.notify();
        }
    }

    pub(super) fn disk_navigation(
        &mut self,
        direction: gpui::NavigationDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.disks.view == DiskView::Nas && self.nas_navigation(direction, cx) {
            return true;
        }
        if self.disks.view == DiskView::Report && self.report_navigation(direction, cx) {
            return true;
        }
        let handled = self.disks.travel(direction);
        if handled {
            cx.notify();
        }
        handled
    }

    fn read_volumes(&mut self, cx: &mut Context<Self>) {
        self.scan_nas(cx);
        let d = &mut self.disks;
        if d.report_entry().is_none() && !d.remote.moving() {
            d.discard_report();
        }
        self.probe_volumes(cx);
    }

    fn probe_volumes(&mut self, cx: &mut Context<Self>) {
        let d = &mut self.disks;
        let targets = std::iter::once(String::new())
            .chain(d.rows("mounts").iter().filter_map(|item| {
                item["target"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            }))
            .collect();
        let job = space::Job::default();
        let rx = space::capacities(targets, &job);
        let token = job.token();
        d.volumes.clear();
        d.checking = Some(job);
        cx.spawn(async move |this, cx| {
            while let Ok((target, result)) = rx.recv().await {
                if this
                    .update(cx, |h, cx| {
                        if h.disks
                            .checking
                            .as_ref()
                            .is_some_and(|job| job.matches(&token))
                        {
                            h.disks.volumes.insert(target, result);
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn enter_disks(&mut self, cx: &mut Context<Self>) {
        if !self.disks.busy.is_empty() {
            return;
        }
        self.disks.busy = "正在读取本机挂载…".into();
        self.disks.alias_error.clear();
        self.disks.message.clear();
        self.call("sshList", json!({}), cx, |hub, result, cx| {
            match result {
                Ok(Value::Array(rows)) => {
                    hub.disks.aliases = rows
                        .iter()
                        .map(|h| s(&h["alias"]))
                        .filter(|v| !v.is_empty())
                        .collect()
                }
                Ok(_) => {
                    hub.disks.aliases.clear();
                    hub.disks.alias_error = "无法读取 SSH 主机。".into();
                }
                Err(error) => {
                    hub.disks.aliases.clear();
                    hub.disks.alias_error = format!("读取 SSH 主机失败 · {error}");
                }
            }
            // Host lookup is optional for SMB. Always read the OS inventory.
            hub.call("sshMountStatus", json!({}), cx, |hub, reply, cx| {
                let disks = &mut hub.disks;
                disks.busy.clear();
                disks.failed = reply.is_err();
                match reply {
                    Ok(status) => {
                        disks.change_status(status, false);
                        hub.read_volumes(cx);
                    }
                    Err(error) => {
                        disks.message = error;
                        hub.scan_nas(cx);
                    }
                }
            });
        });
    }

    fn disk_request(&mut self, op: &'static str, args: Value, cx: &mut Context<Self>) {
        if !self.disks.busy.is_empty() {
            return;
        }
        let (busy, done) = match op {
            "sshMount" if smb(&args) => (
                "正在连接 SMB 共享，如有提示请在系统窗口中完成认证…",
                "已挂载 SMB 共享",
            ),
            "sshMount" => ("正在通过 SSHFS 挂载，请稍候…", "已挂载 SSHFS 目录"),
            "sshRemount" => ("正在重新挂载…", "已重新挂载"),
            "sshMountForget" => ("正在删除挂载记录…", "已删除这条挂载历史"),
            "sshUnmount" => ("正在卸载…", "已卸载网络磁盘"),
            "sshMountOpen" => ("正在打开挂载目录…", ""),
            _ => return,
        };
        if matches!(op, "sshMount" | "sshRemount") {
            self.branch_navigation();
        }
        self.disks.busy = busy.into();
        self.disks.message.clear();
        self.call(op, args, cx, move |hub, reply, cx| {
            let state = &mut hub.disks;
            state.busy.clear();
            state.failed = reply.is_err();
            match reply {
                Ok(status) => {
                    // Older workers returned null when opening a folder.
                    if status.is_object() {
                        state.change_status(status, matches!(op, "sshMount" | "sshRemount"));
                    }
                    if matches!(op, "sshMount" | "sshRemount") {
                        state.visit(DiskView::Mounted);
                    }
                    state.message = done.into();
                    if matches!(op, "sshMount" | "sshRemount" | "sshUnmount") {
                        hub.read_volumes(cx);
                    }
                }
                Err(error) => state.message = error,
            }
        });
    }

    fn unmount_disk(&mut self, entry: &Value, cx: &mut Context<Self>) {
        if self.nas_busy() || self.remote_moving() {
            self.note = "请先等待当前操作结束。".into();
            return;
        }
        let Some(args) = manage_args(entry) else {
            return;
        };
        let warning = if self.disks.windows() && !smb(entry) {
            "请先关闭此盘上的文件并等待复制完成。WinFsp 无法确认文件是否仍在使用，卸载可能中断读写。"
        } else {
            "请先保存并关闭正在使用的文件，等待复制完成。卸载会断开本机访问，保留远端文件。"
        };
        self.confirm(
            "卸载此目录？",
            format!(
                "远端  {}\n本机  {}\n\n{warning}",
                s(&entry["source"]),
                s(&entry["target"])
            ),
            cx,
            move |hub, cx| hub.disk_request("sshUnmount", args, cx),
        );
    }

    fn forget_disk(&mut self, entry: &Value, cx: &mut Context<Self>) {
        let args = json!({"historyId":entry["id"]});
        self.confirm(
            "删除这条挂载历史？",
            format!(
                "远端  {}\n本机  {}\n\n只删除这条记录，不会卸载目录或删除文件。",
                saved_source(entry),
                s(&entry["target"])
            ),
            cx,
            move |hub, cx| hub.disk_request("sshMountForget", args, cx),
        );
    }

    fn edit_disk(&mut self, item: Option<&Value>, cx: &mut Context<Self>) {
        let disks = &self.disks;
        if !disks.busy.is_empty()
            || !item.map_or_else(|| disks.can_add(), |v| disks.available(smb(v)))
        {
            return;
        }
        let draft = disks.draft_for(item);
        self.begin(if item.is_some() { EDIT } else { NEW }, cx);
        self.set(
            "disk-server",
            if draft.smb {
                s(&draft.previous["alias"])
            } else {
                String::new()
            },
            cx,
        );
        self.set(
            "disk-share",
            if draft.smb {
                s(&draft.previous["remote"])
            } else {
                String::new()
            },
            cx,
        );
        self.set(
            "disk-remote",
            if !draft.smb && item.is_some() {
                s(&draft.previous["remote"])
            } else {
                "~".into()
            },
            cx,
        );
        self.set(
            "disk-target",
            if !draft.smb {
                s(&draft.previous["target"])
            } else {
                String::new()
            },
            cx,
        );
        self.disks.draft = draft;
    }

    fn choose_alias(&mut self, alias: &str, cx: &mut Context<Self>) {
        if !self.disks.windows() {
            let current = self.get("disk-target", cx);
            if current.is_empty() || current == self.disks.draft.auto_target {
                let home = s(&self.disks.status["home"]);
                let target = format!("{}/LANHub-Mounts/{alias}", home.trim_end_matches('/'));
                self.set("disk-target", &target, cx);
                self.disks.draft.auto_target = target;
            }
        }
        self.disks.draft.alias = alias.into();
        self.disks.draft.choosing_alias = false;
        self.disks.draft.reopen_alias = false;
        self.disks.draft.error.clear();
    }

    fn mount_disk(&mut self, cx: &mut Context<Self>) {
        let state = &self.disks;
        let draft = &state.draft;
        if !matches!(self.modal, NEW | EDIT)
            || !state.busy.is_empty()
            || !state.available(draft.smb)
        {
            return;
        }
        let (alias, remote) = if draft.smb {
            (self.get("disk-server", cx), self.get("disk-share", cx))
        } else {
            (draft.alias.clone(), self.get("disk-remote", cx))
        };
        let target = if state.windows() {
            draft.drive.clone()
        } else {
            self.get("disk-target", cx)
        };
        match mount_args(&state.status, draft.smb, &alias, &remote, &target) {
            Ok(args) => {
                self.close(cx);
                self.disk_request("sshMount", args, cx);
            }
            Err(error) => self.disks.draft.error = error.into(),
        }
    }

    fn volume_line(&self, target: &str) -> Div {
        match self.disks.volumes.get(target) {
            Some(Ok(v)) if v.total > 0 => {
                let used = 1.0 - (v.available as f32 / v.total as f32).clamp(0., 1.);
                let color = if used >= 0.9 { WARN } else { TEAL };
                row()
                    .gap(px(12.))
                    .child(
                        text(
                            format!(
                                "{} 可用，共 {}",
                                size_label(v.available),
                                size_label(v.total)
                            ),
                            13.,
                            color,
                        )
                        .w(px(179.))
                        .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(6.))
                            .bg(rgb(0xe3ebed))
                            .rounded_full()
                            .child(
                                div()
                                    .w(gpui::relative(used))
                                    .h_full()
                                    .rounded_full()
                                    .bg(rgb(color)),
                            ),
                    )
            }
            Some(Ok(_)) => text("容量不可用", 13., QUIET),
            Some(Err(e)) => text(e.clone(), 13., WARN).truncate(),
            None => text("正在读取容量…", 13., QUIET),
        }
    }

    fn live_disk(&self, i: usize, entry: &Value, cx: &mut Context<Self>) -> Div {
        let owned = entry["owned"] == true;
        let alias = self.disks.analysis_alias(entry);
        let mut head = row()
            .gap(px(8.))
            .child(icon("inbox", 21., if owned { TEAL } else { QUIET }))
            .child(
                strong(s(&entry["source"]), 15.)
                    .min_w_0()
                    .flex_1()
                    .truncate(),
            )
            .child(
                text(
                    if owned {
                        protocol(entry).to_owned()
                    } else {
                        format!("{} · 外部挂载", protocol(entry))
                    },
                    13.,
                    QUIET,
                )
                .flex_shrink_0(),
            );
        if smb(entry) {
            let target = entry.clone();
            head = head.child(button(
                ("nas-files", i),
                "浏览传输",
                cx,
                move |h, _, cx| h.open_live_share(&target, cx),
            ));
        }
        if alias.is_some() {
            let d = &self.disks;
            if entry["instance"] == d.scan_instance && (d.scan.is_some() || d.report.is_some()) {
                let label = if d.scan.is_some() {
                    "查看进度"
                } else {
                    "查看报告"
                };
                head = head.child(button(("home-show", i), label, cx, |h, _, cx| {
                    h.display_disk_view(DiskView::Report, cx)
                }));
            } else if !d.remote.moving() {
                let current = entry.clone();
                head = head.child(button(
                    ("home-scan", i),
                    "分析主目录",
                    cx,
                    move |h, _, cx| h.analyze_home(&current, cx),
                ));
            }
        }
        if self.disks.busy.is_empty()
            && let Some(args) = manage_args(entry)
        {
            let unmount = entry.clone();
            head = head
                .child(button(
                    ("disk-open", i),
                    "打开目录",
                    cx,
                    move |hub, _, cx| hub.disk_request("sshMountOpen", args.clone(), cx),
                ))
                .child(button(
                    ("disk-unmount", i),
                    "卸载",
                    cx,
                    move |hub, _, cx| hub.unmount_disk(&unmount, cx),
                ));
        }
        let target = s(&entry["target"]);
        let location = if target.starts_with("smb://") {
            format!("系统共享  {target}")
        } else {
            format!("本机  {target}")
        };
        surface()
            .py(px(9.))
            .gap(px(3.))
            .child(head)
            .child(text(location, 13., QUIET).truncate())
            .child(self.volume_line(&s(&entry["target"])))
    }

    fn history_disk(&self, i: usize, entry: &Value, cx: &mut Context<Self>) -> Div {
        let state = &self.disks;
        let idle = state.busy.is_empty();
        let missing = state.missing_alias(entry);
        let problem = saved_target_issue(&state.status, entry);
        let id = s(&entry["id"]);
        let has_id = !id.is_empty();
        let summary = row()
            .gap(px(10.))
            .min_w_0()
            .flex_1()
            .child(icon("server", 21., TEAL))
            .child(text(protocol(entry), 14., TEAL))
            .child(strong(s(&entry["alias"]), 15.).min_w_0().truncate());
        let can_edit = idle && state.available(smb(entry));
        let mut head = row().gap(px(10.));
        if can_edit {
            let item = entry.clone();
            head = head.child(
                action(("disk-history-edit", i), cx, move |hub, _, cx| {
                    hub.edit_disk(Some(&item), cx)
                })
                .flex_1()
                .min_w_0()
                .p(px(4.))
                .child(summary)
                .child(text("编辑 ›", 13., TEAL).flex_shrink_0()),
            );
        } else {
            head = head.child(summary);
        }
        if can_edit && !missing && problem.is_none() && has_id {
            head = head.child(primary(
                ("disk-remount", i),
                "重新挂载",
                cx,
                move |hub, _, cx| {
                    hub.disk_request("sshRemount", json!({"historyId":id}), cx);
                },
            ));
        }
        if idle && has_id {
            let item = entry.clone();
            head = head.child(button(
                ("disk-forget", i),
                "删除记录",
                cx,
                move |hub, _, cx| hub.forget_disk(&item, cx),
            ));
        }
        let mut footer = row().gap(px(8.)).child(
            text(last_used(entry), 13., QUIET)
                .flex_1()
                .min_w_0()
                .truncate(),
        );
        if missing {
            footer = footer.child(text("SSH 别名已失效", 13., WARN));
        }
        if let Some(issue) = problem {
            footer = footer.child(if issue == "已挂载到此位置" {
                text("已挂载", 13., TEAL)
            } else {
                text(issue, 13., WARN)
            });
        }
        surface()
            .h(px(HISTORY_HEIGHT))
            .justify_center()
            .py(px(8.))
            .gap(px(4.))
            .child(head)
            .child(text(format!("远端  {}", s(&entry["remote"])), 13., QUIET).truncate())
            .child(text(format!("本机  {}", s(&entry["target"])), 14., INK).truncate())
            .child(footer)
    }

    pub(super) fn disk_status(&self, cx: &mut Context<Self>) -> Div {
        let disks = &self.disks;
        let status = &disks.status;
        if status.is_null() {
            let line = if disks.busy.is_empty() {
                "挂载状态未知，请返回页面检查错误后刷新。"
            } else {
                "正在读取本机挂载…"
            };
            return surface().child(text(line, 14., QUIET));
        }
        let mut head = row().gap(px(12.)).child(icon("devices", 21., TEAL));
        for (kind, key) in [("SSHFS", "available"), ("SMB", "smbAvailable")] {
            if let Some(ready) = status[key].as_bool() {
                let title = if cfg!(target_os = "macos") && key == "available" && ready {
                    "已找到 SSHFS 命令".to_owned()
                } else {
                    format!("{kind} {}", if ready { "可用" } else { "不可用" })
                };
                head = head.child(
                    text(title, 15., if ready { TEAL } else { QUIET })
                        .font_weight(FontWeight::BOLD),
                );
            }
        }
        let mut card = surface().gap(px(6.)).child(head);
        if let Some(problem) = disks.ssh_problem() {
            card = card.child(text(problem.to_owned(), 13., WARN));
        } else if let Some(info) = status["message"]
            .as_str()
            .filter(|v| !v.is_empty() && *v != "SSHFS 可用")
        {
            card = card.child(text(
                info.trim_start_matches("SSHFS 可用，").to_owned(),
                13.,
                QUIET,
            ));
        }
        #[cfg(target_os = "macos")]
        if status["available"] == true {
            card = card.child(text(
                "需安装 macFUSE 才能挂载。请在主目录内选择自己拥有的空目录。",
                13.,
                QUIET,
            ));
        }
        if status["available"] == false {
            card = card.child(mount_help(false, needs_install(status, false), cx));
        }
        if let Some(info) = status["smbMessage"].as_str().filter(|v| !v.is_empty()) {
            card = card.child(text(info.to_owned(), 13., WARN));
        }
        if status["smbAvailable"] == false {
            card = card.child(mount_help(true, needs_install(status, true), cx));
        }
        if disks.no_drive() {
            card = card.child(text("本机没有空闲盘符。", 13., WARN));
        }
        if status["smbAvailable"] == true {
            card = card.child(text("SMB 由系统认证，LANHub 不保存密码。", 13., QUIET));
        }
        if disks.can_add() || !disks.rows("mounts").is_empty() {
            card = card.child(text("修改或删除挂载文件会直接影响远端原件。", 13., QUIET));
        }
        if let Some(info) = status["historyWarning"].as_str().filter(|v| !v.is_empty()) {
            card = card.child(text(info.to_owned(), 13., WARN));
        }
        card
    }

    fn mount_status_bar(&self, cx: &mut Context<Self>) -> Div {
        let disks = &self.disks;
        let status = &disks.status;
        if self.nas_busy() {
            return self.nas_task_bar(cx);
        }
        let mut bar = status_bar();
        for (label, key) in [("SSHFS", "available"), ("SMB", "smbAvailable")] {
            if let Some(ready) = status[key].as_bool() {
                let state = if !ready {
                    "不可用"
                } else if cfg!(target_os = "macos") && key == "available" {
                    "已安装"
                } else {
                    "可用"
                };
                let color = if ready { TEAL } else { WARN };
                bar = bar.child(status_indicator(format!("{label} {state}"), color));
            }
        }
        let (message, color) = disks.status_line();
        bar.child(
            text(message.to_owned(), 13., color)
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .child(
            action("disk-details", cx, |h, _, cx| h.begin(DETAILS, cx))
                .h(px(30.))
                .px(px(6.))
                .flex_shrink_0()
                .child(text(mount_details_label(status), 13., TEAL)),
        )
    }

    pub(super) fn disks_page(&self, cx: &mut Context<Self>) -> Div {
        let disks = &self.disks;
        let history = disks.view == DiskView::History;
        let report = disks.view == DiskView::Report;
        let rows = disks.rows(if history { "history" } else { "mounts" });
        let anchor = if history {
            disks.history_anchor
        } else {
            disks.mounted_anchor
        };
        let page = mount_page(
            history,
            rows.len(),
            anchor,
            self.body_height,
            self.body_width,
        );
        let mut tabs = row().gap(px(8.)).h(px(TOOLBAR)).flex_shrink_0();
        for (id, label, key, view) in [
            ("disk-current", "已挂载", "mounts", DiskView::Mounted),
            ("disk-nas", "NAS", "nas", DiskView::Nas),
            ("disk-history", "挂载历史", "history", DiskView::History),
        ] {
            let title = if view == DiskView::Nas {
                self.nas_title()
            } else {
                format!("{label}  {}", disks.rows(key).len())
            };
            let click = move |hub: &mut Hub, _: &mut Window, cx: &mut Context<Hub>| {
                if view == DiskView::Nas {
                    hub.show_nas(cx)
                } else {
                    hub.display_disk_view(view, cx)
                }
            };
            tabs = tabs.child(
                if disks.view == view || (report && view == DiskView::Mounted) {
                    primary(id, title, cx, click)
                } else {
                    button(id, title, cx, click)
                },
            );
        }
        tabs = tabs.child(spacer());
        if disks.view == DiskView::Nas {
            return self.nas_page(tabs, cx);
        }
        if report {
            return self.report_page(tabs, cx);
        }
        let mut extra = None;
        if let Some(pager) = self.disk_pager(page, rows.len(), cx, move |h, offset| {
            h.disks.go_to(history, offset)
        }) {
            if self.body_width < PAGER_BREAKPOINT {
                extra = Some(
                    row()
                        .h(px(TOOLBAR))
                        .flex_shrink_0()
                        .justify_end()
                        .child(pager),
                );
            } else {
                tabs = tabs.child(pager);
            }
        }
        if disks.busy.is_empty() {
            tabs = tabs.child(refresh_button(cx, |hub, _, cx| hub.enter_disks(cx)));
            if disks.can_add() {
                tabs = tabs.child(primary("disk-add", "新建挂载", cx, |hub, _, cx| {
                    hub.edit_disk(None, cx)
                }));
            }
        }
        // Only the middle pane scrolls, e.g. a long remote usage report.
        let mut list = column()
            .id("network-disk-items")
            .track_scroll(&disks.scroll)
            .flex_1()
            .min_h_0()
            .gap(px(GAP))
            .overflow_y_scroll();
        if !disks.status.is_null() {
            if !history {
                list = list.child(
                    surface()
                        .h(px(LOCAL))
                        .py(px(8.))
                        .gap(px(3.))
                        .justify_center()
                        .child(
                            action("local-title", cx, |h, _, cx| h.navigate(4, cx))
                                .w_full()
                                .p(px(4.))
                                .child(icon("devices", 21., TEAL))
                                .child(strong("本机 · 主目录所在卷", 15.).flex_1())
                                .child(text("磁盘分析 ›", 13., TEAL)),
                        )
                        .child(self.volume_line("")),
                );
            }
            if rows.is_empty() {
                list = list.child(surface().child(text(
                    if history {
                        "暂无挂载历史"
                    } else {
                        "暂无网络磁盘"
                    },
                    14.,
                    QUIET,
                )));
            }
            for (i, item) in rows.iter().enumerate().take(page.end).skip(page.start) {
                list = list.child(if history {
                    self.history_disk(i, item, cx)
                } else {
                    self.live_disk(i, item, cx)
                        .h(px(MOUNT_HEIGHT))
                        .justify_center()
                });
            }
        }
        column()
            .h(px(self.body_height))
            .gap(px(GAP))
            .child(tabs)
            .children(extra)
            .child(list)
            .child(self.mount_status_bar(cx))
    }

    fn disk_aliases(&self, cx: &mut Context<Self>) -> Div {
        let draft = &self.disks.draft;
        let label = if draft.alias.is_empty() {
            "请选择 SSH 主机".into()
        } else {
            format!("SSH 主机   ·   {}", draft.alias)
        };
        let len = self.disks.aliases.len();
        let mut content = column().gap(px(6.)).child(
            row()
                .gap(px(8.))
                .child(strong(label, 14.).flex_1().min_w_0().truncate())
                .when(draft.choosing_alias && len > 4, |r| {
                    r.child(text(format!("共 {len} 台 · 滚动查看更多"), 13., QUIET).flex_shrink_0())
                }),
        );
        if !draft.previous.is_null() && draft.alias.is_empty() {
            content = content.child(text(
                format!(
                    "原别名 {} 已不存在，请重新选择 SSH 主机。",
                    s(&draft.previous["alias"])
                ),
                13.,
                WARN,
            ));
        }
        if !draft.choosing_alias {
            return row()
                .gap(px(10.))
                .child(content.flex_1().min_w_0())
                .child(button("disk-choose", "更换主机", cx, |hub, _, _| {
                    hub.disks.draft.choosing_alias = true;
                    hub.disks.draft.reopen_alias = false;
                }));
        }
        content.child(
            gpui::uniform_list(
                "disk-aliases",
                len,
                cx.processor(|hub, range: std::ops::Range<usize>, _, cx| {
                    range
                        .filter_map(|i| {
                            let alias = hub.disks.aliases.get(i)?.clone();
                            let label = alias.clone();
                            let selected = alias == hub.disks.draft.alias;
                            Some(
                                action(("disk-alias", i), cx, move |hub, _, cx| {
                                    hub.choose_alias(&alias, cx)
                                })
                                .w_full()
                                .h(px(32.))
                                .px(px(10.))
                                .justify_start()
                                .when(selected, |row| row.bg(rgb(0xe3f3f0)))
                                .child(text(label, 14., TEAL).truncate()),
                            )
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .h(px((len.min(4) * 32) as f32))
            .w_full()
            .flex_shrink_0(),
        )
    }

    fn disk_drives(&self, cx: &mut Context<Self>) -> Div {
        let draft = &self.disks.draft;
        let mut content = column().gap(px(6.)).child(strong("本机盘符", 14.));
        if !draft.previous.is_null() && draft.drive.is_empty() {
            content = content.child(text(
                format!(
                    "原盘符 {} 已占用或不可用，请选择空闲盘符。",
                    s(&draft.previous["target"])
                ),
                13.,
                WARN,
            ));
        }
        let mut drives = row().w_full().flex_wrap().gap(px(6.));
        for (i, letter) in self.disks.drives().enumerate() {
            let name = letter.to_owned();
            let click = move |hub: &mut Hub, _: &mut Window, _: &mut Context<Hub>| {
                hub.disks.draft.drive = name.clone();
                hub.disks.draft.error.clear();
            };
            let choice = if letter == draft.drive {
                primary(("disk-drive", i), letter.to_owned(), cx, click)
            } else {
                button(("disk-drive", i), letter.to_owned(), cx, click)
            };
            drives = drives.child(choice.w(px(41.)).px(px(0.)).h(px(34.)));
        }
        content.child(drives)
    }

    pub(super) fn disk_dialog(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.disks;
        if self.modal == DETAILS {
            let info = if !state.busy.is_empty() {
                &state.busy
            } else {
                &state.message
            };
            return column()
                .gap(px(10.))
                .when(!info.is_empty(), |v| {
                    v.child(text(
                        info.clone(),
                        14.,
                        if state.failed && state.busy.is_empty() {
                            WARN
                        } else {
                            TEAL
                        },
                    ))
                })
                .when(!state.status.is_null(), |v| v.child(self.disk_status(cx)))
                .when(state.busy.is_empty(), |v| {
                    v.child(row().justify_end().child(button(
                        "mount-recheck",
                        "重新检测",
                        cx,
                        |hub, _, cx| {
                            hub.close(cx);
                            hub.enter_disks(cx);
                        },
                    )))
                });
        }
        let draft = &state.draft;
        let mut form = column().gap(px(12.)).flex_shrink_0();
        if draft.previous.is_null() {
            let mut choices = row().gap(px(8.));
            for (name, share) in [("SSHFS", false), ("SMB", true)] {
                if !state.available(share) {
                    choices = choices.child(text(format!("{name} 不可用"), 13., QUIET));
                    continue;
                }
                let click = move |hub: &mut Hub, _: &mut Window, _: &mut Context<Hub>| {
                    hub.disks.draft.smb = share;
                    hub.disks.draft.reopen_alias = false;
                    hub.disks.draft.error.clear();
                };
                choices = choices.child(if share == draft.smb {
                    primary(name, name, cx, click)
                } else {
                    button(name, name, cx, click)
                });
            }
            form = form.child(choices);
        } else {
            form = form.child(strong(protocol(&draft.previous), 15.));
        }
        if draft.smb {
            form = form
                .child(self.field("disk-server", "服务器 · DNS 或 IPv4", cx))
                .child(self.field("disk-share", "共享名 · 不含地址或路径", cx));
        } else {
            form = form.child(self.disk_aliases(cx)).child(self.field(
                "disk-remote",
                "远程目录 · ~ 或绝对路径（/data、/C:/Data）",
                cx,
            ));
        }
        if state.windows() {
            form = form.child(self.disk_drives(cx));
        } else if draft.smb {
            form = form.child(text("挂载后可在文件管理器中打开共享。", 13., QUIET));
        } else {
            form = form
                .child(self.field("disk-target", "本机挂载点", cx))
                .child(text("请填写可读写空目录的绝对路径。", 13., QUIET));
        }
        form = form
            .child(text(
                if draft.smb {
                    "如需 SMB 登录，请在系统窗口输入凭据。"
                } else {
                    "先核对主机指纹，在「SSH 管理」测试免密登录。"
                },
                13.,
                QUIET,
            ))
            .child(text("挂载后修改或删除文件会直接影响远端原件。", 13., QUIET));
        if !draft.error.is_empty() {
            form = form.child(text(draft.error.clone(), 14., WARN));
        }
        let can_submit =
            (draft.smb || !draft.alias.is_empty()) && (!state.windows() || !draft.drive.is_empty());
        let footer = row()
            .justify_end()
            .gap(px(8.))
            .when(can_submit, |r| {
                r.child(primary("disk-go", "挂载", cx, |hub, _, cx| {
                    hub.mount_disk(cx)
                }))
            })
            .when(!can_submit, |r| {
                r.child(text("挂载", 14., QUIET).px(px(12.)))
            });
        form.child(footer)
    }
}

pub(super) fn size_label(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "B";
    for suffix in ["KB", "MB", "GB", "TB", "PB"] {
        if value < 1000. {
            break;
        }
        value /= 1000.;
        unit = suffix;
    }
    format!("{value:.1} {unit}")
}

fn home_summary(home: &space::Home) -> Div {
    let description = if home.windows {
        "文件逻辑大小，跳过链接"
    } else {
        "实际占用，限同一文件系统"
    };
    let mut panel = column()
        .gap(px(6.))
        .p(px(12.))
        .rounded(px(9.))
        .bg(rgb(0xf4f8f9))
        .child(strong(
            format!("{}   ·   {}", home.path, size_label(home.total)),
            14.,
        ))
        .child(text(
            format!("{description}，显示占用最多的 12 项。"),
            13.,
            QUIET,
        ));
    if home.partial {
        panel = panel.child(text("部分目录无法读取，以下为不完整统计。", 13., WARN));
    }
    for (amount, name) in &home.dirs {
        let frac = (*amount as f32 / home.total.max(1) as f32).min(1.);
        panel = panel.child(
            row()
                .gap(px(10.))
                .child(text(name.clone(), 13., INK).flex_1().min_w_0().truncate())
                .child(
                    div()
                        .w(gpui::relative(0.28))
                        .h(px(5.))
                        .rounded_full()
                        .bg(rgb(0xd8e7e7))
                        .child(
                            div()
                                .w(gpui::relative(frac))
                                .h_full()
                                .rounded_full()
                                .bg(rgb(TEAL)),
                        ),
                )
                .child(text(size_label(*amount), 13., TEAL).w(px(92.)).text_right()),
        );
    }
    panel
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::NavigationDirection::{Back, Forward};

    #[test]
    fn network_pages_fit_the_visible_pane_and_cover_all_entries() {
        for (height, width) in [
            (364., 582.),
            (560., 560.),
            (598., 800.),
            (930., 1660.),
            (1320., 1250.),
        ] {
            for history in [true, false] {
                for count in [0, 1, 2, 4, 6, 15, 70] {
                    let mut offset = 0;
                    loop {
                        let page = mount_page(history, count, offset, height, width);
                        let header = if page.pages > 1 && width < PAGER_BREAKPOINT {
                            2. * TOOLBAR + GAP
                        } else {
                            TOOLBAR
                        };
                        let used = header
                            + STATUS_HEIGHT
                            + 2. * GAP
                            + if history { 0. } else { LOCAL + GAP }
                            + (page.end - page.start) as f32
                                * (if history {
                                    HISTORY_HEIGHT
                                } else {
                                    MOUNT_HEIGHT
                                } + GAP)
                            - GAP;
                        assert!(used <= height, "needed {used} of {height} for {page:?}");
                        assert_eq!(page.start, offset);
                        if page.end == count {
                            break;
                        }
                        assert_eq!(page.next(), page.end);
                        assert!(page.next() > offset);
                        offset = page.next();
                    }
                }
            }
        }
        assert_eq!(mount_page(true, 6, 0, 930., 1660.).end, 5);
        assert_eq!(mount_page(false, 4, 0, 930., 1660.).pages, 1);
    }

    #[test]
    fn tabs_keep_offsets_and_prune_deleted_pages_without_losing_reports() {
        let mut state = DiskState {
            aliases: vec!["dev".into()],
            ..Default::default()
        };
        let mounts:Vec<_>=(0..8).map(|i|json!({"source":"dev:/work","target":format!("/mnt/{i}"),"instance":format!("mount-{i}"),"owned":true})).collect();
        state.change_status(json!({"mounts":mounts,"history":[1,2,3,4,5,6]}), false);
        state.go_to(false, 6);
        state.visit(DiskView::History);
        state.go_to(true, 5);
        state.travel(Back);
        assert_eq!((state.mounted_anchor, state.history_anchor), (6, 5));
        state.scan_instance = "mount-7".into();
        assert_eq!(state.report_entry().unwrap().0, 7);
        state.change_status(json!({"mounts":mounts[..3].to_vec(),"history":[1]}), false);
        assert_eq!((state.mounted_anchor, state.history_anchor), (2, 0));
        assert!(state.report_entry().is_none());
        state.change_status(json!({"mounts":mounts,"history":[]}), true);
        assert_eq!(state.mounted_anchor, 3);
    }

    #[test]
    fn installation_help_requires_a_missing_component() {
        for status in [
            Value::Null,
            json!({}),
            json!({"available":true,"smbAvailable":true,"smbMessage":"暂时无法核实 SMB 归属"}),
            json!({"windows":true,"available":true,"drives":[]}),
        ] {
            assert_eq!(mount_details_label(&status), "详情 ›");
        }
        assert_eq!(
            mount_details_label(&json!({"smbAvailable":false, "smbMessage":"会话异常"})),
            "排查说明 ›"
        );
        assert_eq!(
            mount_details_label(
                &json!({"available":false,"message":"需要安装 SSHFS、FUSE 3 和 OpenSSH 客户端"})
            ),
            "安装说明 ›"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_session_errors_do_not_offer_package_commands() {
        for message in [
            "当前环境没有可用的 FUSE 设备",
            "需要当前用户的 systemd 服务会话",
        ] {
            assert_eq!(
                mount_details_label(&json!({"available":false,"message":message})),
                "排查说明 ›"
            );
        }
        let status = json!({"smbAvailable":false,"smbMessage":"请安装 gvfs-backends 和 libglib2.0-bin 后再使用 SMB"});
        assert!(needs_install(&status, true));
        assert!(!needs_install(&status, false));
        assert_eq!(
            package_command(true),
            "sudo apt install gvfs-backends libglib2.0-bin"
        );
        assert_eq!(
            package_command(false),
            "sudo apt install sshfs fuse3 openssh-client"
        );
    }

    #[test]
    fn shared_status_prioritizes_progress_and_errors_across_tabs() {
        let mut state = DiskState {
            aliases: vec!["dev".into()],
            status: json!({"home":"/home/dev","available":true,"smbAvailable":true}),
            ..Default::default()
        };
        let normal = state.status_line().0.to_owned();
        state.visit(DiskView::History);
        assert_eq!(state.status_line().0, normal);
        state.status["historyWarning"] = json!("history");
        assert_eq!(state.status_line(), ("history", WARN));
        state.message = "failed".into();
        state.failed = true;
        assert_eq!(state.status_line(), ("failed", WARN));
        state.busy = "refresh".into();
        assert_eq!(state.status_line(), ("refresh", TEAL));
    }

    #[test]
    fn disk_tabs_only_record_changes_and_branch_on_explicit_navigation() {
        let mut state = DiskState::default();
        assert!(!state.visit(DiskView::Mounted));
        assert!(!state.visit(DiskView::Report));
        assert!(state.visit(DiskView::History));
        assert!(!state.visit(DiskView::History));
        assert!(state.travel(Back));
        assert_eq!(state.view, DiskView::Mounted);
        assert!(!state.travel(Back));
        assert!(state.travel(Forward));
        assert_eq!(state.view, DiskView::History);
        assert!(state.travel(Back));
        state.report = Some(Err("offline".into()));
        assert!(state.visit(DiskView::Report));
        assert!(!state.travel(Forward));
    }

    #[test]
    fn navigating_around_a_report_does_not_restart_or_cancel_the_scan() {
        let mut state = DiskState {
            scan: Some(space::Job::default()),
            scan_instance: "mount-a".into(),
            ..Default::default()
        };
        let token = state.scan.as_ref().unwrap().token();
        assert!(state.visit(DiskView::Report));
        assert!(state.visit(DiskView::History));
        assert!(state.travel(Back));
        assert_eq!(state.view, DiskView::Report);
        assert!(state.travel(Back));
        assert_eq!(state.view, DiskView::Mounted);
        assert!(state.travel(Forward));
        assert!(state.scan.as_ref().unwrap().matches(&token));
        assert!(!token.load(std::sync::atomic::Ordering::Relaxed));
        assert!(state.travel(Forward));
        state.discard_report();
        assert!(token.load(std::sync::atomic::Ordering::Relaxed));
        assert!(state.travel(Back));
        assert_eq!(state.view, DiskView::Mounted);
        assert!(!state.travel(Back));
        assert!(state.travel(Forward));
        assert_eq!(state.view, DiskView::History);
    }

    #[test]
    fn alias_picker_only_navigates_when_an_existing_choice_can_be_restored() {
        let mut draft = Draft {
            choosing_alias: true,
            ..Default::default()
        };
        assert!(!draft.navigate_alias(Back));
        draft.alias = "lab".into();
        assert!(draft.navigate_alias(Back));
        assert!(!draft.choosing_alias);
        assert!(draft.navigate_alias(Forward));
        assert!(draft.choosing_alias);
        assert_eq!(draft.alias, "lab");
        draft.smb = true;
        assert!(!draft.navigate_alias(Back));
    }

    #[test]
    fn smb_does_not_need_ssh_and_uses_system_authentication() {
        let state = DiskState {
            status: json!({"smbAvailable":true,"windows":false}),
            alias_error: "读取失败".into(),
            ..Default::default()
        };
        assert!(state.can_add());
        assert!(!state.available(false));
        assert!(state.draft_for(None).smb);
        for server in [
            "user@files",
            "nas.example:445",
            "192.0.2.256",
            "smb://nas",
            "",
        ] {
            assert!(mount_args(&state.status, true, server, "Docs", "").is_err());
        }
        for path in ["", ".", "a/b", "a\\b", "foo:", "x\nx"] {
            assert!(mount_args(&state.status, true, "nas", path, "").is_err());
        }
        assert_eq!(
            mount_args(&state.status, true, "office-nas", "共享 文件", "/ignored").unwrap(),
            json!({"protocol":"smb","alias":"office-nas","remote":"共享 文件","target":""})
        );
    }

    #[test]
    fn windows_never_substitutes_an_unavailable_letter() {
        let entry = json!({"protocol":"smb","alias":"nas","remote":"files","target":"X:"});
        let state = DiskState {
            status: json!({"smbAvailable":true,"windows":true,"drives":["Y:"],
            "mounts":[{"source":"other:/","target":"X:","owned":false}]}),
            ..Default::default()
        };
        assert!(state.draft_for(Some(&entry)).drive.is_empty());
        assert!(
            saved_target_issue(&state.status, &entry)
                .unwrap()
                .contains("占用")
        );
        assert!(!state.missing_alias(&entry));
        assert!(mount_args(&state.status, true, "nas", "files", "X:").is_err());
        assert_eq!(
            mount_args(&state.status, true, "nas", "files", "Y:").unwrap(),
            json!({"protocol":"smb","alias":"nas","remote":"files","target":"Y:"})
        );
    }

    #[test]
    fn old_sshfs_history_and_protocol_specific_mount_identity() {
        let entry = json!({"alias":"studio","remote":"~","target":"/mnt/studio","imported":true,"lastUsed":1700000000});
        let mut state = DiskState {
            status: json!({"windows":false,"available":true,"home":"/home/test",
            "mounts":[{"source":"studio:","target":"/mnt/studio","owned":true}]}),
            ..Default::default()
        };
        assert!(last_used(&entry).starts_with("终端记录"));
        assert!(state.missing_alias(&entry));
        assert!(state.draft_for(Some(&entry)).alias.is_empty());
        state.aliases.push("studio".into());
        assert!(!state.missing_alias(&entry));
        assert_eq!(
            saved_target_issue(&state.status, &entry),
            Some("已挂载到此位置")
        );
        assert_eq!(
            manage_args(&state.status["mounts"][0]).unwrap(),
            json!({"source":"studio:","target":"/mnt/studio"})
        );
        for remote in ["", "../bad", "/x,allow_other", "/x/../z"] {
            assert!(mount_args(&state.status, false, "studio", remote, "/mnt/ok").is_err());
        }
        for path in ["", "/", "relative", "/mnt/studio", "/mnt/.."] {
            assert!(mount_args(&state.status, false, "studio", "~", path).is_err());
        }
        assert_eq!(
            mount_args(&state.status, false, "studio", "/中文", "/home/test/data").unwrap(),
            json!({"alias":"studio","remote":"/中文","target":"/home/test/data"})
        );
    }

    #[test]
    fn finder_mounts_match_history_and_reject_duplicate_connections() {
        for (source, share) in [
            ("smb://NAS/Docs", "docs"),
            ("smb://NAS/数据%201", "数据 1"),
            ("smb://NAS/%e6%95%b0%E6%8D%AE%201", "数据 1"),
            ("smb://NAS/100%25", "100%"),
        ] {
            let row =
                json!({"protocol":"smb","source":source,"target":"/Volumes/Docs","owned":true});
            let status = json!({"windows":false,"mounts":[row]});
            let entry = json!({"protocol":"smb","alias":"nas","remote":share,"target":format!("smb://nas/{share}")});
            assert_eq!(saved_target_issue(&status, &entry), Some("已挂载到此位置"));
            assert!(mount_args(&status, true, "nas", share, "").is_err());
            assert!(mount_args(&status, true, "other", share, "").is_ok());
            assert_eq!(manage_args(&row).unwrap()["source"], source);
        }
        assert!(!share_matches("//NAS/A%20B", "//nas/A B"));
        assert!(!share_matches("smb://nas/A%2520B", "//nas/A B"));
        assert!(!share_matches("smb://nas/A%XXB", "//nas/A B"));
    }

    #[test]
    fn external_disks_are_view_only_and_smb_conflicts_are_case_insensitive() {
        let mut row =
            json!({"protocol":"smb","source":"//NAS/Docs","target":"smb://NAS/Docs","owned":false});
        let status = json!({"mounts":[row]});
        assert!(manage_args(&row).is_none());
        assert!(mount_args(&status, true, "nas", "docs", "").is_err());
        row["owned"] = true.into();
        assert_eq!(
            manage_args(&row).unwrap(),
            json!({"protocol":"smb","source":"//NAS/Docs","target":"smb://NAS/Docs"})
        );
    }
}
