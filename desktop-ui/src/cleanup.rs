//! Execute an explicitly confirmed selection in a worker. Recycling and
//! permanent deletion are separate paths. Neither falls back to the other.
use crate::usage::{self, CacheKind, Entry};
use std::{
    env,
    ffi::OsStr,
    fs::{self, File},
    path::{Component, Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

type Check<T> = Result<T, &'static str>;
const CHANGED: &str = "内容或位置已变化，请重新扫描";
const UNSAFE: &str = "位置受保护或不在清理范围";
const BUSY: &str = "文件正在使用或无法独占访问";
const DENIED: &str = "没有足够权限，未修改文件权限";
const UNSUPPORTED: &str = "统计不完整或项目不支持此操作";
const FAILED: &str = "系统拒绝回收，未改为永久删除";
const PARTIAL: &str = "删除未完成，部分内容可能已移除，请重新扫描";
const CANCELLED: &str = "已取消";

fn home_dir() -> Option<PathBuf> {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

#[cfg(target_os = "linux")]
pub(crate) fn same_mount(home: &Path, path: &Path) -> bool {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    // st_dev alone cannot distinguish two bind mounts of the same volume.
    fn mount_id(path: &Path) -> Option<u64> {
        const O_PATH: i32 = 0o10000000;
        const O_NOFOLLOW: i32 = 0o400000;
        let file = File::options()
            .read(true)
            .custom_flags(O_PATH | O_NOFOLLOW)
            .open(path)
            .ok()?;
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).ok()?;
        info.lines()
            .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
    }
    mount_id(home).is_some_and(|id| mount_id(path) == Some(id))
}

fn protected_name(component: &OsStr) -> bool {
    // Compare protected names case-insensitively on both platforms. Reject
    // alternate streams, trailing Windows aliases and shell namespace paths.
    let Some(name) = component.to_str() else {
        return true;
    };
    if name.is_empty()
        || name.chars().any(char::is_control)
        || cfg!(windows) && (name.ends_with([' ', '.']) || name.contains([':', '*', '?']))
    {
        return true;
    }
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".ssh"
            | ".gnupg"
            | ".pki"
            | ".git"
            | ".hg"
            | ".svn"
            | ".password-store"
            | ".receipts"
            | ".venv"
            | "venv"
            | "site-packages"
            | "conda-meta"
            | "cargo.toml"
            | "pyvenv.cfg"
            | "pyproject.toml"
            | "package.json"
            | "portable.flag"
            | ".kube"
            | ".aws"
            | ".azure"
            | ".docker"
            | "device.key"
            | "device.der"
            | "peer.der"
            | "devices.json"
            | "authorized_keys"
            | "ntuser.dat"
            | "lanhub-tray.exe"
            | "lanhub-worker.exe"
            | "lanhub-agent.exe"
            | "lanhub-tray"
            | "lanhub-worker"
    )
}

fn protected(home: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(home) else {
        return true;
    };
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(name) if !protected_name(name)))
    {
        return true;
    }
    let normalized = relative
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    [
        "library/application support",
        "library/keychains",
        "library/containers",
        "library/group containers",
        "library/mail",
        "library/messages",
        "library/preferences",
        ".trash",
        ".config",
        ".local/bin",
        ".local/share",
        ".local/state",
        ".cache/lanhub",
        ".cargo/bin",
        ".rustup",
        "appdata/roaming",
        "appdata/locallow",
        "appdata/local/lanhub",
        "appdata/local/microsoft",
        "appdata/local/packages",
        ".dotfiles",
        ".vscode/extensions",
    ]
    .iter()
    .any(|prefix| {
        normalized == *prefix
            || normalized
                .strip_prefix(prefix)
                .is_some_and(|tail| tail.starts_with('/'))
    })
}

fn protects_runtime(path: &Path) -> bool {
    if let Ok(executable) = env::current_exe() {
        if executable.starts_with(path) {
            return true;
        }
        if let Some(ui) = executable.parent()
            && ui.file_name().is_some_and(|name| name == "ui")
            && let Some(app) = ui.parent()
            && path.starts_with(app)
        {
            return true;
        }
    }
    env::var_os("LANHUB_HOME")
        .map(PathBuf::from)
        .is_some_and(|app| app.is_absolute() && (path.starts_with(&app) || app.starts_with(path)))
}

