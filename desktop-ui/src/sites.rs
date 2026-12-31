//! Site records contain connection settings only. Passwords go from a masked
//! field to the active browser without entering the store or the tray protocol.
use super::*;
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Site {
    pub name: String,
    pub protocol: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub folder: String,
}

const MAX_BYTES: usize = 1024 * 1024;
const ADD: &str = "site-添加站点";
const EDIT: &str = "site-编辑站点";
const LOGIN: &str = "site-登录站点";
const PASSWORD: &str = "site-password";

#[derive(Default)]
pub struct Sites {
    pub items: Vec<Site>,
    pub busy: bool,
    pub error: String,
    original: Option<Site>,
    protocol: String,
    anonymous: bool,
    aliases: Option<Vec<String>>,
}

impl Site {
    fn fields(self) -> [(&'static str, String); 5] {
        // The on-disk format stores the resolved name. Keep a matching
        // default automatic when the host or account is edited later.
        let name = if self.name == default_name(&self.protocol, &self.host, &self.user) {
            String::new()
        } else {
            self.name
        };
        let port = if self.port == 0 {
            String::new()
        } else {
            self.port.to_string()
        };
        [
            ("site-name", name),
            ("site-host", self.host),
            ("site-port", port),
            ("site-user", self.user),
            ("site-folder", self.folder),
        ]
    }
}

impl Sites {
    fn initial(&self) -> Site {
        self.original.clone().unwrap_or_else(|| Site {
            protocol: "sftp".into(),
            folder: "~".into(),
            ..Default::default()
        })
    }

    fn changed(&self, modal: &str, get: impl Fn(&str) -> String) -> bool {
        if !get(PASSWORD).is_empty() {
            return true;
        }
        if modal == LOGIN {
            return false;
        }
        let initial = self.initial();
        self.protocol != initial.protocol
            || (self.protocol != "sftp" && self.anonymous != initial.user.is_empty())
            || initial
                .fields()
                .into_iter()
                .any(|(key, value)| get(key) != value)
    }
}

fn ftp_host(host: &str) -> bool {
    host.parse::<std::net::Ipv6Addr>().is_ok()
        || (host.len() <= 254
            && host
                .strip_suffix('.')
                .unwrap_or(host)
                .split('.')
                .all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                }))
}

fn validate(site: &Site) -> Result<()> {
    ensure!(
        matches!(site.protocol.as_str(), "sftp" | "ftps" | "ftp"),
        "请选择传输协议"
    );
    ensure!(
        !site.name.trim().is_empty() && site.name.chars().count() <= 96,
        "站点名称应为 1 到 96 个字符"
    );
    ensure!(
        [&site.name, &site.user, &site.host, &site.folder]
            .iter()
            .all(|s| !s.chars().any(char::is_control)),
        "配置中不能包含控制字符"
    );
    ensure!(
        !site.host.is_empty() && site.host.len() <= 255,
        "请输入主机地址"
    );
    ensure!(
        site.folder.len() <= 4096 && !site.folder.split(['/', '\\']).any(|v| v == ".."),
        "请填写有效目录，不支持上级路径符号"
    );
    if site.protocol == "sftp" {
        ensure!(site.user.len() <= 128, "SSH 用户名过长");
        crate::sftp::validate_target(&json!({"host":site.host,"user":site.user,"port":site.port}))?;
    } else {
        ensure!(
            ftp_host(&site.host),
            "请填写 FTP 主机名或 IP，请勿包含协议、账号和路径"
        );
        ensure!(site.port != 0, "请输入 1 到 65535 的端口号");
        ensure!(
            site.user.len() <= 512 && !site.user.contains(':'),
            "FTP 用户名格式无效"
        );
        ensure!(!site.folder.contains('\\'), "FTP 目录请使用正斜杠 /");
    }
    Ok(())
}

