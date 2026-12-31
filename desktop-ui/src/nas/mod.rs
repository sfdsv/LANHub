//! Browser for OS-mounted SMB shares. Inventory reads never open a saved
//! bookmark. Only explicit folder navigation touches the remote filesystem.
use super::*;
use anyhow::{Context as _, Result, ensure};
use gpui::{NavigationDirection, PathPromptOptions};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

mod engine;
mod inventory;
mod transfer;
mod view;
use inventory::Share;
use transfer::Transfer;

#[derive(Clone, Debug, Eq, PartialEq)]
struct Location {
    share: Share,
    relative: PathBuf,
    offset: usize,
}

impl Location {
    fn label(&self) -> String {
        let mut path = self.share.source.clone();
        if !self.relative.as_os_str().is_empty() {
            path.push('/');
            path.push_str(
                &self
                    .relative
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/"),
            );
        }
        path
    }

    fn checked(&self) -> Result<PathBuf> {
        ensure!(
            inventory::still_mounted(&self.share),
            "共享已断开或挂载位置已变，请重新选择"
        );
        let root = self.share.root.as_deref().context("请先挂载共享")?;
        checked_folder(root, &self.relative)
    }
}

// Resolve each component without following links to a different tree.
fn checked_folder(root: &Path, relative: &Path) -> Result<PathBuf> {
    ensure!(root.is_absolute(), "无效的共享根目录");
    let mut path = root.to_owned();
    let check = |p: &Path| -> Result<()> {
        let meta = p
            .symlink_metadata()
            .context("无法访问目录，请检查连接和权限")?;
        ensure!(meta.is_dir() && !link(&meta), "不支持链接或重定向目录");
        Ok(())
    };
    check(&path)?;
    for c in relative.components() {
        let Component::Normal(name) = c else {
            anyhow::bail!("无效的共享子目录")
        };
        path.push(name);
        check(&path)?;
    }
    Ok(path)
}

fn link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

struct Entry {
    name: OsString,
    folder: bool,
}

fn list_dir(location: &Location, cancel: &AtomicBool) -> Result<(Vec<Entry>, usize)> {
    let path = location.checked()?;
    let mut skipped = 0;
    let mut entries = Vec::new();
    for item in fs::read_dir(path).context("无法读取目录，请检查权限")? {
        ensure!(!cancel.load(Ordering::Relaxed), "已取消");
        let item = item.context("读取目录失败")?;
        let kind = item.file_type()?;
        if !(kind.is_file() || kind.is_dir()) {
            skipped += 1;
            continue;
        }
        #[cfg(windows)]
        if link(&item.metadata()?) {
            skipped += 1;
            continue;
        }
        entries.push(Entry {
            name: item.file_name(),
            folder: kind.is_dir(),
        });
    }
    entries.sort_unstable_by(|a, b| b.folder.cmp(&a.folder).then_with(|| a.name.cmp(&b.name)));
    Ok((entries, skipped))
}

#[derive(Default)]
pub(super) struct State {
    shares: Vec<Share>,
    inventory_id: u64,
    loading: bool,
    anchor: usize,
    location: Option<Location>,
    history: crate::navigation::Trail<Option<Location>>,
    reading: Option<Arc<AtomicBool>>,
    error: String,
    entries: Vec<Entry>,
    skipped: usize,
    selected: BTreeSet<usize>,
    workers: Option<usize>,
    picker: bool,
    transfer: Option<Transfer>,
    outcome: Option<Result<String, String>>,
    last_directory: Option<PathBuf>,
}

impl State {
    fn threads(&self) -> usize {
        self.workers.unwrap_or(4)
    }
    fn busy(&self) -> bool {
        self.picker || self.transfer.is_some()
    }
    fn clear_rows(&mut self) {
        if let Some(token) = self.reading.take() {
            token.store(true, Ordering::Relaxed);
        }
        self.error.clear();
        self.entries.clear();
        self.selected.clear();
        self.skipped = 0;
    }

    fn take_inventory(&mut self, shares: Vec<Share>) {
        self.loading = false;
        self.anchor = self.anchor.min(shares.len().saturating_sub(1));
        if self.location.as_ref().is_some_and(|p| {
            !shares
                .iter()
                .any(|s| s.root.is_some() && s.root == p.share.root && s.source == p.share.source)
        }) {
            self.clear_rows();
            self.history.clear();
            self.location = None;
            self.error = "共享已断开，请重新选择。".into();
        }
        self.shares = shares;
    }
}

impl Hub {
    pub(crate) fn refresh_nas_on_focus(&mut self, cx: &mut Context<Self>) {
        if self.page == 3
            && self.modal.is_empty()
            && self.confirm_box.is_none()
            && self.disks.busy.is_empty()
            && !self.nas_busy()
        {
            self.enter_disks(cx);
        }
    }