/// Cheap menu availability check. Filesystem checks run on the worker.
pub fn selectable(home: &Path, entry: &Entry) -> bool {
    home.is_absolute()
        && home.parent().is_some()
        && complete(entry)
        && !entry.path.ends_with(".cargo-lock")
        && !protected(home, &entry.path)
}

fn complete(entry: &Entry) -> bool {
    entry.errors == 0
        && entry.skipped == 0
        && !entry.approximate
        && if entry.is_dir {
            entry.dirs > 0
        } else {
            entry.files == 1 && entry.dirs == 0 && entry.kind == CacheKind::None
        }
}

/// Cargo's target tree may include deliverables. Keep it recycle-only.
pub fn can_purge(entry: &Entry) -> bool {
    complete(entry)
        && entry.kind != CacheKind::CargoBuild
        && !entry.path.iter().any(|s| s.eq_ignore_ascii_case("target"))
}

fn eligible(entry: &Entry, permanent: bool) -> bool {
    if permanent {
        can_purge(entry)
    } else {
        complete(entry)
    }
}

fn allowed_cache(home: &Path, entry: &Entry) -> bool {
    let Ok(rel) = entry.path.strip_prefix(home) else {
        return false;
    };
    if !entry.is_dir {
        return false;
    }
    match entry.kind {
        CacheKind::Bytecode => rel.ends_with("__pycache__"),
        CacheKind::CargoBuild => {
            rel.ends_with("target")
                && entry.path.parent().is_some_and(|p| {
                    p.join("Cargo.toml")
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file())
                })
                && entry
                    .path
                    .join(".rustc_info.json")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file())
        }
        CacheKind::CargoRegistry => rel == Path::new(".cargo/registry/cache"),
        CacheKind::Thumbnails => rel == Path::new(".cache/thumbnails"),
        CacheKind::Shaders => {
            rel.parent() == Some(Path::new(".cache"))
                && matches!(
                    rel.file_name().and_then(|s| s.to_str()),
                    Some("mesa_shader_cache" | "mesa_shader_cache_db" | "mesa_shader_cache_sf")
                )
        }
        CacheKind::Pip => {
            rel.parent().is_some_and(|p| {
                p == Path::new(".cache/pip") || p == Path::new("AppData/Local/pip/Cache")
            }) && matches!(
                rel.file_name().and_then(|s| s.to_str()),
                Some("wheels" | "http" | "http-v2")
            )
        }
        _ => false,
    }
}

fn check_cancel(cancel: &AtomicBool) -> Check<()> {
    if cancel.load(Relaxed) {
        Err(CANCELLED)
    } else {
        Ok(())
    }
}

fn hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|c| c.is_ascii_hexdigit())
}

// Unix unlink permission belongs to the containing directory. Check all
// directories before deleting any files, including siblings of a locked tree.
#[cfg(target_os = "linux")]
fn writable_directory(path: &Path) -> Check<()> {
    use rustix::fs::{Access, access};
    access(path, Access::WRITE_OK | Access::EXEC_OK).map_err(|_| DENIED)
}

#[cfg(target_os = "macos")]
fn writable_directory(path: &Path) -> Check<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|_| UNSAFE)?;
    // SAFETY: name is a valid NUL-terminated path for the duration of access.
    if unsafe { libc::access(name.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
        return Err(DENIED);
    }
    Ok(())
}

fn check_access(path: &Path, dir: bool) -> Check<()> {
    #[cfg(unix)]
    if dir {
        writable_directory(path)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let meta = path.symlink_metadata().map_err(|_| CHANGED)?;
        if meta.is_dir() != dir || meta.file_attributes() & (0x400 | 0x1000 | 0x1) != 0 {
            return Err(DENIED);
        }
    }
    Ok(())
}

