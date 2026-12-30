//! A single foreground browser session with one bounded background operation.
//! Listing, authentication, uploads and downloads never run on the GPUI thread.
use super::*;
mod navigation;
#[path = "publish_view.rs"]
mod publish_view;
use crate::sites::Site;
use gpui::{ClipboardItem, PathPromptOptions};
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
    pub(super) scroll: gpui::ScrollHandle,
    history: navigation::History,
    source_page: Option<usize>,
    publication: Option<publish_view::Publication>,
    site: Option<Site>,
    password: Arc<String>,
    folder: String,
    start_folder: Option<String>,
    entries: Arc<Rows>,
    search: Option<Entity<input::TextInput>>,
    query: String,
    matches: Option<Vec<usize>>,
    filtering: Option<gpui::Task<()>>,
    page: usize,
    sites_page: usize,
    busy: Option<Running>,
    feedback: String,
    error: String,
    picker: bool,
}

impl Browser {
    fn count(&self) -> usize {
        self.matches.as_ref().map_or(self.entries.len(), Vec::len)
    }

    fn clamp_page(&mut self) {
        self.page = self.page.min(self.count().saturating_sub(1) / PER_PAGE);
    }

    /// Keep the original directory indices for every action on a filtered page.
    fn page_indices(&self) -> impl Iterator<Item = usize> + '_ {
        (self.page * PER_PAGE..self.count())
            .take(PER_PAGE)
            .map(|i| self.matches.as_ref().map_or(i, |indices| indices[i]))
    }
}

