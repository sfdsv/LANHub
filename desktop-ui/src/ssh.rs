//! SSH hosts and this computer's OpenSSH status. Listing never enables a
//! transfer grant or attempts a login. Only LANHub-managed aliases are editable.
use super::*;
use crate::pagination::Page;

mod status;

const TOOLBAR: f32 = 39.;
const GAP: f32 = 12.;
const CARD_PAD: f32 = 7.;
const ACTION_GAP: f32 = 6.;
const DETAILS: &str = "ssh-本机 SSH 状态";

fn address(host: &Value) -> String {
    let Some(name) = host["host"].as_str().filter(|v| !v.is_empty()) else {
        return String::new();
    };
    let mut result = String::new();
    if let Some(user) = host["user"].as_str() {
        result.push_str(user);
        result.push('@');
    }
    if name.contains(':') {
        result.push_str(&format!("[{name}]"));
    } else {
        result.push_str(name);
    }
    if let Some(port) = host["port"].as_u64() {
        result.push_str(&format!(":{port}"));
    }
    result
}

fn matches_query(host: &Value, query: &str) -> bool {
    ["alias", "host"].into_iter().any(|key| {
        host[key]
            .as_str()
            .is_some_and(|value| value.to_lowercase().contains(query))
    })
}

fn save_params(
    alias: &str,
    host: &str,
    user: &str,
    port: &str,
    edit: bool,
) -> Result<Value, &'static str> {
    let (alias, host, user) = (alias.trim(), host.trim(), user.trim());
    if !(1..=64).contains(&alias.len())
        || alias.starts_with(['.', '-'])
        || !alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(
            "别名须为 1 至 64 个英文字母、数字、点、短横线或下划线，不能以点或短横线开头。",
        );
    }
    if host.is_empty() {
        return Err("请输入主机地址。");
    }
    if user.is_empty() {
        return Err("请输入远端用户名。");
    }
    let port = port
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or("端口号应为 1 至 65535。")?;
    Ok(json!({"alias":alias, "host":host, "user":user, "port":port, "edit":edit}))
}

/// Keep the endpoint the person approved, including the original username
/// and port. The worker will reject a stale approval if the SSH config changed.
fn enrollment(host: &Value, platform: &str, shared: bool) -> Option<Value> {
    if host["managed"] != true || !matches!(platform, "windows" | "linux" | "macos") {
        return None;
    }
    Some(json!({
        "alias":host["alias"], "host":host["host"], "user":host["user"], "port":host["port"],
        "platform":platform, "confirm":true, "allowSharedAdmin":platform == "windows" && shared
    }))
}

const EDIT: &str = "ssh-编辑 SSH 主机";
const ADD: &str = "ssh-添加 SSH 主机";
const ENROLL: &str = "ssh-配置免密登录";
const SEARCH: &str = "search-ssh";

fn changed_host(host: &Value, field: impl Fn(&str) -> String) -> bool {
    [
        ("ssh-alias", "alias"),
        ("ssh-host", "host"),
        ("ssh-user", "user"),
    ]
    .iter()
    .any(|&(key, name)| field(key) != s(&host[name]))
        || field("ssh-port") != host["port"].as_u64().unwrap_or(22).to_string()
}

#[derive(Default)]
pub(super) struct SshState {
    hosts: Vec<Value>,
    query: String,
    matches: Vec<usize>,
    has_addresses: bool,
    anchor: usize,
    scroll: gpui::ScrollHandle,
    local: status::Local,
    server: Value,
    server_error: String,
    busy: String,
    message: String,
    failed: bool,
    login_alias: Option<String>,
    login_results: HashMap<String, Result<String, String>>,
    selected: Value,
    platform: &'static str,
    shared_admin: bool,
}

impl SshState {
    fn page(&self, height: f32) -> Page {
        // Use one stride for the filtered set so pages stay stable across
        // mixtures of simple aliases and two-line managed addresses.
        let header = if self.has_addresses { 51. } else { 35. };
        let stride = 2. + 2. * CARD_PAD + header + ACTION_GAP + 34. + GAP;
        Page::fit(
            self.matches.len(),
            self.anchor,
            height - TOOLBAR - STATUS_HEIGHT - GAP,
            stride,
        )
    }

    fn go(&mut self, offset: usize) {
        self.anchor = offset;
        self.scroll.set_offset(Default::default());
    }