fn check_layout(entry: &Entry, parent: &Path, name: &str, dir: bool) -> Check<()> {
    let depth = parent
        .strip_prefix(&entry.path)
        .map_err(|_| UNSAFE)?
        .components()
        .count()
        + 1;
    let ext = Path::new(name).extension().and_then(|s| s.to_str());
    // Limit removal to known layouts. A PNG in an arbitrary subfolder
    // of thumbnails, for example, may be a user's original image.
    let expected = match entry.kind {
        CacheKind::Bytecode => !dir && ext == Some("pyc"),
        CacheKind::Thumbnails => match (depth, dir) {
            (1, true) => matches!(name, "normal" | "large" | "x-large" | "xx-large" | "fail"),
            (2, true) => parent.ends_with("fail"),
            (2 | 3, false) => name.strip_suffix(".png").is_some_and(|s| hex(s, 32)),
            _ => false,
        },
        CacheKind::CargoRegistry => match (depth, dir) {
            (1, true) => name
                .rsplit_once('-')
                .is_some_and(|(host, id)| !host.is_empty() && hex(id, 16)),
            (2, false) => ext == Some("crate"),
            _ => false,
        },
        CacheKind::Pip if entry.path.ends_with("wheels") => match (depth, dir) {
            (1..=3, true) => hex(name, 2),
            (4, true) => hex(name, 50) || hex(name, 58),
            (5, false) => ext == Some("whl") || name == "origin.json",
            _ => false,
        },
        CacheKind::Pip => match (depth, dir) {
            (1..=5, true) => hex(name, 1),
            (6, false) => hex(name.strip_suffix(".body").unwrap_or(name), 56),
            _ => false,
        },
        CacheKind::Shaders => match (depth, dir) {
            (1, true) => {
                hex(name, 2)
                    || name
                        .strip_prefix("part")
                        .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
            }
            (1 | 2, false) => {
                hex(name, 38) || matches!(name, "index" | "mesa_cache.db" | "mesa_cache.idx")
            }
            _ => false,
        },
        CacheKind::CargoBuild if depth == 1 => {
            if dir {
                matches!(
                    name,
                    "debug"
                        | "release"
                        | "tmp"
                        | "doc"
                        | "package"
                        | "x86_64-pc-windows-msvc"
                        | "x86_64-pc-windows-gnu"
                        | "x86_64-unknown-linux-gnu"
                )
            } else {
                matches!(name, ".rustc_info.json" | "CACHEDIR.TAG" | ".cargo-lock")
            }
        }
        CacheKind::CargoBuild | CacheKind::None => true,
    };
    if !expected {
        return Err(UNSUPPORTED);
    }
    Ok(())
}

fn build_lock(path: &Path) -> Check<File> {
    let mut options = File::options();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(target_os = "macos")]
        options.custom_flags(libc::O_NOFOLLOW_ANY | libc::O_NONBLOCK);
        #[cfg(target_os = "linux")]
        {
            const O_NOFOLLOW: i32 = 0o400000;
            const O_NONBLOCK: i32 = 0o4000;
            options.custom_flags(O_NOFOLLOW | O_NONBLOCK);
        }
    }
    let file = options.open(path).map_err(|_| BUSY)?;
    file.try_lock().map_err(|_| BUSY)?;
    Ok(file)
}

// Reuse the scanner's traversal boundaries, cancellation and metadata digest.
// Keep any Cargo locks alive through the actual filesystem operation.
fn inspect_tree(
    home: &Path,
    entry: &Entry,
    permanent: bool,
    cancel: &AtomicBool,
) -> Check<Vec<File>> {
    if entry.kind != CacheKind::None && !allowed_cache(home, entry) {
        return Err(UNSUPPORTED);
    }
    let locks = Mutex::new(Vec::new());
    let reason = OnceLock::<&'static str>::new();
    let inspect = |parent: &Path, name: &OsStr, dir: bool| -> Check<()> {
        if let Some(&error) = reason.get() {
            return Err(error);
        }
        if protected_name(name) || permanent && name.eq_ignore_ascii_case("target") {
            return Err(UNSAFE);
        }
        let name = name.to_str().ok_or(UNSAFE)?;
        if dir || cfg!(windows) {
            let path = parent.join(name);
            if dir && protected(home, &path) {
                return Err(UNSAFE);
            }
            check_access(&path, dir)?;
        }
        if entry.kind != CacheKind::None {
            check_layout(entry, parent, name, dir)?;
        }
        if !dir && name == ".cargo-lock" {
            let lock = build_lock(&parent.join(name))?;
            locks.lock().map_err(|_| BUSY)?.push(lock);
        }
        Ok(())
    };
    let result = usage::scan_checked(&entry.path, cancel, &|parent, name, dir, _| {
        inspect(parent, name, dir).map_err(|error| {
            let _ = reason.set(error);
            std::io::Error::other(error)
        })
    });
    check_cancel(cancel)?;
    if let Some(error) = reason.into_inner() {
        return Err(error);
    }
    let summary = result.map_err(|_| CHANGED)?;
    if summary.progress.skipped != 0 {
        return Err("目录含链接、挂载点或其他跳过的项目，未清理");
    }
    if !entry.matches_tree(&summary) {
        return Err(CHANGED);
    }
    locks.into_inner().map_err(|_| BUSY)
}

