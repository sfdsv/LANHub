//! A transfer owns its source selection and destination for its entire life.
//! Never consult the current page or a later selection from a worker thread.
use super::*;

pub(super) struct Transfer {
    stop: Arc<AtomicBool>,
    progress: engine::Progress,
    started: Instant,
    label: &'static str,
}

struct Request {
    location: Location,
    local: Vec<PathBuf>,
    names: Vec<OsString>,
    workers: usize,
}

impl Request {
    fn upload(&self) -> bool {
        self.names.is_empty()
    }

    fn execute(
        &self,
        stop: Arc<AtomicBool>,
        notify: impl Fn(engine::Progress) + Send + Sync,
    ) -> Result<engine::Progress> {
        let directory = self.location.checked()?;
        for path in &self.local {
            crate::usage::check_local(path)
                .context("请选择本地文件或目录，不能包含链接和网络盘")?;
        }
        let (sources, destination): (Vec<PathBuf>, _) = if self.upload() {
            (self.local.clone(), directory)
        } else {
            let sources = self.names.iter().map(|name| directory.join(name)).collect();
            (sources, self.local[0].clone())
        };
        #[cfg(target_os = "linux")]
        ensure!(
            !inventory::contains_mount(&sources)?,
            "所选目录包含其他挂载点，请分开选择"
        );
        engine::copy(sources, destination, self.workers, stop, notify)
    }

    fn present(&self) -> String {
        let remote = self.location.label();
        let (count, from, to) = if self.upload() {
            (
                self.local.len(),
                self.local[0].display().to_string(),
                remote,
            )
        } else {
            (
                self.names.len(),
                format!("{remote}/{}", self.names[0].to_string_lossy()),
                self.local[0].display().to_string(),
            )
        };
        let suffix = if count == 1 {
            String::new()
        } else {
            format!(" 等 {count} 项")
        };
        format!(
            "{from}{suffix}\n→ {to}\n{} 线程 · 文件夹包含全部子项 · 同名自动改名",
            self.workers
        )
    }
}

enum Update {
    Copying(engine::Progress),
    Done(Result<engine::Progress, String>),
}

impl Hub {
    pub(crate) fn nas_busy(&self) -> bool {
        self.disks.nas.busy()
    }