fn matching_names(entries: &Rows, query: &str) -> Vec<usize> {
    let needle = query.to_lowercase();
    entries
        .iter()
        .enumerate()
        .filter(|(_, (name, _, _))| name.to_lowercase().contains(&needle))
        .map(|(index, _)| index)
        .collect()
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

fn sftp_site(device: &Value, inbox: bool) -> Site {
    let host = s(&device["host"]);
    let name = device["name"].as_str().unwrap_or(&host).to_owned();
    // Let the connected SFTP server resolve ~, relative paths and drive letters
    // using the same home directory as the transfer worker.
    let folder = if inbox {
        device["folder"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("~/LANHub")
    } else {
        "~"
    };
    Site {
        name,
        protocol: "sftp".into(),
        host,
        user: s(&device["user"]),
        port: device["port"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .unwrap_or_default(),
        folder: folder.into(),
    }
}

impl Hub {
    pub(super) fn open_sftp(&mut self, device: Value, cx: &mut Context<Self>) {
        self.connect_site(sftp_site(&device, false), cx);
    }

    pub(super) fn open_inbox_sftp(&mut self, device: Value, cx: &mut Context<Self>) {
        self.connect_site(sftp_site(&device, true), cx);
    }

    fn reset_remote_search(&mut self, cx: &mut Context<Self>) {
        self.restore_remote_search(Default::default(), cx);
    }

    fn restore_remote_search(&mut self, view: navigation::Visit, cx: &mut Context<Self>) {
        let field = cx.new(|cx| input::TextInput::new(view.query.clone(), cx));
        cx.observe(&field, |hub, field, cx| {
            let b = &mut hub.browser;
            if b.search.as_ref() != Some(&field) {
                return;
            }
            let query = field.read(cx).value();
            if b.query != query {
                b.query = query;
                b.page = 0;
                hub.filter_remote_names(cx);
                cx.notify();
            }
        })
        .detach();
        let b = &mut self.browser;
        b.search = Some(field);
        b.query = view.query;
        b.page = view.page;
        b.scroll.set_offset(view.offset);
        self.filter_remote_names(cx);
    }

    /// No network requests or full-directory scans while rendering. A replaced
    /// task cannot install indices from an older listing after a refresh.
    fn filter_remote_names(&mut self, cx: &mut Context<Self>) {
        let b = &mut self.browser;
        b.filtering = None;
        b.matches = None;
        if b.query.is_empty() || b.entries.is_empty() {
            b.clamp_page();
            return;
        }
        // Small listings can update in the same frame without flashing a
        // loading state for each keystroke. Larger scans stay off the UI.
        if b.entries.len() <= 128 {
            b.matches = Some(matching_names(&b.entries, &b.query));
            b.clamp_page();
            return;
        }
        let entries = Arc::clone(&b.entries);
        let query = b.query.clone();
        let scan = cx.background_spawn(async move {
            let indices = matching_names(&entries, &query);
            (entries, query, indices)
        });
        b.filtering = Some(cx.spawn(async move |this, cx| {
            let (entries, query, indices) = scan.await;
            let _ = this.update(cx, |hub, cx| {
                let b = &mut hub.browser;
                if Arc::ptr_eq(&entries, &b.entries) && query == b.query {
                    b.matches = Some(indices);
                    b.clamp_page();
                    b.filtering = None;
                    cx.notify();
                }
            });
        }));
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
        if self.data["standalone"] == true
            && self.client.connected()
            && self.data["tasks"]
                .as_array()
                .is_some_and(|tasks| tasks.iter().any(|t| t["state"] == "已暂停"))
        {
            self.open("tasks", cx);
            self.note = "有暂停的传输，请先在「传输任务」中继续或取消。".into();
            cx.notify();
            return false;
        }
        true
    }

    pub(super) fn start_browser(&mut self, site: Site, password: String, cx: &mut Context<Self>) {
        if self.browser.busy.is_some() || self.browser.picker || self.browser.has_selection() {
            self.note = "请先完成远程操作，或在「远程文件」退出发布预览。".into();
            cx.notify();
            return;
        }
        let source_page = (self.page != 5).then_some(self.page);
        self.visit_page(5);
        self.branch_navigation();
        let folder = site.folder.clone();
        self.browser = Browser {
            source_page,
            sites_page: self.browser.sites_page,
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
        self.run_remote(op, None, cx);
    }

    fn run_remote(
        &mut self,
        op: Work,
        direction: Option<gpui::NavigationDirection>,
        cx: &mut Context<Self>,
    ) {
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
        let request = stop.clone();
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
                // Keep the matching job alive until the reply is handled.
                // Dropping Running sets its cancellation flag.
                let Some(job) = b.take_request(&request) else {
                    return;
                };
                let mut refresh = None;
                match reply {
                    Ok(Done::Listed(dir, entries)) => {
                        if job.stop.load(Relaxed) {
                            b.feedback = "已取消读取目录".into();
                            cx.notify();
                            return;
                        }
                        b.start_folder.get_or_insert_with(|| dir.clone());
                        b.entries = Arc::new(entries);
                        if b.folder != dir || direction.is_some() {
                            b.feedback.clear();
                            let view = b.arrived(dir, direction);
                            if direction.is_none() && h.page == 5 {
                                h.branch_navigation();
                            }
                            h.restore_remote_search(view, cx);
                        } else {
                            h.filter_remote_names(cx);
                        }
                        cx.notify();
                        return;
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
                if pages == 1 {
                    format!("{total} 项")
                } else {
                    format!("{total} 项   ·   {} / {pages}", page + 1)
                },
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
                        .child(strong("站点", 16.))
                        .child(spacer())
                        .child(refresh_button(cx, |h, _, cx| h.load_sites(cx)))
                        .child(primary("new-site", "＋  添加站点", cx, |h, _, cx| {
                            h.edit_site(None, cx)
                        })),
                )
                .when(self.sites.items.iter().any(|s| s.protocol == "ftp"), |v| {
                    v.child(text("FTP 明文传输，建议用 SFTP 或 FTPS。", 13., QUIET))
                }),
        );
        if !self.sites.error.is_empty() {
            return body.child(text(self.sites.error.clone(), 14., 0xb33730));
        }
        if self.sites.busy {
            return body.child(text("正在读取站点…", 14., QUIET));
        }
        let total = self.sites.items.len();
        if total == 0 {
            body = body.child(
                surface().child(
                    row()
                        .child(text("暂无站点", 14., QUIET))
                        .child(spacer())
                        .child(button("ssh-sites", "从 SSH 连接", cx, |h, _, cx| {
                            h.navigate(2, cx)
                        })),
                ),
            );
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
            let (edit, remove) = (site.clone(), site.clone());
            let connect = site.clone();
            body = body.child(
                surface().gap(px(8.)).child(
                    row()
                        .gap(px(8.))
                        .child(
                            action(("site-row", i), cx, move |h, _, cx| {
                                h.connect_site(connect.clone(), cx)
                            })
                            .min_w_0()
                            .flex_1()
                            .px(px(6.))
                            .py(px(5.))
                            .child(icon("remote", 21., TEAL))
                            .child(
                                info(site.name.clone(), account(site))
                                    .child(text(site.folder.clone(), 13., QUIET).truncate()),
                            )
                            .child(text("›", 20., TEAL)),
                        )
                        .child(button(("edit-site", i), "编辑", cx, move |h, _, cx| {
                            h.edit_site(Some(edit.clone()), cx)
                        }))
                        .child(button(("remove-site", i), "移除", cx, move |h, _, cx| {
                            h.forget_site(remove.clone(), cx)
                        })),
                ),
            );
        }
        body
    }

    pub(super) fn files_page(&self, cx: &mut Context<Self>) -> Div {
        let b = &self.browser;
        let Some(site) = b.site.as_ref() else {
            return self.site_list(cx);
        };
        if let Some(state) = &b.publication {
            return state.render(site, &b.folder, b.busy.as_ref(), cx);
        }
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
                                h.remote_sites(cx)
                            }))
                        }),
                )
                .child(
                    row()
                        .gap(px(8.))
                        .child(
                            text(
                                if b.folder.is_empty() {
                                    site.folder.clone()
                                } else {
                                    b.folder.clone()
                                },
                                14.,
                                TEAL,
                            )
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                        )
                        .when(!b.folder.is_empty(), |v| {
                            v.child(icon_action(
                                "copy-dir",
                                "copy",
                                "复制当前路径",
                                cx,
                                |h, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        h.browser.folder.clone(),
                                    ));
                                    h.note = "已复制当前目录路径".into();
                                },
                            ))
                        }),
                )
                .when(idle && !b.folder.is_empty(), |v| {
                    v.child(
                        row()
                            .gap(px(8.))
                            .flex_wrap()
                            .when(b.folder != "/", |v| {
                                v.child(button("up-dir", "上一级", cx, |h, _, cx| {
                                    h.change_dir(parent(&h.browser.folder), cx)
                                }))
                            })
                            .when(
                                b.start_folder.as_ref().is_some_and(|start| {
                                    start != &b.folder && start != &parent(&b.folder)
                                }),
                                |v| {
                                    v.child(button("home-dir", "起始目录", cx, |h, _, cx| {
                                        if let Some(path) = h.browser.start_folder.clone() {
                                            h.change_dir(path, cx)
                                        }
                                    }))
                                },
                            )
                            .child(refresh_button(cx, |h, _, cx| {
                                h.change_dir(h.browser.folder.clone(), cx)
                            }))
                            .child(spacer())
                            .child(button(
                                "compare-dir",
                                if site.protocol == "sftp" {
                                    "增量发布"
                                } else {
                                    "目录对比"
                                },
                                cx,
                                |h, _, cx| h.choose_publish(cx),
                            ))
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
        let total = b.count();
        body = body.child(
            row()
                .gap(px(8.))
                .flex_wrap()
                .child(text("筛选名称", 13., QUIET))
                .when_some(b.search.as_ref(), |v, search| {
                    v.child(div().flex_1().min_w(px(116.)).child(search.clone()))
                })
                .when(!b.query.is_empty(), |v| {
                    v.child(button("clear-file-search", "清空", cx, |h, _, cx| {
                        h.reset_remote_search(cx)
                    }))
                })
                .when(b.filtering.is_none(), |v| {
                    v.child(self.file_pager(false, total, cx))
                }),
        );
        if b.filtering.is_some() {
            return body.child(text("正在筛选…", 14., QUIET));
        }
        if total == 0 {
            return body.child(text(
                if b.entries.is_empty() {
                    "目录为空。"
                } else {
                    "没有匹配项"
                },
                14.,
                QUIET,
            ));
        }
        let mut table = surface().py(px(6.));
        for i in b.page_indices() {
            let (name, dir, size) = &b.entries[i];
            let item = name.clone();
            let full_path = join(&b.folder, name);
            let folder = *dir;
            // Keep the row and buttons as siblings. Copying a path must never
            // also open a folder or trigger a download.
            let label = text(name.clone(), 14., INK).truncate().min_w_0().flex_1();
            let details = if folder && idle {
                let target = full_path.clone();
                action(("remote-folder", i), cx, move |h, _, cx| {
                    h.change_dir(target.clone(), cx)
                })
                .min_w_0()
                .flex_1()
                .h_full()
                .px(px(6.))
                .child(icon("inbox", 18., TEAL))
                .child(label)
                .child(text("›", 20., TEAL))
                .into_any_element()
            } else {
                row()
                    .min_w_0()
                    .flex_1()
                    .gap(px(8.))
                    .px(px(6.))
                    .child(icon(
                        if folder { "inbox" } else { "tasks" },
                        18.,
                        if folder { TEAL } else { QUIET },
                    ))
                    .child(label)
                    .child(text(
                        if folder {
                            "目录".into()
                        } else {
                            size_label(*size)
                        },
                        13.,
                        QUIET,
                    ))
                    .into_any_element()
            };
            table = table.child(
                row()
                    .h(px(46.))
                    .gap(px(10.))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(details)
                    .child(icon_action(
                        ("copy-remote-path", i),
                        "copy",
                        "复制路径",
                        cx,
                        move |h, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(full_path.clone()));
                            h.note = "已复制远程路径".into();
                        },
                    ))
                    .when(idle && !folder, |v| {
                        v.child(button(
                            ("remote-entry", i),
                            "下载",
                            cx,
                            move |h, _, cx| h.choose_download(&item, cx),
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
    fn inbox_uses_the_transfer_folder_and_preserves_ssh_options() {
        let mut d = json!({"name":"lab", "host":"lab-ssh", "user":"it", "port":2222});
        assert_eq!(sftp_site(&d, true).folder, "~/LANHub");
        for folder in ["~", "~/下载", "publish/目录", "/data/inbox", r"D:\接收"] {
            d["folder"] = json!(folder);
            let site = sftp_site(&d, true);
            assert_eq!(site.host, "lab-ssh");
            assert_eq!(site.port, 2222);
            assert_eq!(site.user, "it");
            assert_eq!(site.folder, folder);
            assert_eq!(sftp_site(&d, false).folder, "~");
        }
    }

    #[test]
    fn filtered_page_uses_original_names_and_clamps_after_refresh() {
        let entries: Rows = (0..45)
            .map(|i| {
                let name = if i % 2 == 0 {
                    format!("版本-{i}.Zip")
                } else {
                    format!("readme-{i}")
                };
                (name, i == 0, i as u64)
            })
            .collect();
        let mut browser = Browser {
            matches: Some(matching_names(&entries, "版本-")),
            entries: Arc::new(entries),
            page: 1,
            ..Default::default()
        };
        assert_eq!(browser.count(), 23);
        assert_eq!(browser.page_indices().collect::<Vec<_>>(), [40, 42, 44]);
        assert_eq!(matching_names(&browser.entries, "40.zIP"), [40]);
        browser.matches = Some(matching_names(&browser.entries, "2.ZIP"));
        browser.clamp_page();
        assert_eq!(browser.page, 0);
        assert_eq!(
            browser.page_indices().collect::<Vec<_>>(),
            [2, 12, 22, 32, 42]
        );
        browser.matches = Some(matching_names(&browser.entries, "不存在"));
        assert_eq!(browser.count(), 0);
        assert!(browser.page_indices().next().is_none());
        browser.matches = None;
        assert_eq!(browser.count(), 45);
        assert_eq!(browser.page_indices().count(), PER_PAGE);
    }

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
