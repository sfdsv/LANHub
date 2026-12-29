//! A single foreground browser session with one bounded background operation.
//! Listing, authentication, uploads and downloads never run on the GPUI thread.
use super::*;
use crate::sites::Site;
use gpui::PathPromptOptions;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

const PER_PAGE: usize = 20;
type Rows = Vec<(String, bool, u64)>;
enum Work {
    List(String),
    Upload(PathBuf, String),
    Download(String, PathBuf),
}
enum Done {
    Listed(String, Rows),
    Uploaded(String),
    Downloaded(PathBuf),
}
struct Running {
    stop: Arc<AtomicBool>,
    label: String,
    transfer: bool,
}
impl Drop for Running {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Browser {
    site: Option<Site>,
    password: Arc<String>,
    folder: String,
    entries: Rows,
    page: usize,
    sites_page: usize,
    busy: Option<Running>,
    feedback: String,
    error: String,
    picker: bool,
}

fn join(folder: &str, name: &str) -> String {
    format!("{}/{}", folder.trim_end_matches('/'), name)
}

fn parent(folder: &str) -> String {
    match folder.trim_end_matches('/').rsplit_once('/') {
        Some((p, _)) if !p.is_empty() => p.to_owned(),
        _ => "/".into(),
    }
}

fn size_label(bytes: u64) -> String {
    let mut n = bytes as f64;
    let mut unit = "B";
    for u in ["KB", "MB", "GB", "TB"] {
        if n < 1000. {
            break;
        }
        n /= 1000.;
        unit = u;
    }
    if unit == "B" {
        format!("{bytes} B")
    } else {
        format!("{n:.1} {unit}")
    }
}

fn account(site: &Site) -> String {
    let user = if site.user.is_empty() {
        if site.protocol == "sftp" {
            "SSH 配置"
        } else {
            "匿名"
        }
    } else {
        &site.user
    };
    let port = if site.port == 0 {
        String::new()
    } else {
        format!(":{}", site.port)
    };
    format!(
        "{}  ·  {}{}  ·  {}",
        site.protocol.to_uppercase(),
        site.host,
        port,
        user
    )
}

fn work(site: &Site, password: &str, op: Work, stop: &AtomicBool) -> anyhow::Result<Done> {
    match op {
        Work::List(folder) => {
            let (dir, rows) = file_io::list(site, password, &folder, stop)?;
            Ok(Done::Listed(dir, rows))
        }
        Work::Upload(local, remote) => {
            file_io::upload(site, password, &remote, &local, stop)?;
            Ok(Done::Uploaded(remote))
        }
        Work::Download(remote, local) => {
            file_io::download(site, password, &remote, &local, stop)?;
            Ok(Done::Downloaded(local))
        }
    }
}

impl Hub {
    pub(super) fn open_sftp(&mut self, device: Value, cx: &mut Context<Self>) {
        let host = s(&device["host"]);
        let name = device["name"].as_str().unwrap_or(&host).to_owned();
        let site = Site {
            name,
            protocol: "sftp".into(),
            host,
            user: s(&device["user"]),
            port: device["port"]
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .unwrap_or_default(),
            folder: "~".into(),
        };
        self.connect_site(site, cx);
    }

    pub(super) fn allow_file_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.analyzer.cleaning() {
            self.note = "正在清理，完成后即可关闭窗口。".into();
            cx.notify();
            return false;
        }
        if self.browser.busy.as_ref().is_some_and(|job| job.transfer) {
            self.note = "远程文件传输进行中，请等待完成或在「远程文件」取消。".into();
            cx.notify();
            return false;
        }
        true
    }

    pub(super) fn start_browser(&mut self, site: Site, password: String, cx: &mut Context<Self>) {
        self.page = 5;
        if self.browser.busy.is_some() || self.browser.picker {
            self.note = "请先完成或取消当前远程操作。".into();
            cx.notify();
            return;
        }
        let folder = site.folder.clone();
        self.browser = Browser {
            site: Some(site),
            password: Arc::new(password),
            ..Default::default()
        };
        self.change_dir(folder, cx);
    }

    fn change_dir(&mut self, path: String, cx: &mut Context<Self>) {
        self.remote_work(Work::List(path), cx)
    }