    fn filter_hosts(&mut self) {
        self.matches.clear();
        self.has_addresses = false;
        for (i, host) in self.hosts.iter().enumerate() {
            if self.query.is_empty() || matches_query(host, &self.query) {
                self.matches.push(i);
                self.has_addresses |= host["host"].as_str().is_some_and(|s| !s.is_empty());
            }
        }
        self.go(self.anchor.min(self.matches.len().saturating_sub(1)));
    }

    fn search(&mut self, input: &str) {
        let query = input.trim().to_lowercase();
        if self.query != query {
            self.query = query;
            self.anchor = 0;
            self.filter_hosts();
        }
    }

    fn start(&mut self, label: impl Into<String>) {
        self.busy = label.into();
        self.message.clear();
        self.failed = false;
    }

    fn finish(&mut self, result: Result<String, String>) {
        self.busy.clear();
        self.failed = result.is_err();
        self.message = result.unwrap_or_else(|error| error);
    }

    fn reload(&mut self) {
        self.hosts.clear();
        self.matches.clear();
        self.login_alias = None;
        self.login_results.clear();
        self.start("正在读取 SSH 主机…");
    }

    fn page_busy(&self) -> bool {
        !self.busy.is_empty() && self.login_alias.is_none()
    }

    // Keep SSH operations serialized, but attach their feedback to the alias.
    // A search can change the row index while the request is in flight.
    fn start_login(&mut self, alias: String, op: &str) -> bool {
        if !self.busy.is_empty() || alias.is_empty() {
            return false;
        }
        self.start(match op {
            "sshCheck" => "正在测试免密登录和 SFTP…",
            "sshEnroll" => "正在配置免密，请核对 SSH 窗口指纹并按提示操作…",
            _ => return false,
        });
        self.login_results.remove(&alias);
        self.login_alias = Some(alias);
        true
    }

    fn finish_login(&mut self, result: Result<String, String>) {
        if let Some(alias) = self.login_alias.take() {
            self.busy.clear();
            self.login_results.insert(alias, result);
        }
    }

    fn login_status(&self, alias: &str) -> Option<Result<&str, &str>> {
        if self.login_alias.as_deref() == Some(alias) {
            return Some(Ok(&self.busy));
        }
        self.login_results
            .get(alias)
            .map(|result| result.as_deref().map_err(String::as_str))
    }

    fn choose_platform(&mut self, platform: &'static str) {
        self.platform = platform;
        self.shared_admin = false;
    }
}