    pub(super) fn scan_nas(&mut self, cx: &mut Context<Self>) {
        let mounts = self
            .disks
            .rows("mounts")
            .iter()
            .filter(|m| smb(m) && m["nasExtra"] != true)
            .cloned()
            .collect::<Vec<_>>();
        let state = &mut self.disks.nas;
        state.loading = true;
        state.inventory_id = state.inventory_id.wrapping_add(1);
        let id = state.inventory_id;
        let found = cx.background_spawn(async move { inventory::discover(&mounts) });
        cx.spawn(async move |this, cx| {
            let shares = found.await;
            let _ = this.update(cx, |h, cx| {
                let disks = &mut h.disks;
                if disks.nas.inventory_id != id {
                    return;
                }
                let mut added = false;
                // Kernel CIFS mounts are outside the tray's GVfs ownership list.
                // These entries never confer permission to unmount.
                if cfg!(target_os = "linux") && let Some(rows) = disks.status.get_mut("mounts").and_then(Value::as_array_mut) {
                    rows.retain(|m| m["nasExtra"] != true);
                    for item in shares.iter().filter(|s| s.relative.as_os_str().is_empty()) {
                        let Some(root) = &item.root else {continue};
                        if rows.iter().any(|m| smb(m) && m["source"].as_str().is_some_and(|src|
                            src.eq_ignore_ascii_case(&item.source) || src.eq_ignore_ascii_case(&item.uri)
                        )) { continue; }
                        // smb_capacity takes decoded names and performs its own escaping.
                        let target = if root.starts_with("/run/user") {
                            format!("smb:{}",item.source)
                        } else {
                            root.to_string_lossy().into_owned()
                        };
                        rows.push(json!({"source":item.source,"protocol":"smb","owned":false,"target":target,"nasExtra":true}));
                        added |= !disks.volumes.contains_key(&target);
                    }
                }
                disks.nas.take_inventory(shares);
                if added {h.probe_volumes(cx);}
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn show_nas(&mut self, cx: &mut Context<Self>) {
        if self.nas_busy() {
            self.display_disk_view(DiskView::Nas, cx);
            return;
        }
        if self.disks.view == DiskView::Nas && self.disks.nas.location.is_some() {
            self.nas_go(None, true, cx);
        } else {
            self.display_disk_view(DiskView::Nas, cx);
            self.scan_nas(cx);
        }
    }

    pub(super) fn open_live_share(&mut self, entry: &Value, cx: &mut Context<Self>) {
        if self.nas_busy() {
            self.display_disk_view(DiskView::Nas, cx);
            return;
        }
        let source = s(&entry["source"]).replace('\\', "/");
        let target = s(&entry["target"]);
        let mut matches = self.disks.nas.shares.iter().filter(|item| {
            item.root.is_some()
                && item.relative.as_os_str().is_empty()
                && (item.source.eq_ignore_ascii_case(&source) || item.uri == source)
        });
        let share = matches.next().cloned();
        let ambiguous = matches.next().is_some();
        self.display_disk_view(DiskView::Nas, cx);
        if let Some(share) = share.filter(|s| {
            !ambiguous
                || s.root.as_ref().is_some_and(|p| {
                    p.to_string_lossy()
                        .trim_end_matches(['/', '\\'])
                        .eq_ignore_ascii_case(&target)
                })
        }) {
            self.nas_enter(share, cx);
        } else {
            self.nas_go(None, true, cx);
            self.scan_nas(cx);
            self.note = "请选择对应的 NAS 挂载目录。".into();
        }
    }

    fn nas_enter(&mut self, share: Share, cx: &mut Context<Self>) {
        if share.root.is_none() {
            if share.uri.starts_with("smb://") {
                cx.open_url(&share.uri);
                self.note = "在系统文件管理器中打开共享后，返回此页刷新。".into();
            } else {
                self.note = "请先在系统中挂载 SMB 共享。".into();
            }
            return;
        }
        let relative = share.relative.clone();
        self.nas_go(
            Some(Location {
                share,
                relative,
                offset: 0,
            }),
            true,
            cx,
        );
    }

    pub(super) fn nas_navigation(
        &mut self,
        direction: NavigationDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.nas_busy() {
            return true;
        }
        let state = &mut self.disks.nas;
        let Some(next) = state.history.step(state.location.clone(), direction) else {
            return false;
        };
        self.nas_go(next, false, cx);
        true
    }

    fn nas_up(&mut self, cx: &mut Context<Self>) {
        let next = self.disks.nas.location.clone().and_then(|mut loc| {
            loc.offset = 0;
            loc.relative.pop().then_some(loc)
        });
        self.nas_go(next, true, cx);
    }

    fn nas_go(&mut self, next: Option<Location>, remember: bool, cx: &mut Context<Self>) {
        if remember {
            self.branch_navigation();
        }
        self.disks.scroll.set_offset(Default::default());
        let state = &mut self.disks.nas;
        if remember && next != state.location {
            state.history.visit(state.location.take());
        }
        state.clear_rows();
        state.location = next.clone();
        cx.notify();
        let Some(location) = next else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        state.reading = Some(stop.clone());
        let key = stop.clone();
        let task = cx.background_spawn(async move { list_dir(&location, &stop) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |h, cx| {
                let state = &mut h.disks.nas;
                if !state.reading.as_ref().is_some_and(|r| Arc::ptr_eq(r, &key)) {
                    return;
                }
                state.reading = None;
                match result {
                    Ok((entries, skipped)) => {
                        if let Some(loc) = &mut state.location {
                            loc.offset = loc.offset.min(entries.len().saturating_sub(1));
                        }
                        state.entries = entries;
                        state.skipped = skipped;
                    }
                    Err(e) => state.error = format!("{e:#}"),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_confines_paths_to_the_share() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        assert!(checked_folder(&root, Path::new("")).is_ok());
        assert!(checked_folder(&root, Path::new("../")).is_err());
        assert!(checked_folder(&root, &root).is_err());
    }

    #[test]
    #[ignore = "requires an explicitly mounted SMB share"]
    fn verify_live_inventory() {
        let host = std::env::var("LANHUB_TEST_NAS").unwrap();
        let shares = inventory::discover(&[]);
        let active: Vec<_> = shares
            .iter()
            .filter(|s| {
                s.source.starts_with(&format!("//{host}/"))
                    && s.root.is_some()
                    && s.relative.as_os_str().is_empty()
            })
            .collect();
        eprintln!(
            "Visible locations: {}. Matching mounts: {}",
            shares.len(),
            active.len()
        );
        assert!(!active.is_empty());
        assert!(active.iter().all(|s| inventory::still_mounted(s)));
    }
}