    pub(super) fn choose_nas(&mut self, upload: bool, folder: bool, cx: &mut Context<Self>) {
        let state = &mut self.disks.nas;
        let Some(location) = state.location.clone() else {
            return;
        };
        if state.busy() || state.reading.is_some() || !state.error.is_empty() {
            return;
        }
        let mut names = Vec::new();
        if !upload {
            names.extend(
                state
                    .selected
                    .iter()
                    .filter_map(|&i| state.entries.get(i))
                    .map(|e| e.name.clone()),
            );
            if names.is_empty() {
                return;
            }
        }
        let workers = state.threads();
        state.picker = true;
        let title = match (upload, folder) {
            (false, _) => "选择下载位置",
            (true, true) => "上传目录",
            (true, false) => "上传文件",
        };
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: upload && !folder,
            directories: !upload || folder,
            multiple: upload,
            prompt: Some(title.into()),
        });
        cx.spawn(async move |this, cx| {
            let reply = picker.await;
            let _ = this.update(cx, move |h, cx| {
                h.disks.nas.picker = false;
                cx.notify();
                match reply {
                    Ok(Ok(Some(local))) if !local.is_empty() && (upload || local.len() == 1) => {
                        let request = Request {
                            local,
                            names,
                            workers,
                            location,
                        };
                        h.confirm(
                            if upload {
                                "上传到 NAS"
                            } else {
                                "从 NAS 下载"
                            },
                            request.present(),
                            cx,
                            move |h, cx| h.start_nas(request, cx),
                        );
                    }
                    Ok(Ok(_)) => (),
                    _ => h.note = "无法打开文件选择器。".into(),
                }
            });
        })
        .detach();
    }

    fn start_nas(&mut self, request: Request, cx: &mut Context<Self>) {
        let state = &mut self.disks.nas;
        if state.busy() || state.location.as_ref() != Some(&request.location) {
            self.note = "目录已变更，请重新选择。".into();
            return;
        }
        let upload = request.upload();
        let local = (!upload).then(|| request.local[0].clone());
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let started = Instant::now();
        let label = if upload { "上传" } else { "下载" };
        let (tx, rx) = async_channel::bounded(3);
        let worker = std::thread::Builder::new()
            .name("nas-transfer".into())
            .spawn(move || {
                let result = request
                    .execute(cancel, |p| {
                        let _ = tx.try_send(Update::Copying(p));
                    })
                    .map_err(|e| {
                        let mut message = format!("{e:#}");
                        if let Some(root) = request.location.share.root.as_ref() {
                            message = message.replace(
                                root.to_string_lossy().as_ref(),
                                &request.location.share.source,
                            );
                        }
                        message
                    });
                let _ = tx.send_blocking(Update::Done(result));
            });
        if worker.is_err() {
            state.outcome = Some(Err("无法启动复制线程。".into()));
            return;
        }
        state.transfer = Some(Transfer {
            stop,
            progress: Default::default(),
            started,
            label,
        });
        state.last_directory = None;
        state.outcome = None;
        cx.spawn(async move |this, cx| {
            loop {
                let update = rx
                    .recv()
                    .await
                    .unwrap_or_else(|_| Update::Done(Err("传输线程已退出".into())));
                let done = matches!(update, Update::Done(_));
                if this
                    .update(cx, |h, cx| {
                        let state = &mut h.disks.nas;
                        match update {
                            Update::Copying(p) => {
                                if let Some(task) = &mut state.transfer {
                                    task.progress = p;
                                }
                            }
                            Update::Done(result) => {
                                state.transfer = None;
                                state.outcome = Some(match result {
                                    Ok(p) => {
                                        state.selected.clear();
                                        state.last_directory = local.clone();
                                        Ok(format!(
                                            "{label}完成 · {} 个文件 · {} · {:.1} 秒",
                                            p.files,
                                            size_label(p.bytes),
                                            started.elapsed().as_secs_f32()
                                        ))
                                    }
                                    Err(e) => Err(format!("{e} · 已完成的项目保留")),
                                });
                                if upload {
                                    let next = state.location.clone();
                                    h.nas_go(next, false, cx);
                                }
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                    || done
                {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn nas_task_bar(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.disks.nas;
        let Some(task) = &state.transfer else {
            return status_bar().child(text("正在选择文件或目录…", 13., TEAL));
        };
        let p = task.progress;
        let speed = (p.bytes as f64 / task.started.elapsed().as_secs_f64().max(0.1)) as u64;
        let stage = if p.scanning { " · 扫描中" } else { "" };
        let caption = format!(
            "NAS {}{} · {}/{} 个文件 · {} / {} · {}/s",
            task.label,
            stage,
            p.files,
            p.total_files,
            size_label(p.bytes),
            size_label(p.total_bytes),
            size_label(speed)
        );
        let mut bar = status_bar().child(text(caption, 13., TEAL).flex_1().min_w_0().truncate());
        if self.page != 3 || self.disks.view != DiskView::Nas {
            bar = bar.child(button("return-nas", "查看", cx, |h, _, cx| {
                if h.page != 3 {
                    h.navigate(3, cx);
                }
                h.display_disk_view(DiskView::Nas, cx);
            }));
        }
        if task.stop.load(Ordering::Relaxed) {
            bar.child(text("取消中…", 13., QUIET))
        } else {
            let stop = task.stop.clone();
            bar.child(button("stop-nas", "取消", cx, move |_, _, _| {
                stop.store(true, Ordering::Relaxed)
            }))
        }
    }
}