fn validate_all(items: &[Site]) -> Result<()> {
    ensure!(items.len() <= 512, "最多可保存 512 个站点");
    let mut names = HashSet::new();
    for item in items {
        validate(item)?;
        ensure!(
            names.insert(item.name.trim().to_lowercase()),
            "站点名称重复，请更换名称"
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn profile() -> Result<PathBuf> {
    let path = PathBuf::from(std::env::var_os("LANHUB_HOME").context("请从 LANHub 打开站点管理")?);
    ensure!(path.is_absolute() && path.is_dir(), "站点目录无效");
    Ok(path)
}

#[cfg(not(target_os = "macos"))]
fn profile() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(exe
        .parent()
        .and_then(Path::parent)
        .context("无法定位站点目录")?
        .to_path_buf())
}

fn read_sites(root: &Path) -> Result<Vec<Site>> {
    let path = root.join("sites.json");
    let metadata = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("无法读取站点配置"),
    };
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_BYTES as u64,
        "站点配置文件异常，已停止写入"
    );
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        ensure!(
            metadata.file_attributes() & 0x400 == 0,
            "不支持链接的站点配置"
        );
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "站点配置文件过大");
    let items: Vec<Site> = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("sites.json 格式异常，已停止写入，请检查文件"))?;
    validate_all(&items)?;
    Ok(items)
}

fn file_options() -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts
}

fn persist(root: &Path, expected: &[Site], items: &[Site]) -> Result<()> {
    validate_all(items)?;
    let body = serde_json::to_vec_pretty(items)?;
    ensure!(body.len() <= MAX_BYTES, "站点配置过大，请减少站点数量");
    let lock = file_options()
        .read(true)
        .create(true)
        .truncate(false)
        .open(root.join("sites.lock"))?;
    lock.try_lock()
        .context("其他窗口正在保存站点，请稍后重试")?;
    // An unrelated child between fork and exec may briefly inherit the
    // locked file description. Release it explicitly even on stale edits.
    let result = persist_locked(root, expected, &body);
    let _ = lock.unlock();
    result
}

fn persist_locked(root: &Path, expected: &[Site], body: &[u8]) -> Result<()> {
    ensure!(read_sites(root)? == expected, "站点列表已变更，请重新加载");
    let mut random = [0; 16];
    getrandom::getrandom(&mut random).map_err(|_| anyhow::anyhow!("无法创建临时文件名"))?;
    let tmp = root.join(format!(".sites-{:032x}.tmp", u128::from_ne_bytes(random)));
    let mut out = file_options().create_new(true).open(&tmp)?;
    let write = out.write_all(body).and_then(|_| out.sync_all());
    drop(out);
    let saved = write.and_then(|_| fs::rename(&tmp, root.join("sites.json")));
    if saved.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    saved.context("站点保存失败，请检查目录权限和可用空间")
}

fn normalized_host(host: &str) -> &str {
    let host = host.trim();
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .filter(|s| s.parse::<std::net::Ipv6Addr>().is_ok())
        .unwrap_or(host)
}

fn default_name(protocol: &str, host: &str, user: &str) -> String {
    match (protocol, user) {
        ("sftp", "") => host.to_owned(),
        (_, "") => format!("{host} (anonymous)"),
        _ => format!("{host} ({user})"),
    }
}

fn make_site(
    name: String,
    protocol: &str,
    host: String,
    port: String,
    user: String,
    folder: String,
) -> Result<Site> {
    let host = normalized_host(&host);
    let user = user.trim();
    let ssh = protocol == "sftp";
    let folder = folder.trim();
    let port = if port.trim().is_empty() {
        if ssh { 0 } else { 21 }
    } else {
        port.trim()
            .parse::<u16>()
            .ok()
            .filter(|p| *p > 0)
            .context("端口号应为 1 到 65535")?
    };
    let site = Site {
        name: if name.trim().is_empty() {
            default_name(protocol, host, user)
        } else {
            name.trim().to_owned()
        },
        protocol: protocol.into(),
        host: host.to_owned(),
        port,
        user: user.to_owned(),
        folder: if !folder.is_empty() {
            folder
        } else if ssh {
            "~"
        } else {
            "/"
        }
        .to_owned(),
    };
    validate(&site)?;
    Ok(site)
}