impl Hub {
    pub(super) fn open_terminal(
        &mut self,
        client: terminal::Client,
        device: &Value,
        cx: &mut Context<Self>,
    ) {
        let host = s(&device["host"]);
        let user = s(&device["user"]);
        let port = device["port"].as_u64().unwrap_or_default();
        let (tx, rx) = async_channel::bounded(1);
        // Some launchers stay attached to the interactive process. Reap it on
        // its own thread instead of tying up a GPUI executor until logout.
        let start = std::thread::Builder::new()
            .name("lanhub-terminal".into())
            .spawn(move || {
                if let Err(e) = terminal::launch(client, &host, &user, port) {
                    let _ = tx.send_blocking(e);
                }
            });
        if let Err(e) = start {
            self.note = format!("无法创建终端任务 · {e}");
            return;
        }
        cx.spawn(async move |this, cx| {
            if let Ok(error) = rx.recv().await {
                let _ = this.update(cx, |h, cx| {
                    h.note = error;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn reset_ssh_search(&mut self, cx: &mut Context<Self>) {
        self.ssh.search("");
        self.set(SEARCH, "", cx);
        cx.observe(&self.fields[SEARCH], |hub, field, cx| {
            if hub.fields.get(SEARCH) == Some(&field) {
                hub.ssh.search(&field.read(cx).value());
                cx.notify();
            }
        })
        .detach();
    }

    pub(super) fn enter_ssh(&mut self, cx: &mut Context<Self>) {
        if !self.fields.contains_key(SEARCH) {
            self.reset_ssh_search(cx);
        }
        if !self.ssh.busy.is_empty() {
            return;
        }
        self.ssh.server = Value::Null;
        self.ssh.local = Default::default();
        self.ssh.server_error.clear();
        self.ssh.start("正在读取本机 SSH 状态…");
        self.call("sshServerStatus", json!({}), cx, |hub, reply, cx| {
            match reply {
                Ok(server) => hub.ssh.server = server,
                Err(error) => hub.ssh.server_error = error,
            }
            hub.detect_ssh_client(cx);
        });
    }

    fn reload_hosts(&mut self, message: &str, cx: &mut Context<Self>) {
        let message = message.to_owned();
        self.ssh.reload();
        self.call("sshList", json!({}), cx, move |hub, reply, _| {
            let outcome = match reply {
                Ok(Value::Array(rows)) => {
                    hub.ssh.hosts = rows;
                    hub.ssh.filter_hosts();
                    Ok(message)
                }
                Ok(_) => Err("读取 SSH 列表失败。".into()),
                Err(error) => Err(error),
            };
            hub.ssh.finish(outcome);
        });
    }

    fn edit_host(&mut self, host: Option<&Value>, cx: &mut Context<Self>) {
        if !self.ssh.busy.is_empty() || host.is_some_and(|row| row["managed"] != true) {
            return;
        }
        self.begin(if host.is_some() { EDIT } else { ADD }, cx);
        let entry = host.cloned().unwrap_or_default();
        self.set("ssh-alias", s(&entry["alias"]), cx);
        self.set("ssh-host", s(&entry["host"]), cx);
        self.set("ssh-user", s(&entry["user"]), cx);
        self.set(
            "ssh-port",
            entry["port"].as_u64().unwrap_or(22).to_string(),
            cx,
        );
        self.ssh.selected = entry;
    }

    pub(super) fn ssh_dialog_navigation(
        &mut self,
        direction: gpui::NavigationDirection,
        cx: &mut Context<Self>,
    ) {
        if direction != gpui::NavigationDirection::Back || !self.ssh.busy.is_empty() {
            return;
        }
        match self.modal {
            ENROLL => {
                self.ssh.choose_platform("");
                self.close(cx);
            }
            ADD | EDIT if changed_host(&self.ssh.selected, |key| self.get(key, cx)) => {
                self.confirm_leave(cx)
            }
            ADD | EDIT | DETAILS => self.close(cx),
            _ => (),
        }
    }

    fn save_host(&mut self, cx: &mut Context<Self>) {
        if !self.ssh.busy.is_empty() || !matches!(self.modal, EDIT | ADD) {
            return;
        }
        let edit = self.modal == EDIT;
        let alias = if edit {
            s(&self.ssh.selected["alias"])
        } else {
            self.get("ssh-alias", cx)
        };
        let args = save_params(
            &alias,
            &self.get("ssh-host", cx),
            &self.get("ssh-user", cx),
            &self.get("ssh-port", cx),
            edit,
        );
        let args = match args {
            Ok(args) => args,
            Err(error) => {
                self.note = error.into();
                return;
            }
        };
        self.ssh.start("正在保存 SSH 主机…");
        let epoch = self.epoch;
        self.call("sshSave", args, cx, move |hub, reply, cx| match reply {
            Ok(_) => {
                if hub.epoch == epoch {
                    hub.close(cx);
                }
                hub.reset_ssh_search(cx);
                hub.reload_hosts("已保存 SSH 主机", cx);
            }
            Err(error) => {
                if hub.epoch == epoch {
                    hub.note = error.clone();
                }
                hub.ssh.finish(Err(error));
            }
        });
    }

    fn delete_host(&mut self, alias: String, cx: &mut Context<Self>) {
        if !self.ssh.busy.is_empty() {
            return;
        }
        self.confirm("删除 SSH 主机？",
            format!("从本机 SSH 配置中移除「{alias}」。引用此别名的连接可能失效。此操作不会撤销对方已授权的公钥。"),
            cx,move |hub,cx| {
                if !hub.ssh.busy.is_empty(){return;}
                hub.ssh.start(format!("正在移除 {alias}…"));
                hub.call("sshRemove",json!({"alias":alias}),cx,move |hub,reply,cx| {
                    match reply {
                        Ok(_) => hub.reload_hosts(&format!("已移除 {alias}"),cx),
                        Err(error)=>hub.ssh.finish(Err(error)),
                    }
                });
            });
    }

    fn install_openssh(&mut self, cx: &mut Context<Self>) {
        if !self.ssh.busy.is_empty()
            || self.ssh.server["windows"] != true
            || self.ssh.server["running"] == true
        {
            return;
        }
        if self.modal == DETAILS {
            self.close(cx);
        }
        self.confirm("以管理员权限启用本机 OpenSSH 服务？",
            "这会允许有权限的账号通过 SSH 和 SFTP 访问本机。服务将设为自动启动，默认端口为 22。仅连接其他电脑时无需安装。\n\n新增防火墙规则只放行专用或域网络的本地子网，已有配置和规则保留。确认后请在 Windows 用户账户控制（UAC）窗口核对并批准本次操作。",
            cx, |hub,cx| {
                if !hub.ssh.busy.is_empty() || hub.ssh.server["windows"] != true || hub.ssh.server["running"] == true {return;}
                if hub.modal.starts_with("setup-") {
                    hub.close(cx);
                }
                hub.ssh.start("正在启用本机 OpenSSH 服务，请确认 UAC。安装可能需要几分钟。");
                hub.call("sshServerInstall",json!({"confirm":true}),cx, |hub,reply,cx| {
                    match reply {
                        Ok(status)=>{hub.ssh.server=status;hub.ssh.finish(Ok("已确认本机 OpenSSH 服务正在运行。".into()));}
                        Err(error)=>{
                            // An interrupted setup may have installed a component before
                            // failing. Check status again without ever repeating elevation.
                            hub.ssh.start("正在重新核对本机 SSH 服务状态…");
                            hub.call("sshServerStatus",json!({}),cx, move |hub,result,_|{
                                match result {
                                    Ok(status) => hub.ssh.server=status,
                                    Err(reason) => {
                                        hub.ssh.server=Value::Null;
                                        hub.ssh.server_error=reason;
                                    }
                                }
                                hub.ssh.finish(Err(error));
                            })
                        }
                    }
                });
            });
    }

    fn ssh_login(&mut self, op: &'static str, args: Value, cx: &mut Context<Self>) {
        if !self.ssh.start_login(s(&args["alias"]), op) {
            return;
        }
        self.call(op, args, cx, |hub, reply, _| {
            hub.ssh.finish_login(reply.map(|value| s(&value)));
        });
    }

    pub(super) fn server_card(&self, cx: &mut Context<Self>) -> Div {
        let server = &self.ssh.server;
        if !self.ssh.server_error.is_empty() {
            return surface().child(text(
                format!("读取本机 SSH 状态失败 · {}", self.ssh.server_error),
                14.,
                0xb84233,
            ));
        }
        if server.is_null() {
            return surface().child(text("正在读取 SSH 状态…", 14., QUIET));
        }
        let windows = server["windows"] == true;
        let installed = server["installed"] == true;
        let mut card = surface().gap(px(6.)).child(
            row()
                .gap(px(10.))
                .child(icon("devices", 22., TEAL))
                .child(strong(format!("本机 · {}", s(&server["message"])), 15.).flex_1())
                .when(
                    windows && server["running"] != true && self.ssh.busy.is_empty(),
                    |r| {
                        r.child(button(
                            "ssh-install",
                            if installed {
                                "启用服务（管理员）"
                            } else {
                                "安装并启用（管理员）"
                            },
                            cx,
                            |hub, _, cx| hub.install_openssh(cx),
                        ))
                    },
                ),
        );
        if !windows {
            return card.child(text(
                "本机只检测客户端。请在对方开启 SSH 服务。",
                13.,
                QUIET,
            ));
        }
        if server["running"] != true {
            card = card.child(text(
                "对方通过 SSH 或 SFTP 访问本机时才需启用，须管理员确认。",
                13.,
                QUIET,
            ));
        }
        if installed {
            let port = server["port"].as_u64().unwrap_or(22);
            let startup = if server["automatic"] == true {
                "自动启动"
            } else {
                "未自动启动"
            };
            card = card.child(text(format!("端口 {port}   ·   {startup}"), 13., QUIET));
        }
        let fingerprint = s(&server["fingerprint"]);
        if !fingerprint.is_empty() {
            card = card.child(
                row()
                    .gap(px(8.))
                    .child(
                        text(format!("本机指纹  {fingerprint}"), 13., QUIET)
                            .flex_1()
                            .min_w_0(),
                    )
                    .child(button("copy-host-key", "复制", cx, move |hub, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(fingerprint.clone()));
                        hub.note = "已复制本机指纹".into();
                    })),
            );
        }
        card
    }

    fn ssh_row(&self, i: usize, host: &Value, cx: &mut Context<Self>) -> Div {
        let managed = host["managed"] == true;
        let alias = s(&host["alias"]);
        let detail = address(host);
        let label = if managed {
            "LANHub 托管"
        } else {
            "配置只读"
        };
        let ssh = json!({"host":host["alias"]});
        let details = column()
            .min_w_0()
            .flex_1()
            .child(
                row()
                    .gap(px(8.))
                    .child(strong(alias.clone(), 16.).min_w_0().truncate())
                    .child(text(label, 13., if managed { TEAL } else { QUIET }).flex_shrink_0()),
            )
            .when(!detail.is_empty(), |col| {
                col.child(text(detail, 13., QUIET).truncate())
            });
        let target = ssh.clone();
        let heading = action(("browse-host", i), cx, move |hub, _, cx| {
            hub.open_sftp(target.clone(), cx)
        })
        .flex_1()
        .min_w(px(240.))
        .p(px(4.))
        .child(icon("server", 22., TEAL))
        .child(details)
        .child(text("SFTP 浏览 ›", 13., TEAL).flex_shrink_0());
        let sftp = ssh.clone();
        let header = row()
            .flex_wrap()
            .gap(px(8.))
            .child(heading)
            .child(button(
                ("ssh-shell", i),
                "SSH 终端",
                cx,
                move |hub, _, cx| hub.open_terminal(terminal::Client::Ssh, &ssh, cx),
            ))
            .child(button(
                ("sftp-shell", i),
                "SFTP 终端",
                cx,
                move |hub, _, cx| hub.open_terminal(terminal::Client::Sftp, &sftp, cx),
            ));
        let mut card = surface().py(px(CARD_PAD)).gap(px(ACTION_GAP)).child(header);
        if !self.ssh.page_busy() {
            let mut actions = row().gap(px(6.)).flex_shrink_0();
            if managed {
                let edit = host.clone();
                let remove = alias.clone();
                actions = actions
                    .child(button(("edit-host", i), "编辑", cx, move |hub, _, cx| {
                        hub.edit_host(Some(&edit), cx)
                    }))
                    .child(button(
                        ("delete-host", i),
                        "删除",
                        cx,
                        move |hub, _, cx| hub.delete_host(remove.clone(), cx),
                    ));
            }
            let check = alias.clone();
            actions = actions.child(button(
                ("check-host", i),
                "测试免密",
                cx,
                move |hub, _, cx| {
                    hub.ssh_login("sshCheck", json!({"alias":check}), cx);
                },
            ));
            if managed {
                let selected = host.clone();
                actions = actions.child(button(
                    ("enroll", i),
                    "配置免密",
                    cx,
                    move |hub, _, cx| {
                        if !hub.ssh.busy.is_empty() {
                            return;
                        }
                        hub.ssh.selected = selected.clone();
                        hub.ssh.choose_platform("");
                        hub.begin(ENROLL, cx);
                    },
                ));
            }
            let status = self.ssh.login_status(&alias);
            actions = actions.child(button(
                ("import-host", i),
                "导入设备",
                cx,
                move |hub, _, cx| {
                    if hub.ssh.busy.is_empty() {
                        hub.edit_device(json!({"host":alias}), cx);
                    }
                },
            ));
            let mut line = row()
                .gap(px(10.))
                .child(actions.when(self.ssh.login_alias.is_some(), |r| r.opacity(0.45)));
            if let Some(status) = status {
                let (message, color) = match status {
                    Ok(info) => (info.to_owned(), TEAL),
                    Err(reason) => (format!("失败 · {reason}"), 0xb84233),
                };
                let full = format!("{} · {message}", s(&host["alias"]));
                line = line.child(
                    action(("ssh-result", i), cx, move |hub, _, _| {
                        hub.note = full.clone()
                    })
                    .flex_1()
                    .min_w_0()
                    .justify_start()
                    .child(text(message, 13., color).min_w_0().truncate())
                    .child(text("›", 13., color).flex_shrink_0()),
                );
            }
            card = card.child(line);
        }
        card
    }

    pub(super) fn ssh_page(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.ssh;
        let count = state.matches.len();
        let page = state.page(self.body_height);
        let pager = self.disk_pager(page, count, cx, |hub, offset| hub.ssh.go(offset));
        let toolbar = row()
            .gap(px(8.))
            .h(px(TOOLBAR))
            .flex_shrink_0()
            .child(div().min_w_0().flex_1().child(self.field(SEARCH, "", cx)))
            .when(!state.query.is_empty(), |r| {
                r.child(button("ssh-clear", "清空", cx, |hub, _, cx| {
                    hub.reset_ssh_search(cx)
                }))
            })
            .when(pager.is_none() && count > 0, |r| {
                r.child(text(format!("{count} 台"), 13., QUIET).flex_shrink_0())
            })
            .children(pager)
            .child(
                row()
                    .gap(px(8.))
                    .flex_shrink_0()
                    .when(!state.busy.is_empty(), |r| r.opacity(0.45))
                    .child(refresh_button(cx, |hub, _, cx| hub.enter_ssh(cx)))
                    .child(primary("ssh-add", "添加主机", cx, |hub, _, cx| {
                        hub.edit_host(None, cx)
                    })),
            );
        let mut list = column()
            .id("ssh-hosts")
            .track_scroll(&state.scroll)
            .flex_1()
            .min_h_0()
            .gap(px(GAP))
            .overflow_y_scroll();
        if count == 0 && !state.page_busy() && !state.failed {
            list = list.child(surface().child(text(
                if state.query.is_empty() {
                    "暂无主机，可添加或刷新 SSH 配置。"
                } else {
                    "没有匹配的主机。"
                },
                14.,
                QUIET,
            )));
        }
        for &i in &state.matches[page.start..page.end] {
            list = list.child(self.ssh_row(i, &state.hosts[i], cx));
        }
        column()
            .h(px(self.body_height))
            .gap(px(GAP))
            .child(toolbar)
            .child(list)
            .child(self.ssh_status_bar(cx))
    }

    pub(super) fn ssh_dialog(&self, cx: &mut Context<Self>) -> Div {
        if self.modal == DETAILS {
            return self.ssh_status_details(cx);
        }
        let state = &self.ssh;
        let mut form = column().gap(px(14.)).flex_shrink_0();
        let mut footer = row().justify_end().gap(px(8.));
        if self.modal == ENROLL {
            let host = &state.selected;
            let mut choices = row().gap(px(8.));
            for (os, label) in [
                ("linux", "Linux"),
                ("windows", "Windows"),
                ("macos", "macOS"),
            ] {
                let apply = move |hub: &mut Hub, _: &mut Window, _: &mut Context<Hub>| {
                    hub.ssh.choose_platform(os)
                };
                choices = choices.child(if state.platform == os {
                    primary(os, label, cx, apply)
                } else {
                    button(os, label, cx, apply)
                });
            }
            form=form
                .child(strong(format!("{}  ·  {}",s(&host["alias"]),address(host)),16.))
                .child(text("选择目标系统",13.,QUIET))
                .child(choices)
                .child(text("免密登录沿用该账号权限。已能免密时不新增密钥。",14.,INK))
                .child(text("首次安装公钥时，先与对方核对 SHA256 指纹，再在 SSH 窗口输入密码。指纹变化请停止并核实。",14.,INK))
                .child(text("无口令私钥仅保存在本机 ~/.ssh。密码登录设置不变。",13.,QUIET));
            if state.platform == "windows" {
                form = form.child(
                    row()
                        .gap(px(12.))
                        .child(info(
                            "若目标是管理员，允许写入共享管理员公钥文件",
                            "该密钥可能用于登录其他管理员账号。建议使用普通账号。",
                        ))
                        .child(switch(
                            "shared-admin",
                            state.shared_admin,
                            cx,
                            |hub, _, _| {
                                hub.ssh.shared_admin = !hub.ssh.shared_admin;
                            },
                        )),
                );
            }
            if state.platform.is_empty() {
                footer = footer.child(text("确认配置", 14., QUIET).px(px(12.)));
            } else {
                footer = footer.child(primary(
                    "ssh-enroll-ok",
                    "确认配置",
                    cx,
                    |hub, _, cx| {
                        if hub.modal != ENROLL || !hub.ssh.busy.is_empty() {
                            return;
                        }
                        if let Some(args) =
                            enrollment(&hub.ssh.selected, hub.ssh.platform, hub.ssh.shared_admin)
                        {
                            hub.close(cx);
                            hub.ssh_login("sshEnroll", args, cx);
                        }
                    },
                ));
            }
        } else {
            form = form
                .child(if self.modal == EDIT {
                    info("SSH 别名 · 不可修改", s(&state.selected["alias"]))
                } else {
                    self.field("ssh-alias", "SSH 别名", cx)
                })
                .child(self.field("ssh-host", "主机地址", cx))
                .child(
                    row()
                        .gap(px(12.))
                        .child(div().min_w_0().flex_1().child(self.field(
                            "ssh-user",
                            "远端用户名",
                            cx,
                        )))
                        .child(div().w(px(126.)).child(self.field("ssh-port", "端口", cx))),
                )
                .child(text(
                    "写入本机 SSH 配置，其他 SSH 客户端也可用。文件发送需另行授权。",
                    13.,
                    QUIET,
                ));
            if state.busy.is_empty() {
                footer = footer.child(primary("ssh-save", "保存", cx, |hub, _, cx| {
                    hub.save_host(cx)
                }));
            } else {
                footer = footer.child(text(state.busy.clone(), 13., TEAL));
            }
        }
        form.child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_cover_rows_and_keep_the_anchor_on_resize_and_refresh() {
        for managed in [true, false] {
            let mut state = SshState::default();
            for i in 0..35 {
                let mut host = json!({"alias":format!("lab-{i}")});
                if managed && i == 17 {
                    host["host"] = json!("192.0.2.17");
                }
                state.hosts.push(host);
            }
            state.filter_hosts();
            for height in [360., 560., 900., 1600.] {
                state.go(0);
                let mut seen = Vec::new();
                loop {
                    let page = state.page(height);
                    let stride = if managed { 119. } else { 103. };
                    assert!(TOOLBAR + STATUS_HEIGHT + GAP + page.size as f32 * stride <= height);
                    seen.extend_from_slice(&state.matches[page.start..page.end]);
                    if page.next() == page.start {
                        break;
                    }
                    state.go(page.next());
                    let resized = state.page(height + 205.);
                    assert!((resized.start..resized.end).contains(&state.anchor));
                }
                assert_eq!(seen, (0..35).collect::<Vec<_>>());
            }
            let anchor = state.anchor;
            state.filter_hosts();
            assert_eq!(state.anchor, anchor);
            state.hosts.truncate(3);
            state.filter_hosts();
            assert_eq!(state.anchor, 2);
        }
    }

    #[test]
    fn search_before_paging_keeps_original_host_identity() {
        let mut state = SshState {
            hosts: (0..35)
                .map(|i| json!({"alias":format!("lab-{i}")}))
                .collect(),
            ..Default::default()
        };
        state.hosts[23]["host"] = json!("192.0.2.1");
        state.filter_hosts();
        state.go(12);
        state.search(" LAB-2 ");
        assert_eq!(state.anchor, 0);
        assert_eq!(&state.matches[..3], &[2, 20, 21]);
        state.go(state.page(360.).next());
        assert!(state.start_login("lab-23".into(), "sshCheck"));
        state.search("192.0.2.1");
        state.finish_login(Ok("ok".into()));
        assert_eq!(state.matches, [23]);
        assert_eq!(state.login_status("lab-23"), Some(Ok("ok")));
        state.search("not-found");
        assert_eq!(state.page(360.).end, 0);
        state.search("");
        assert_eq!((state.anchor, state.matches.len()), (0, 35));
    }

    #[test]
    fn login_feedback_follows_the_alias_during_search() {
        let mut state = SshState {
            hosts: vec![json!({"alias":"nas"}), json!({"alias":"lab"})],
            ..Default::default()
        };
        state.finish(Err("旧消息".into()));
        assert!(state.start_login("lab".into(), "sshCheck"));
        assert!(!state.page_busy());
        assert!(!state.failed && state.message.is_empty());
        assert!(!state.start_login("nas".into(), "sshEnroll"));
        assert_eq!(state.login_status("nas"), None);
        let first_match = state.hosts.iter().find(|h| matches_query(h, "la")).unwrap();
        let alias = s(&first_match["alias"]);
        assert_eq!(
            state.login_status(&alias),
            Some(Ok("正在测试免密登录和 SFTP…"))
        );
        state.finish_login(Ok("验证通过".into()));
        assert!(state.busy.is_empty() && state.message.is_empty());
        assert_eq!(state.login_status("lab"), Some(Ok("验证通过")));
        assert_eq!(state.login_status("nas"), None);
    }

    #[test]
    fn enrollment_retry_replaces_only_its_own_result_until_refresh() {
        let mut state = SshState::default();
        assert!(state.start_login("lab".into(), "sshCheck"));
        state.finish_login(Ok("通过".into()));
        assert!(state.start_login("nas".into(), "sshEnroll"));
        assert!(
            state
                .login_status("nas")
                .unwrap()
                .unwrap()
                .contains("配置免密")
        );
        state.finish_login(Err("指纹不匹配".into()));
        assert_eq!(state.login_status("nas"), Some(Err("指纹不匹配")));
        assert!(!state.failed && state.message.is_empty());
        assert!(state.start_login("nas".into(), "sshEnroll"));
        assert!(matches!(state.login_status("nas"), Some(Ok(_))));
        state.finish_login(Ok("配置成功".into()));
        assert_eq!(state.login_status("nas"), Some(Ok("配置成功")));
        assert_eq!(state.login_status("lab"), Some(Ok("通过")));
        state.reload();
        assert!(state.page_busy());
        assert_eq!(state.login_status("nas"), None);
        assert_eq!(state.login_status("lab"), None);
        assert!(!state.start_login("nas".into(), "sshCheck"));
    }

    #[test]
    fn back_protects_only_edited_ssh_fields() {
        let empty = |key: &str| {
            if key == "ssh-port" {
                "22".into()
            } else {
                String::new()
            }
        };
        assert!(!changed_host(&Value::Null, empty));
        let host = json!({"alias":"lab","host":"host.test","user":"dev","port":2222});
        let values = |key: &str| match key {
            "ssh-alias" => "lab".to_string(),
            "ssh-host" => "host.test".to_string(),
            "ssh-user" => "dev".to_string(),
            "ssh-port" => "2222".to_string(),
            _ => unreachable!(),
        };
        assert!(!changed_host(&host, values));
        for edited in ["ssh-alias", "ssh-host", "ssh-user", "ssh-port"] {
            assert!(changed_host(&host, |key| if key == edited {
                String::new()
            } else {
                values(key)
            }));
        }
    }

    #[test]
    fn manual_aliases_only_allow_filter_and_import() {
        let manual = json!({"alias":"Legacy","managed":false});
        assert!(matches_query(&manual, "gac"));
        assert_eq!(address(&manual), "");
        assert!(enrollment(&manual, "linux", false).is_none());
        let host = json!({"alias":"studio","host":"2001:db8::1","port":2222,"user":"tester","managed":true});
        assert!(matches_query(&host, "db8"));
        assert_eq!(address(&host), "tester@[2001:db8::1]:2222");
    }

    #[test]
    fn enrollment_pins_displayed_host_and_resets_admin_consent() {
        let host = json!({"alias":"nas","host":"nas.example","user":"a","port":22,"managed":true});
        let mut state = SshState::default();
        assert!(enrollment(&host, state.platform, false).is_none());
        state.choose_platform("windows");
        assert!(!state.shared_admin);
        state.shared_admin = true;
        assert_eq!(
            enrollment(&host, state.platform, state.shared_admin).unwrap(),
            json!({"alias":"nas","host":"nas.example","user":"a","port":22,
            "platform":"windows","confirm":true,"allowSharedAdmin":true})
        );
        state.choose_platform("linux");
        assert!(!state.shared_admin);
        assert_eq!(
            enrollment(&host, "linux", true).unwrap()["allowSharedAdmin"],
            false
        );
    }

    #[test]
    fn validate_required_ssh_fields_before_saving() {
        for params in [
            ("-x", "host", "me", "22"),
            ("x", " ", "me", "22"),
            ("x", "host", "", "22"),
            ("x", "host", "me", "0"),
            ("x", "host", "me", "65536"),
        ] {
            assert!(save_params(params.0, params.1, params.2, params.3, false).is_err());
        }
        assert_eq!(
            save_params("x", " host ", "me", "22", true).unwrap(),
            json!({"alias":"x","host":"host","user":"me","port":22,"edit":true})
        );
    }
}