#[cfg(target_os = "linux")]
fn recycle(path: &Path) -> Check<()> {
    use std::process::{Command, Stdio};
    let status = Command::new("/usr/bin/gio")
        .args(["trash", "--"])
        .arg(path)
        .env_remove("LANHUB_TOKEN")
        .env_remove("LANHUB_PORT")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|_| FAILED)?;
    if !status.success() {
        return Err(FAILED);
    }
    Ok(())
}

#[cfg(windows)]
fn recycle(path: &Path) -> Check<()> {
    recycling::send(path).map_err(|_| FAILED)
}

fn process(home: &Path, entry: &Entry, permanent: bool, cancel: &AtomicBool) -> Check<()> {
    process_with(home, entry, permanent, cancel, recycle)
}

fn process_with(
    home: &Path,
    entry: &Entry,
    permanent: bool,
    cancel: &AtomicBool,
    recycle_item: impl FnOnce(&Path) -> Check<()>,
) -> Check<()> {
    check_cancel(cancel)?;
    if !eligible(entry, permanent) {
        return Err(UNSUPPORTED);
    }
    if !selectable(home, entry) || protects_runtime(&entry.path) {
        return Err(UNSAFE);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        if home.metadata().map_err(|_| UNSAFE)?.dev()
            != entry.path.symlink_metadata().map_err(|_| UNSAFE)?.dev()
        {
            return Err(UNSAFE);
        }
    }
    if !entry.unchanged() {
        return Err(CHANGED);
    }
    #[cfg(target_os = "linux")]
    if !same_mount(home, &entry.path) {
        return Err(UNSAFE);
    }
    #[cfg(unix)]
    writable_directory(entry.path.parent().ok_or(UNSAFE)?)?;
    check_access(&entry.path, entry.is_dir)?;
    let _locks = if entry.is_dir {
        let locks = inspect_tree(home, entry, permanent, cancel)?;
        if !entry.unchanged() {
            return Err(CHANGED);
        }
        locks
    } else {
        Vec::new()
    };
    check_cancel(cancel)?;
    if permanent {
        if entry.is_dir {
            fs::remove_dir_all(&entry.path).map_err(|_| PARTIAL)?;
        } else {
            fs::remove_file(&entry.path).map_err(|_| "文件删除失败，请检查权限或占用")?;
        }
    } else {
        recycle_item(&entry.path)?;
        if !matches!(entry.path.symlink_metadata(), Err(ref e) if e.kind()==std::io::ErrorKind::NotFound)
        {
            return Err("系统未确认回收成功，请重新扫描");
        }
    }
    Ok(())
}

pub fn run(home: &Path, entries: &[Entry], permanent: bool, cancel: &AtomicBool) -> String {
    if entries.is_empty() {
        return "未选择清理项目".into();
    }
    if entries
        .iter()
        .any(|e| !eligible(e, permanent) || !selectable(home, e) || protects_runtime(&e.path))
    {
        return "包含不可清理或仅可回收的项目，未执行清理".into();
    }
    if home.parent().is_none()
        || home_dir().as_deref() != Some(home)
        || usage::check_local(home).is_err()
        || !home.is_dir()
    {
        return "无法确认本机用户主目录，未执行清理".into();
    }
    let mut paths: Vec<_> = entries.iter().map(|entry| &entry.path).collect();
    paths.sort_unstable();
    if paths.windows(2).any(|pair| pair[1].starts_with(pair[0])) {
        return "所选路径重复或互相包含，请重新选择".into();
    }
    let mut done = 0;
    let mut failed = 0;
    let mut reason = "";
    for entry in entries {
        match process(home, entry, permanent, cancel) {
            Ok(()) => done += 1,
            Err(CANCELLED) => break,
            Err(error) => {
                failed += 1;
                if reason.is_empty() || error == PARTIAL {
                    reason = error;
                }
            }
        }
    }
    let remaining = entries.len() - done - failed;
    let mut status = if permanent {
        format!("已永久删除 {done} 项")
    } else {
        format!("已移入回收站 {done} 项")
    };
    if failed > 0 {
        status.push_str(&format!("，未完成 {failed} 项。{reason}"));
    }
    if remaining > 0 {
        status.push_str(&format!("。已取消，剩余 {remaining} 项未处理"));
    }
    if !permanent && done > 0 {
        status.push_str("。移入回收站不释放空间，确认无误后再手动清空");
    }
    status
}