impl Hub {
    pub(super) fn site_dialog_navigation(
        &mut self,
        direction: gpui::NavigationDirection,
        cx: &mut Context<Self>,
    ) {
        if direction != gpui::NavigationDirection::Back {
            return;
        }
        if self.sites.busy {
            self.note = "正在处理站点…".into();
        } else if self.sites.aliases.take().is_none() {
            if self.sites.changed(self.modal, |key| self.get(key, cx)) {
                self.confirm_leave(cx);
            } else {
                self.close(cx);
            }
        }
        cx.notify();
    }

    pub(super) fn load_sites(&mut self, cx: &mut Context<Self>) {
        if self.sites.busy {
            return;
        }
        self.sites.busy = true;
        self.sites.error.clear();
        self.check_file_tools(cx);
        let load = cx.background_spawn(async { read_sites(&profile()?) });
        cx.spawn(async move |this, cx| {
            let result = load.await;
            let _ = this.update(cx, |h, cx| {
                h.sites.busy = false;
                match result {
                    Ok(items) => h.sites.items = items,
                    Err(e) => {
                        h.sites.items.clear();
                        h.sites.error = e.to_string();
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn update_sites(
        &mut self,
        items: Vec<Site>,
        connect: Option<(Site, String)>,
        cx: &mut Context<Self>,
    ) {
        if self.sites.busy {
            return;
        }
        if let Err(e) = validate_all(&items) {
            self.note = e.to_string();
            return;
        }
        self.sites.busy = true;
        let old = self.sites.items.clone();
        let epoch = self.epoch;
        let save = cx.background_spawn(async move {
            persist(&profile()?, &old, &items)?;
            Ok::<_, anyhow::Error>(items)
        });
        cx.spawn(async move |this, cx| {
            let result = save.await;
            let _ = this.update(cx, move |h, cx| {
                h.sites.busy = false;
                match result {
                    Ok(items) => {
                        h.sites.items = items;
                        h.sites.error.clear();
                        if h.epoch == epoch && matches!(h.modal, ADD | EDIT) {
                            h.close(cx);
                            if let Some((site, password)) = connect {
                                h.start_browser(site, password, cx);
                            }
                        }
                    }
                    Err(e) => h.note = e.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn site_password(&mut self, cx: &mut Context<Self>) {
        let input = cx.new(input::TextInput::password);
        self.fields.insert(PASSWORD, input);
    }

    pub(super) fn edit_site(&mut self, site: Option<Site>, cx: &mut Context<Self>) {
        if self.sites.busy || !self.sites.error.is_empty() {
            self.note = if self.sites.busy {
                "正在处理站点…".into()
            } else {
                self.sites.error.clone()
            };
            return;
        }
        self.begin(if site.is_some() { EDIT } else { ADD }, cx);
        self.sites.original = site;
        let entry = self.sites.initial();
        self.sites.aliases = None;
        self.sites.protocol = entry.protocol.clone();
        self.sites.anonymous = entry.user.is_empty();
        for (key, value) in entry.fields() {
            self.set(key, value, cx);
        }
        self.site_password(cx);
    }

    pub(super) fn forget_site(&mut self, site: Site, cx: &mut Context<Self>) {
        if self.sites.busy {
            return;
        }
        self.confirm(
            "移除站点？",
            format!("从本机移除「{}」，保留远端文件和 SSH 配置。", site.name),
            cx,
            move |h, cx| {
                let mut items = h.sites.items.clone();
                items.retain(|s| s != &site);
                h.update_sites(items, None, cx);
            },
        );
    }

    pub(super) fn connect_site(&mut self, site: Site, cx: &mut Context<Self>) {
        if let Err(e) = validate(&site) {
            self.note = e.to_string();
            return;
        }
        if site.protocol == "sftp" || site.user.is_empty() {
            self.start_browser(site, String::new(), cx);
        } else {
            self.begin(LOGIN, cx);
            self.sites.aliases = None;
            self.sites.protocol = site.protocol.clone();
            self.sites.original = Some(site);
            self.sites.anonymous = false;
            self.site_password(cx);
        }
    }

    fn site_user(&self, cx: &App) -> String {
        if self.sites.protocol == "sftp" || !self.sites.anonymous {
            self.get("site-user", cx)
        } else {
            String::new()
        }
    }

    fn site_name_label(&self, cx: &App) -> String {
        if !self.get("site-name", cx).trim().is_empty() {
            return "名称".into();
        }
        let host = self.get("site-host", cx);
        let host = normalized_host(&host);
        let user = self.site_user(cx);
        let user = user.trim();
        let protocol = &self.sites.protocol;
        if host.is_empty() || (protocol != "sftp" && !self.sites.anonymous && user.is_empty()) {
            return "名称（留空自动生成）".into();
        }
        let name = default_name(protocol, host, user);
        format!("名称  ·  默认 {name}")
    }

    fn submit_site(&mut self, connect: bool, cx: &mut Context<Self>) -> Result<()> {
        ensure!(!self.sites.busy, "正在保存，请稍候");
        let p = &self.sites.protocol;
        let ssh = p == "sftp";
        let registered = !ssh && !self.sites.anonymous;
        let password = if connect && registered {
            let value = self.get(PASSWORD, cx);
            ensure!(!value.is_empty(), "请输入登录密码");
            ensure!(
                value.len() <= 2048 && !value.chars().any(char::is_control),
                "密码过长或含有控制字符"
            );
            value
        } else {
            String::new()
        };
        if self.modal == LOGIN {
            let site = self.sites.original.clone().context("请选择站点")?;
            self.close(cx);
            self.start_browser(site, password, cx);
            return Ok(());
        }
        let user = self.site_user(cx);
        ensure!(!registered || !user.trim().is_empty(), "请输入登录用户名");
        let site = make_site(
            self.get("site-name", cx),
            p,
            self.get("site-host", cx),
            self.get("site-port", cx),
            user,
            self.get("site-folder", cx),
        )?;
        let mut items = self.sites.items.clone();
        if let Some(previous) = self.sites.original.as_ref() {
            let item = items
                .iter_mut()
                .find(|s| *s == previous)
                .context("站点已变更，请重新打开")?;
            *item = site.clone();
        } else {
            items.push(site.clone());
        }
        self.update_sites(items, connect.then_some((site, password)), cx);
        Ok(())
    }

    fn change_protocol(&mut self, next: &str, cx: &mut Context<Self>) {
        let ssh = next == "sftp";
        if self.sites.protocol == next {
            return;
        }
        if ssh != (self.sites.protocol == "sftp") {
            let folder = self.get("site-folder", cx);
            if matches!(folder.as_str(), "" | "~" | "/") {
                self.set("site-folder", if ssh { "~" } else { "/" }, cx);
            }
            self.set("site-port", if ssh { "" } else { "21" }, cx);
            self.set("site-user", "", cx);
            self.sites.anonymous = true;
        }
        // Do not carry a previously entered FTPS password into plain FTP.
        self.site_password(cx);
        self.sites.aliases = None;
        self.sites.protocol = next.to_owned();
    }

    fn site_aliases(&mut self, cx: &mut Context<Self>) {
        if self.sites.aliases.take().is_some() {
            return;
        }
        let epoch = self.epoch;
        self.call("aliases", json!({}), cx, move |h, result, _| {
            if h.epoch != epoch || h.sites.protocol != "sftp" {
                return;
            }
            match result {
                Ok(rows) => {
                    let names: Vec<_> = rows
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s.as_str().map(str::to_owned))
                        .collect();
                    if names.is_empty() {
                        h.note = "暂无 SSH 别名，请输入主机地址。".into();
                    } else {
                        h.sites.aliases = Some(names);
                    }
                }
                Err(e) => h.note = e,
            }
        });
    }

    pub(super) fn site_dialog(&self, cx: &mut Context<Self>) -> Div {
        if self.sites.busy {
            return column().child(text("保存中…", 14., TEAL));
        }
        let login = self.modal == LOGIN;
        let ssh = self.sites.protocol == "sftp";
        let mut form = column().gap(px(11.));
        if login {
            if let Some(site) = self.sites.original.as_ref() {
                form = form.child(strong(site.name.clone(), 16.)).child(text(
                    format!(
                        "{}   ·   {}:{}   ·   {}",
                        site.protocol.to_uppercase(),
                        site.host,
                        site.port,
                        site.user
                    ),
                    14.,
                    INK,
                ));
            }
        } else {
            let mut tabs = row().gap(px(8.));
            for (key, label) in [("sftp", "SFTP"), ("ftps", "FTPS"), ("ftp", "FTP")] {
                let select = move |h: &mut Hub, _: &mut Window, cx: &mut Context<Hub>| {
                    h.change_protocol(key, cx)
                };
                tabs = tabs.child(if key == self.sites.protocol {
                    primary(key, label, cx, select)
                } else {
                    button(key, label, cx, select)
                });
            }
            form = form
                .child(tabs)
                .child(
                    column()
                        .gap(px(4.))
                        .child(text(self.site_name_label(cx), 13., QUIET).truncate())
                        .child(self.field("site-name", "", cx)),
                )
                .child(
                    row()
                        .items_end()
                        .gap(px(9.))
                        .child(div().min_w_0().flex_1().child(self.field(
                            "site-host",
                            if ssh {
                                "主机或 SSH 别名"
                            } else {
                                "主机地址"
                            },
                            cx,
                        )))
                        .when(ssh, |r| {
                            r.child(button(
                                "site-aliases",
                                if self.sites.aliases.is_some() {
                                    "收起"
                                } else {
                                    "选别名"
                                },
                                cx,
                                |h, _, cx| h.site_aliases(cx),
                            ))
                        })
                        .child(div().w(px(100.)).child(self.field("site-port", "端口", cx))),
                );
            if let Some(names) = self.sites.aliases.as_ref() {
                form = form.child(
                    gpui::uniform_list(
                        "site-alias-list",
                        names.len(),
                        cx.processor(|h, range: std::ops::Range<usize>, _, cx| {
                            range
                                .filter_map(|i| {
                                    let alias = h.sites.aliases.as_ref()?.get(i)?.clone();
                                    let label = alias.clone();
                                    Some(
                                        action(("site-alias", i), cx, move |h, _, cx| {
                                            h.set("site-host", alias.clone(), cx);
                                            h.set("site-port", "", cx);
                                            h.set("site-user", "", cx);
                                            h.sites.aliases = None;
                                        })
                                        .w_full()
                                        .h(px(32.))
                                        .justify_start()
                                        .child(text(label, 14., TEAL)),
                                    )
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .h(px((names.len().min(4) * 32) as f32))
                    .w_full()
                    .flex_shrink_0(),
                );
            }
            if ssh {
                form = form.child(self.field("site-user", "用户名", cx));
            } else {
                let mut auth = row().gap(px(8.)).child(text("登录方式", 13., QUIET));
                for (key, anonymous, label) in
                    [("anonymous", true, "匿名"), ("account", false, "账号密码")]
                {
                    let choose = move |h: &mut Hub, _: &mut Window, cx: &mut Context<Hub>| {
                        if h.sites.anonymous != anonymous {
                            h.sites.anonymous = anonymous;
                            h.site_password(cx);
                        }
                    };
                    auth = auth.child(if self.sites.anonymous == anonymous {
                        primary(key, label, cx, choose)
                    } else {
                        button(key, label, cx, choose)
                    });
                }
                form = form.child(auth);
            }
        }
        if !ssh && !self.sites.anonymous {
            let password = self.field(
                PASSWORD,
                if login {
                    "密码"
                } else {
                    "密码（仅保存时可留空）"
                },
                cx,
            );
            form = form.child(if login {
                password
            } else {
                row()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.field("site-user", "用户名", cx)),
                    )
                    .child(div().flex_1().min_w_0().child(password))
            });
        }
        if !login {
            form = form.child(self.field(
                "site-folder",
                if ssh {
                    "初始目录（~ 为主目录）"
                } else {
                    "初始目录（/ 为登录目录）"
                },
                cx,
            ));
        }
        let (hint, color) = match self.sites.protocol.as_str() {
            "sftp" => (
                "端口和用户名留空沿用 SSH 配置。使用密钥或 SSH Agent，首次连接请在终端核对指纹。",
                QUIET,
            ),
            "ftps" if self.sites.anonymous => ("显式 TLS，验证服务器证书。", QUIET),
            "ftps" => ("显式 TLS，验证服务器证书。密码仅本次使用，不保存。", QUIET),
            _ if self.sites.anonymous => ("FTP 明文传输文件，建议使用 FTPS 或 SFTP。", 0xb04229),
            _ => (
                "FTP 明文传输账号、密码和文件，建议使用 FTPS 或 SFTP。密码不保存。",
                0xb04229,
            ),
        };
        let mut footer = row().gap(px(8.)).justify_end();
        if !login {
            footer = footer.child(button("site-save", "仅保存", cx, |h, _, cx| {
                if let Err(e) = h.submit_site(false, cx) {
                    h.note = e.to_string();
                }
            }));
        }
        form.child(text(hint, 13., color))
            .child(footer.child(primary(
                "site-connect",
                if login { "连接" } else { "保存并连接" },
                cx,
                |h, _, cx| {
                    if let Err(e) = h.submit_site(true, cx) {
                        h.note = e.to_string();
                    }
                },
            )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn back_prompts_for_unsaved_site_changes_or_login_input() {
        let mut sites = Sites {
            protocol: "sftp".into(),
            anonymous: true,
            ..Default::default()
        };
        let defaults = |key: &str| {
            if key == "site-folder" {
                "~".into()
            } else {
                String::new()
            }
        };
        assert!(!sites.changed(ADD, defaults));
        assert!(sites.changed(ADD, |key| if key == "site-host" {
            "server".into()
        } else {
            defaults(key)
        }));
        sites.protocol = "ftp".into();
        assert!(sites.changed(ADD, defaults));
        sites.original = Some(Site {
            protocol: "ftp".into(),
            port: 21,
            ..Default::default()
        });
        let saved = |key: &str| {
            if key == "site-port" {
                "21".into()
            } else {
                String::new()
            }
        };
        assert!(!sites.changed(EDIT, saved));
        sites.anonymous = false;
        assert!(sites.changed(EDIT, saved));
        assert!(!sites.changed(LOGIN, |_| String::new()));
        assert!(sites.changed(LOGIN, |key| {
            assert_eq!(key, PASSWORD);
            "entered".into()
        }));
    }

    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Result<Self> {
            let mut random = [0; 16];
            getrandom::getrandom(&mut random).map_err(|_| anyhow::anyhow!("random"))?;
            let dir =
                std::env::temp_dir().join(format!("sites-{:032x}", u128::from_ne_bytes(random)));
            fs::create_dir(&dir)?;
            Ok(Self(dir))
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn entry(protocol: &str, host: &str) -> Result<Site> {
        make_site(
            String::new(),
            protocol,
            host.into(),
            String::new(),
            String::new(),
            String::new(),
        )
    }
    #[test]
    fn ssh_aliases_and_ftp_login_directories_have_distinct_defaults() -> Result<()> {
        let ssh = entry("sftp", "test-host")?;
        assert_eq!((ssh.port, ssh.folder.as_str()), (0, "~"));
        let ftp = entry("ftps", "[::1]")?;
        assert_eq!(
            (ftp.host.as_str(), ftp.port, ftp.folder.as_str()),
            ("::1", 21, "/")
        );
        for host in [
            "u:p@host",
            "host/path",
            "ftp://host",
            "host\nname",
            "host:0",
        ] {
            assert!(entry("ftp", host).is_err());
        }
        assert!(entry("sftp", "-oProxyCommand=x").is_err());
        assert_eq!(ssh.name, "test-host");
        assert_eq!(ftp.name, "::1 (anonymous)");
        assert!(validate_all(&[ssh, entry("sftp", "TEST-HOST")?]).is_err());
        Ok(())
    }

    #[test]
    fn unnamed_sites_distinguish_accounts_on_the_same_host() -> Result<()> {
        let root = Scratch::new()?;
        let site = |protocol: &str, user: &str, name: &str| {
            make_site(
                name.into(),
                protocol,
                " 192.0.2.53 ".into(),
                String::new(),
                user.into(),
                String::new(),
            )
        };
        let anonymous = site("ftp", "", "")?;
        let account = site("ftp", " demo ", " ")?;
        assert_eq!(anonymous.name, "192.0.2.53 (anonymous)");
        assert!(anonymous.user.is_empty());
        assert_eq!(account.name, "192.0.2.53 (demo)");
        assert_eq!(account.user, "demo");
        assert_eq!(site("ftps", "", "")?.name, anonymous.name);
        assert_eq!(site("ftps", "发布", "")?.name, "192.0.2.53 (发布)");
        assert_eq!(site("sftp", "admin", "")?.name, "192.0.2.53 (admin)");
        assert!(validate_all(&[account.clone(), site("ftp", "DEMO", "")?]).is_err());
        let custom = site("ftp", "demo", " 发布目录 ")?;
        assert_eq!(custom.name, "发布目录");
        let saved = vec![anonymous, account, custom];
        persist(&root.0, &[], &saved)?;
        let loaded = read_sites(&root.0)?;
        assert!(loaded == saved);
        assert_eq!(loaded[1].clone().fields()[0].1, "");
        assert_eq!(loaded[2].clone().fields()[0].1, "发布目录");
        Ok(())
    }
    #[test]
    fn records_have_no_secret_fields_and_reject_stale_writes() -> Result<()> {
        let root = Scratch::new()?;
        let mut site = entry("ftps", "example.invalid")?;
        site.user = "发布".into();
        let first = vec![site];
        persist(&root.0, &[], &first)?;
        let path = root.0.join("sites.json");
        let bytes = fs::read(&path)?;
        let encoded: Value = serde_json::from_slice(&bytes)?;
        let fields = encoded[0].as_object().unwrap();
        assert_eq!(fields.len(), 6);
        assert!(
            ["protocol", "name", "user", "host", "folder", "port"]
                .into_iter()
                .all(|key| fields.contains_key(key))
        );
        assert!(read_sites(&root.0)? == first);
        assert!(persist(&root.0, &[], &[]).is_err());
        assert_eq!(fs::read(&path)?, bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        }
        persist(&root.0, &first, &[])?;
        assert!(read_sites(&root.0)?.is_empty());
        Ok(())
    }
    #[test]
    fn corrupt_or_unrecognized_config_is_not_overwritten() -> Result<()> {
        let root = Scratch::new()?;
        let path = root.0.join("sites.json");
        let mut record = serde_json::to_value(entry("ftp", "example.invalid")?)?;
        record["password"] = "unrecognized".into();
        for bad in [
            String::new(),
            "not JSON".into(),
            json!([record]).to_string(),
        ] {
            fs::write(&path, &bad)?;
            assert!(read_sites(&root.0).is_err());
            assert!(persist(&root.0, &[], &[]).is_err());
            assert_eq!(fs::read_to_string(&path)?, bad);
        }
        Ok(())
    }
}