    fn remote_work(&mut self, op: Work, cx: &mut Context<Self>) {
        let b = &mut self.browser;
        let Some(site) = b.site.clone() else { return };
        if b.busy.is_some() || b.picker {
            return;
        }
        let password = b.password.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let label = match &op {
            Work::List(path) => format!("读取目录  {path}"),
            Work::Upload(_, path) => format!("正在上传  {path}"),
            Work::Download(path, _) => format!("正在下载  {path}"),
        };
        b.busy = Some(Running {
            label,
            stop: stop.clone(),
            transfer: !matches!(&op, Work::List(_)),
        });
        b.error.clear();
        if !matches!(&op, Work::List(_)) {
            b.feedback.clear();
        }
        let (tx, rx) = async_channel::bounded(1);
        let launch = std::thread::Builder::new()
            .name("remote-files".into())
            .spawn(move || {
                let result = work(&site, &password, op, &stop).map_err(|e| format!("{e:#}"));
                let _ = tx.send_blocking(result);
            });
        if launch.is_err() {
            b.busy = None;
            b.error = "无法启动传输线程，请稍后重试。".into();
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let reply = rx
                .recv()
                .await
                .unwrap_or_else(|_| Err("远程操作已中断".into()));
            let _ = this.update(cx, move |h, cx| {
                let b = &mut h.browser;
                b.busy = None;
                let mut refresh = None;
                match reply {
                    Ok(Done::Listed(dir, entries)) => {
                        if b.folder != dir {
                            b.page = 0;
                        }
                        b.folder = dir;
                        b.page = b.page.min(entries.len().saturating_sub(1) / PER_PAGE);
                        b.entries = entries;
                    }
                    Ok(Done::Uploaded(remote)) => {
                        b.feedback = format!("已上传到 {remote}");
                        refresh = Some(b.folder.clone());
                    }
                    Ok(Done::Downloaded(local)) => {
                        b.feedback = format!("已下载到 {}", local.display())
                    }
                    Err(e) => b.error = e,
                }
                if h.page != 5 && !b.error.is_empty() {
                    h.note = format!("远程文件 · {}", b.error);
                }
                if let Some(folder) = refresh {
                    h.change_dir(folder, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn choose_upload(&mut self, cx: &mut Context<Self>) {
        if self.browser.picker || self.browser.busy.is_some() {
            return;
        }
        self.browser.picker = true;
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("上传文件".into()),
        });
        cx.spawn(async move |this, cx| {
            let reply = picker.await;
            let _ = this.update(cx, move |h, cx| {
                h.browser.picker = false;
                cx.notify();
                let path = match reply {
                    Ok(Ok(Some(mut paths))) => match paths.pop() {
                        Some(path) => path,
                        None => return,
                    },
                    Ok(Ok(None)) => return,
                    _ => {
                        h.note = "无法打开系统文件选择器。".into();
                        return;
                    }
                };
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    h.note = "请选择 UTF-8 文件名。".into();
                    return;
                };
                let Some(site) = h.browser.site.as_ref() else {
                    return;
                };
                let remote = join(&h.browser.folder, name);
                let target = format!(
                    "{} · {}\n{}\n→ {}",
                    site.name,
                    account(site),
                    path.display(),
                    remote
                );
                let warning = if site.protocol == "sftp" {
                    "同名文件将拒绝上传。"
                } else {
                    "FTP 可能覆盖同名文件。中断后服务器可能保留不完整文件。"
                };
                h.confirm(
                    "确认上传文件？",
                    format!("{target}\n{warning}"),
                    cx,
                    move |h, cx| h.remote_work(Work::Upload(path, remote), cx),
                );
            });
        })
        .detach();
    }

    fn choose_download(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.browser.picker || self.browser.busy.is_some() {
            return;
        }
        if !valid_download_name(name) {
            self.note = "远端文件名不适用于本机。".into();
            return;
        }
        self.browser.picker = true;
        let remote = join(&self.browser.folder, name);
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .unwrap_or_default();
        let picker = cx.prompt_for_new_path(&home, Some(name));
        cx.spawn(async move |this, cx| {
            let reply = picker.await;
            let _ = this.update(cx, move |h, cx| {
                h.browser.picker = false;
                match reply {
                    Ok(Ok(Some(path))) => h.remote_work(Work::Download(remote, path), cx),
                    Ok(Ok(None)) => (),
                    _ => h.note = "无法打开系统保存窗口。".into(),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn file_pager(&self, sites: bool, total: usize, cx: &mut Context<Self>) -> Div {
        let page = if sites {
            self.browser.sites_page
        } else {
            self.browser.page
        };
        let pages = total.div_ceil(PER_PAGE).max(1);
        let page = page.min(pages - 1);
        row()
            .gap(px(10.))
            .child(text(
                format!("{total} 项   ·   第 {} / {pages} 页", page + 1),
                13.,
                QUIET,
            ))
            .child(spacer())
            .when(page > 0, |v| {
                v.child(button("prev-files", "上一页", cx, move |h, _, _| {
                    if sites {
                        h.browser.sites_page = page - 1
                    } else {
                        h.browser.page = page - 1
                    }
                }))
            })
            .when(page + 1 < pages, |v| {
                v.child(button("next-files", "下一页", cx, move |h, _, _| {
                    if sites {
                        h.browser.sites_page = page + 1
                    } else {
                        h.browser.page = page + 1
                    }
                }))
            })
    }

    fn site_list(&self, cx: &mut Context<Self>) -> Div {
        let mut body = list().child(
            surface()
                .gap(px(12.))
                .child(
                    row()
                        .gap(px(8.))
                        .child(info(
                            "站点管理",
                            "SFTP 复用 SSH 配置。FTP / FTPS 支持匿名和账号登录。",
                        ))
                        .child(button("reload-sites", "刷新", cx, |h, _, cx| {
                            h.load_sites(cx)
                        }))
                        .child(primary("new-site", "＋  添加站点", cx, |h, _, cx| {
                            h.edit_site(None, cx)
                        })),
                )
                .child(text(
                    "密码仅在本次连接使用。FTP 明文传输，发布文件建议使用 SFTP 或显式 FTPS。",
                    13.,
                    QUIET,
                )),
        );
        if !self.sites.error.is_empty() {
            return body.child(text(self.sites.error.clone(), 14., 0xb33730));
        }
        if self.sites.busy {
            return body.child(text("正在读取站点…", 14., QUIET));
        }
        let total = self.sites.items.len();
        if total == 0 {
            body=body.child(surface().gap(px(12.)).child(strong("连接已有 SSH 设备",16.))
                .child(text("在「我的设备」或「SSH 管理」中点击「SFTP 浏览」，也可以添加一个常用发布站点。",14.,QUIET))
                .child(row().child(button("ssh-sites","查看 SSH 主机",cx,|h,_,cx|h.navigate(2,cx)))));
        }
        if total > PER_PAGE {
            body = body.child(self.file_pager(true, total, cx));
        }
        let page = self
            .browser
            .sites_page
            .min(total.saturating_sub(1) / PER_PAGE);
        for (i, site) in self
            .sites
            .items
            .iter()
            .enumerate()
            .skip(page * PER_PAGE)
            .take(PER_PAGE)
        {
            let (open, edit, remove) = (site.clone(), site.clone(), site.clone());
            body = body.child(
                surface()
                    .gap(px(8.))
                    .child(
                        row()
                            .gap(px(8.))
                            .child(icon("remote", 21., TEAL))
                            .child(info(site.name.clone(), account(site)))
                            .child(button(("edit-site", i), "编辑", cx, move |h, _, cx| {
                                h.edit_site(Some(edit.clone()), cx)
                            }))
                            .child(button(("remove-site", i), "移除", cx, move |h, _, cx| {
                                h.forget_site(remove.clone(), cx)
                            }))
                            .child(primary(("connect", i), "连接", cx, move |h, _, cx| {
                                h.connect_site(open.clone(), cx)
                            })),
                    )
                    .child(text(site.folder.clone(), 13., QUIET).truncate()),
            );
        }
        body
    }

    pub(super) fn files_page(&self, cx: &mut Context<Self>) -> Div {
        let b = &self.browser;
        let Some(site) = b.site.as_ref() else {
            return self.site_list(cx);
        };
        let idle = b.busy.is_none() && !b.picker;
        let last = site.clone();
        let mut body = list().child(
            surface()
                .gap(px(10.))
                .child(
                    row()
                        .gap(px(8.))
                        .child(info(site.name.clone(), account(site)))
                        .when(idle, |v| {
                            v.child(button("disconnect", "返回站点", cx, |h, _, cx| {
                                h.browser = Browser::default();
                                h.load_sites(cx)
                            }))
                        }),
                )
                .child(text(
                    if b.folder.is_empty() {
                        site.folder.clone()
                    } else {
                        b.folder.clone()
                    },
                    14.,
                    TEAL,
                ))
                .when(idle && !b.folder.is_empty(), |v| {
                    v.child(
                        row()
                            .gap(px(8.))
                            .when(b.folder != "/", |v| {
                                v.child(button("up-dir", "上一级", cx, |h, _, cx| {
                                    h.change_dir(parent(&h.browser.folder), cx)
                                }))
                            })
                            .child(button("home-dir", "起始目录", cx, |h, _, cx| {
                                h.change_dir(h.browser.site.as_ref().unwrap().folder.clone(), cx)
                            }))
                            .child(button("refresh-dir", "刷新", cx, |h, _, cx| {
                                h.change_dir(h.browser.folder.clone(), cx)
                            }))
                            .child(spacer())
                            .child(primary("push-file", "上传文件", cx, |h, _, cx| {
                                h.choose_upload(cx)
                            })),
                    )
                })
                .when_some(b.busy.as_ref(), |v, job| {
                    v.child(
                        row()
                            .gap(px(8.))
                            .child(
                                text(job.label.clone(), 14., TEAL)
                                    .flex_1()
                                    .min_w_0()
                                    .truncate(),
                            )
                            .child(button(
                                "cancel-remote",
                                if job.stop.load(Relaxed) {
                                    "正在取消…"
                                } else {
                                    "取消"
                                },
                                cx,
                                |h, _, _| {
                                    if let Some(job) = &h.browser.busy {
                                        job.stop.store(true, Relaxed)
                                    }
                                },
                            )),
                    )
                }),
        );
        if !b.feedback.is_empty() {
            body = body.child(text(b.feedback.clone(), 14., TEAL));
        }
        if !b.error.is_empty() {
            body = body.child(
                surface()
                    .gap(px(10.))
                    .child(text(b.error.clone(), 14., 0xb33730))
                    .when(idle, |v| {
                        v.child(row().child(button(
                            "retry-site",
                            "重新连接",
                            cx,
                            move |h, _, cx| h.connect_site(last.clone(), cx),
                        )))
                    }),
            );
        }
        if b.folder.is_empty() {
            return body;
        }
        let total = b.entries.len();
        body = body.child(self.file_pager(false, total, cx));
        if total == 0 {
            return body.child(text("目录为空。", 14., QUIET));
        }
        let mut table = surface().py(px(6.));
        for (i, (name, dir, size)) in b
            .entries
            .iter()
            .enumerate()
            .skip(b.page * PER_PAGE)
            .take(PER_PAGE)
        {
            let item = name.clone();
            let folder = *dir;
            table = table.child(
                row()
                    .h(px(46.))
                    .gap(px(10.))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(icon(
                        if folder { "inbox" } else { "tasks" },
                        18.,
                        if folder { TEAL } else { QUIET },
                    ))
                    .child(text(name.clone(), 14., INK).truncate().min_w_0().flex_1())
                    .child(text(
                        if folder {
                            "目录".into()
                        } else {
                            size_label(*size)
                        },
                        13.,
                        QUIET,
                    ))
                    .when(idle, |v| {
                        v.child(button(
                            ("remote-entry", i),
                            if folder { "打开" } else { "下载" },
                            cx,
                            move |h, _, cx| {
                                if folder {
                                    h.change_dir(join(&h.browser.folder, &item), cx)
                                } else {
                                    h.choose_download(&item, cx)
                                }
                            },
                        ))
                    }),
            );
        }
        body.child(table)
    }
}

fn valid_download_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['\\', '/', ':'])
        && !name.chars().any(char::is_control)
        && Path::new(name).components().count() == 1
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parent_and_destination_paths() {
        assert_eq!(parent("/data/目录"), "/data");
        assert_eq!(parent("/"), "/");
        assert_eq!(join("/", "a b"), "/a b");
        assert!(valid_download_name("发布包 1.zip"));
        for bad in ["..", "../other", "c:abc", "dir\\file", "/foo", "\n"] {
            assert!(!valid_download_name(bad));
        }
    }
}