#[cfg(windows)]
mod recycling {
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering::Relaxed},
        },
    };
    use windows::Win32::{
        Foundation::E_ABORT,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Shell::{
            FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING, FOFX_EARLYFAILURE,
            FOFX_RECYCLEONDELETE, FileOperation, IFileOperation, IFileOperationProgressSink,
            IFileOperationProgressSink_Impl, IShellItem, SHCreateItemFromParsingName,
            TSF_DELETE_RECYCLE_IF_POSSIBLE,
        },
    };
    use windows_core::{Error, HRESULT, HSTRING, PCWSTR, Ref, Result, implement};

    #[implement(IFileOperationProgressSink)]
    struct RecycleOnly {
        completed: Arc<AtomicBool>,
    }

    fn refuse() -> Result<()> {
        Err(Error::from_hresult(E_ABORT))
    }
    fn require_recycle(flags: u32) -> Result<()> {
        if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            refuse()
        } else {
            Ok(())
        }
    }

    #[allow(non_snake_case)]
    impl IFileOperationProgressSink_Impl for RecycleOnly_Impl {
        // The shell reevaluates recycling for each item. Veto a fallback
        // delete before it executes, even if the drive's policy changes.
        fn PreDeleteItem(&self, flags: u32, _: Ref<IShellItem>) -> Result<()> {
            require_recycle(flags)
        }
        fn PostDeleteItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            result: HRESULT,
            new_item: Ref<IShellItem>,
        ) -> Result<()> {
            result.ok()?;
            if new_item.is_null() {
                return refuse();
            }
            self.completed.store(true, Relaxed);
            Ok(())
        }
        fn StartOperations(&self) -> Result<()> {
            Ok(())
        }
        fn FinishOperations(&self, hr: HRESULT) -> Result<()> {
            hr.ok()
        }
        fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> {
            Ok(())
        }
        fn ResetTimer(&self) -> Result<()> {
            Ok(())
        }
        fn PauseTimer(&self) -> Result<()> {
            Ok(())
        }
        fn ResumeTimer(&self) -> Result<()> {
            Ok(())
        }
        fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
            refuse()
        }
        fn PostRenameItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            refuse()
        }
        fn PreMoveItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> Result<()> {
            refuse()
        }
        fn PostMoveItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            refuse()
        }
        fn PreCopyItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> Result<()> {
            refuse()
        }
        fn PostCopyItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            refuse()
        }
        fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
            refuse()
        }
        fn PostNewItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: &PCWSTR,
            _: u32,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            refuse()
        }
    }

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: Created only after a successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() }
        }
    }

    pub(super) fn send(path: &Path) -> Result<()> {
        let completed = Arc::new(AtomicBool::new(false));
        let path = HSTRING::from(path.as_os_str());
        // SAFETY: The worker owns its STA and drops all COM references
        // before the apartment guard. The shell borrows a valid wide path.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
            let _apartment = Apartment;
            let op: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
            op.SetOperationFlags(
                FOFX_RECYCLEONDELETE
                    | FOF_WANTNUKEWARNING
                    | FOF_NOERRORUI
                    | FOFX_EARLYFAILURE
                    | FOF_SILENT,
            )?;
            let item: IShellItem = SHCreateItemFromParsingName(&path, None)?;
            let guard: IFileOperationProgressSink = RecycleOnly {
                completed: completed.clone(),
            }
            .into();
            op.DeleteItem(&item, &guard)?;
            op.PerformOperations()?;
            if op.GetAnyOperationsAborted()?.as_bool() || !completed.load(Relaxed) {
                return refuse();
            }
        }
        Ok(())
    }

    #[test]
    fn rejects_shell_fallback() {
        assert!(require_recycle(0).is_err());
        assert!(require_recycle(TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32).is_ok());
    }
}

#[cfg(target_os = "macos")]
fn recycle(path: &Path) -> Check<()> {
    use objc2_foundation::{NSFileManager, NSURL};
    let url = NSURL::from_file_path(path).ok_or(FAILED)?;
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|_| FAILED)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Temp {
            let mut bytes = [0u8; 8];
            getrandom::getrandom(&mut bytes).unwrap();
            let nonce = u64::from_ne_bytes(bytes);
            let p = (if cfg!(target_os = "macos") {
                env::temp_dir().canonicalize().unwrap()
            } else {
                env::temp_dir()
            })
            .join(format!("lanhub-cleanup-{}-{nonce}", std::process::id()));
            fs::create_dir(&p).unwrap();
            Self(p)
        }
        fn cache(&self) -> Entry {
            let p = self.0.join("__pycache__");
            fs::create_dir(&p).unwrap();
            fs::write(p.join("test.pyc"), vec![0; 8192]).unwrap();
            usage::scan(&self.0, &AtomicBool::new(false), |_| {})
                .unwrap()
                .caches
                .remove(0)
        }

        fn item(&self, name: &str) -> Entry {
            usage::scan(&self.0, &AtomicBool::new(false), |_| {})
                .unwrap()
                .children
                .into_iter()
                .find(|entry| entry.path == self.0.join(name))
                .unwrap()
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn confirmed_cache_removal_and_cancellation() {
        let home = Temp::new();
        let cache = home.cache();
        let flag = AtomicBool::new(true);
        assert_eq!(process(&home.0, &cache, true, &flag), Err(CANCELLED));
        assert!(cache.path.exists());
        flag.store(false, Relaxed);
        process(&home.0, &cache, true, &flag).unwrap();
        assert!(!cache.path.exists());
    }

    #[test]
    fn ordinary_files_and_complete_trees_can_be_deleted_independently() {
        let home = Temp::new();
        let flag = AtomicBool::new(false);
        let tree = home.0.join("普通 目录");
        let keep = home.0.join("keep");
        fs::create_dir_all(tree.join("sub/empty")).unwrap();
        fs::write(tree.join("sub/data"), b"nested").unwrap();
        fs::write(home.0.join("file"), b"single").unwrap();
        fs::write(&keep, b"unselected").unwrap();
        let dir = home.item("普通 目录");
        let file = home.item("file");
        for entry in [&dir, &file] {
            assert_eq!(entry.kind, CacheKind::None);
            assert!(selectable(&home.0, entry));
            assert!(can_purge(entry));
            assert_eq!(
                process(&home.0, entry, true, &AtomicBool::new(true)),
                Err(CANCELLED)
            );
            assert!(entry.path.exists());
        }
        process(&home.0, &dir, true, &flag).unwrap();
        assert!(!tree.exists());
        assert!(file.path.exists());
        process(&home.0, &file, true, &flag).unwrap();
        assert!(!file.path.exists());
        assert_eq!(fs::read(keep).unwrap(), b"unselected");
    }

    #[test]
    fn recycle_is_one_operation_and_refusal_never_deletes() {
        let home = Temp::new();
        let flag = AtomicBool::new(false);
        let tree = home.0.join("folder");
        fs::create_dir_all(tree.join("child")).unwrap();
        fs::write(tree.join("child/data"), b"nested").unwrap();
        let entry = home.item("folder");
        assert_eq!(
            process_with(&home.0, &entry, false, &flag, |_| Err(FAILED)),
            Err(FAILED)
        );
        assert_eq!(fs::read(tree.join("child/data")).unwrap(), b"nested");
        let bin = home.0.join("test-bin");
        process_with(&home.0, &entry, false, &flag, |path| {
            assert_eq!(path, tree);
            fs::rename(path, &bin).map_err(|_| FAILED)
        })
        .unwrap();
        assert!(!tree.exists());
        assert_eq!(fs::read(bin.join("child/data")).unwrap(), b"nested");
    }

    #[test]
    fn nested_guards_apply_to_both_actions() {
        let flag = AtomicBool::new(false);
        for name in [
            ".ssh",
            ".GiT",
            "venv",
            "Cargo.toml",
            "device.key",
            "portable.flag",
        ] {
            let home = Temp::new();
            let path = home.0.join("tree/nested").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"important").unwrap();
            let entry = home.item("tree");
            for permanent in [false, true] {
                let result = process_with(&home.0, &entry, permanent, &flag, |_| {
                    panic!("unverified recycle")
                });
                assert_eq!(result, Err(UNSAFE), "{name}");
                assert!(path.exists());
            }
        }
    }

    #[test]
    fn incomplete_or_renamed_nested_content_blocks_cleanup() {
        let home = Temp::new();
        let flag = AtomicBool::new(false);
        let nested = home.0.join("tree/child");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("old"), b"data").unwrap();
        let entry = home.item("tree");
        let mut incomplete = entry.clone();
        incomplete.errors = 1;
        assert!(!selectable(&home.0, &incomplete));
        assert_eq!(process(&home.0, &incomplete, true, &flag), Err(UNSUPPORTED));
        fs::rename(nested.join("old"), nested.join("new")).unwrap();
        assert_eq!(process(&home.0, &entry, true, &flag), Err(CHANGED));
        assert_eq!(fs::read(nested.join("new")).unwrap(), b"data");
    }

    #[test]
    fn measured_folder_including_empty_subdirectories_matches_full_scan() {
        let home = Temp::new();
        let flag = AtomicBool::new(false);
        let path = home.0.join("folder");
        for i in 0..16 {
            let child = path.join(i.to_string());
            fs::create_dir_all(child.join("nested/empty")).unwrap();
            fs::write(child.join("data"), b"same").unwrap();
        }
        let mut entry = usage::shallow(&home.0).unwrap().children.remove(0);
        assert!(inspect_tree(&home.0, &entry, true, &flag).is_err());
        entry.measure(&usage::scan(&path, &flag, |_| {}).unwrap());
        assert_eq!(entry, home.item("folder"));
        process(&home.0, &entry, true, &flag).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn enclosing_directory_cannot_bypass_application_and_build_guards() {
        let home = Temp::new();
        let flag = AtomicBool::new(false);
        for (name, nested) in [(".local", "share"), ("bundle", "target")] {
            let path = home.0.join(name).join(nested);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("data"), b"keep").unwrap();
            let entry = home.item(name);
            assert_eq!(process(&home.0, &entry, true, &flag), Err(UNSAFE));
            assert_eq!(fs::read(path.join("data")).unwrap(), b"keep");
        }
    }

    #[cfg(unix)]
    #[test]
    fn denied_subdirectory_blocks_deletion_of_siblings() {
        use std::os::unix::fs::PermissionsExt;
        let home = Temp::new();
        let tree = home.0.join("tree");
        let locked = tree.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(locked.join("data"), b"keep").unwrap();
        fs::write(tree.join("sibling"), b"keep").unwrap();
        let saved = locked.metadata().unwrap().permissions();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        // A privileged test runner can still have write access to mode 0555.
        if writable_directory(&locked).is_err() {
            let entry = home.item("tree");
            assert_eq!(
                process(&home.0, &entry, true, &AtomicBool::new(false)),
                Err(DENIED)
            );
            assert!(tree.join("sibling").exists());
            assert!(locked.join("data").exists());
        }
        fs::set_permissions(locked, saved).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn descendant_symlink_makes_entire_folder_unsafe() {
        let home = Temp::new();
        let flag = AtomicBool::new(false);
        let tree = home.0.join("folder");
        fs::create_dir(&tree).unwrap();
        fs::write(home.0.join("keep"), b"safe").unwrap();
        std::os::unix::fs::symlink(home.0.join("keep"), tree.join("link")).unwrap();
        let entry = home.item("folder");
        assert!(!selectable(&home.0, &entry));
        assert!(process(&home.0, &entry, true, &flag).is_err());
        assert!(tree.join("link").is_symlink());
        assert_eq!(fs::read(home.0.join("keep")).unwrap(), b"safe");
    }

    #[test]
    fn changed_files_and_wrong_roots_are_refused() {
        let home = Temp::new();
        let other = Temp::new();
        let cache = home.cache();
        let flag = AtomicBool::new(false);
        assert_eq!(process(&other.0, &cache, true, &flag), Err(UNSAFE));
        assert!(protected(&home.0, &home.0));
        assert!(protected(&home.0, &home.0.join(".ssh/id_rsa")));
        assert!(protected(
            &home.0,
            &home.0.join("AppData/Local/LANHub/desktop")
        ));
        assert!(protected(&home.0, &home.0.join("a/../b")));
        let file = usage::scan(&home.0, &flag, |_| {})
            .unwrap()
            .largest
            .remove(0);
        fs::write(&file.path, b"changed").unwrap();
        assert_eq!(process(&home.0, &file, true, &flag), Err(CHANGED));
        assert_eq!(process(&home.0, &file, false, &flag), Err(CHANGED));
        assert_eq!(process(&home.0, &cache, true, &flag), Err(CHANGED));
        assert!(file.path.exists());
    }

    #[test]
    fn protects_unexpected_content_in_build_folders() {
        let home = Temp::new();
        let target = home.0.join("target");
        fs::create_dir(&target).unwrap();
        fs::write(home.0.join("Cargo.toml"), b"").unwrap();
        fs::write(target.join(".rustc_info.json"), b"{}").unwrap();
        fs::write(target.join("delivery.zip"), vec![0; 8192]).unwrap();
        let flag = AtomicBool::new(false);
        let cache = usage::scan(&home.0, &flag, |_| {})
            .unwrap()
            .caches
            .remove(0);
        assert_eq!(process(&home.0, &cache, true, &flag), Err(UNSUPPORTED));
        assert!(target.join("delivery.zip").exists());
    }

    #[test]
    fn hard_links_count_once_and_unverified_totals_never_authorize_cleanup() {
        let home = Temp::new();
        let cache = home.cache();
        fs::hard_link(cache.path.join("test.pyc"), cache.path.join("alias.pyc")).unwrap();
        let flag = AtomicBool::new(false);
        let mut entry = usage::scan(&home.0, &flag, |_| {})
            .unwrap()
            .caches
            .remove(0);
        assert_eq!(entry.files, 1);
        assert!(!selectable(&home.0, &entry));
        assert!(inspect_tree(&home.0, &entry, true, &flag).is_err());
        entry.approximate = true;
        assert!(!can_purge(&entry));
        for permanent in [false, true] {
            assert_eq!(process(&home.0, &entry, permanent, &flag), Err(UNSUPPORTED));
        }
        assert!(cache.path.join("test.pyc").exists());
    }

    #[test]
    fn unexpected_pictures_are_not_thumbnails() {
        let home = Temp::new();
        let cache = home.0.join(".cache/thumbnails/normal");
        fs::create_dir_all(&cache).unwrap();
        let pic = cache.join("family.png");
        fs::write(&pic, vec![0; 8192]).unwrap();
        let flag = AtomicBool::new(false);
        let scan = || {
            usage::scan(&home.0, &flag, |_| {})
                .unwrap()
                .caches
                .remove(0)
        };
        assert_eq!(process(&home.0, &scan(), true, &flag), Err(UNSUPPORTED));
        assert!(pic.exists());
        fs::rename(pic, cache.join("0123456789abcdef0123456789abcdef.png")).unwrap();
        assert!(inspect_tree(&home.0, &scan(), true, &flag).is_ok());
    }

    #[test]
    fn build_subtrees_with_deliverables_are_recycle_only() {
        let home = Temp::new();
        let target = home.0.join("target");
        fs::create_dir_all(target.join("release")).unwrap();
        fs::write(home.0.join("Cargo.toml"), b"").unwrap();
        fs::write(target.join(".rustc_info.json"), b"{}").unwrap();
        let report = target.join("release/report.xlsx");
        fs::write(&report, vec![1; 8192]).unwrap();
        let flag = AtomicBool::new(false);
        let entry = usage::scan(&home.0, &flag, |_| {})
            .unwrap()
            .caches
            .remove(0);
        assert_eq!(entry.kind, CacheKind::CargoBuild);
        assert!(!can_purge(&entry));
        assert!(allowed_cache(&home.0, &entry));
        assert!(inspect_tree(&home.0, &entry, false, &flag).is_ok());
        assert_eq!(process(&home.0, &entry, true, &flag), Err(UNSUPPORTED));
        assert!(report.exists());
    }

    #[test]
    fn active_cargo_build_is_preserved() {
        let home = Temp::new();
        let target = home.0.join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(home.0.join("Cargo.toml"), b"").unwrap();
        fs::write(target.join(".rustc_info.json"), b"{}").unwrap();
        let blob = target.join("debug/artifact");
        fs::write(&blob, vec![1; 8192]).unwrap();
        let lock = File::create(target.join("debug/.cargo-lock")).unwrap();
        lock.try_lock().unwrap();
        let flag = AtomicBool::new(false);
        let entry = usage::scan(&home.0, &flag, |_| {})
            .unwrap()
            .caches
            .remove(0);
        assert_eq!(process(&home.0, &entry, true, &flag), Err(UNSUPPORTED));
        assert_eq!(process(&home.0, &entry, false, &flag), Err(BUSY));
        assert!(blob.exists());
        drop(lock);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_substitution_with_symlink() {
        let home = Temp::new();
        let cache = home.cache();
        let keep = home.0.join("keep");
        fs::rename(&cache.path, &keep).unwrap();
        std::os::unix::fs::symlink(&keep, &cache.path).unwrap();
        assert_eq!(
            process(&home.0, &cache, true, &AtomicBool::new(false)),
            Err(CHANGED)
        );
        assert!(keep.join("test.pyc").exists());
    }
}
