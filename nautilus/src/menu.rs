use crate::ffi::*;
use serde_json::Value;
use std::{
    collections::HashSet,
    ffi::{CStr, CString},
    fs::{self, OpenOptions},
    io::Read,
    os::unix::{
        ffi::OsStrExt,
        fs::{OpenOptionsExt, PermissionsExt},
    },
    panic::catch_unwind,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{Arc, OnceLock},
};

const MAX_CONFIG: u64 = 16 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub(crate) struct Target {
    id: String,
    label: String,
}

fn read_targets(root: &Path) -> Option<Vec<Target>> {
    let binary = fs::metadata(root.join("lanhub-tray")).ok()?;
    if !binary.is_file() || binary.permissions().mode() & 0o111 == 0 {
        return None;
    }
    // Avoid blocking the Nautilus UI on a FIFO, a redirect or an oversized file.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("devices.json"))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_CONFIG {
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_CONFIG + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != meta.len() {
        return None;
    }
    let cfg: Value = serde_json::from_slice(&bytes).ok()?;
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for d in cfg["devices"].as_array()? {
        let id = d["id"].as_str()?;
        if id.len() != 32
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !seen.insert(id)
        {
            return None;
        }
        if d["menu"] != true || d["send"] != true {
            continue;
        }
        let label = d["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| d["host"].as_str())?;
        if label.trim().is_empty() || label.chars().any(|c| c.is_control() || matches!(c,'\u{200b}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')){continue}
        targets.push(Target {
            id: id.into(),
            label: label.into(),
        });
    }
    Some(targets)
}

pub(crate) fn targets(root: &Path) -> Vec<Target> {
    read_targets(root).unwrap_or_default()
}

/// Borrow the path only while the GFile is alive. Reject mixed local/remote
/// selections as a unit, including paths the tray cannot represent as UTF-8.
pub(crate) unsafe fn local_paths(mut files: *mut List) -> Option<Vec<CString>> {
    let mut paths = Vec::new();
    while !files.is_null() {
        // SAFETY: Nautilus supplies a list of borrowed NautilusFileInfo
        // objects. Each call returns one owning reference to a GFile.
        let path = unsafe {
            let file = nautilus_file_info_get_location((*files).data);
            if file.is_null() {
                return None;
            }
            let path = local_path(file);
            g_object_unref(file);
            files = (*files).next;
            path
        };
        paths.push(path?);
    }
    (!paths.is_empty()).then_some(paths)
}

pub(super) unsafe fn local_path(file: Object) -> Option<CString> {
    // SAFETY: the caller holds the GFile until after the path has been copied.
    unsafe {
        if g_file_is_native(file) == 0 || g_file_has_uri_scheme(file, c"file".as_ptr()) == 0 {
            return None;
        }
        let raw = g_file_peek_path(file);
        if raw.is_null() {
            return None;
        }
        let path = CStr::from_ptr(raw);
        Path::new(path.to_str().ok()?)
            .is_absolute()
            .then(|| path.to_owned())
    }
}

struct Action {
    root: PathBuf,
    target: Target,
    paths: Arc<[CString]>,
}

impl Action {
    fn send(&self) {
        // A device may have been renamed or disabled while this menu was open.
        // The Rust worker independently checks the grant at dispatch time.
        if !targets(&self.root).contains(&self.target) {
            return;
        }
        let Ok(exe) = CString::new(self.root.join("lanhub-tray").as_os_str().as_bytes()) else {
            return;
        };
        let Ok(id) = CString::new(self.target.id.as_str()) else {
            return;
        };
        let mut argv = vec![exe.as_ptr(), c"send-id".as_ptr(), id.as_ptr()];
        argv.extend(self.paths.iter().map(|p| p.as_ptr()));
        argv.push(null());
        // SAFETY: argv is NUL-terminated, all strings outlive newv. GIO
        // supervises the child and reaps it without a blocking wait here.
        unsafe {
            let child = g_subprocess_newv(argv.as_ptr(), 0, null_mut());
            if !child.is_null() {
                g_object_unref(child);
                return;
            }
            let app = g_application_get_default();
            if !app.is_null() {
                let note = g_notification_new(c"LANHub 无法启动文件发送".as_ptr());
                g_application_send_notification(app, c"lanhub-launch".as_ptr(), note);
                g_object_unref(note);
            }
        }
    }
}

unsafe extern "C" fn activate(_: Object, data: Object) {
    let _ = catch_unwind(|| {
        // SAFETY: activate borrows this signal's data for one emission.
        unsafe { (&*data.cast::<Action>()).send() }
    });
}

unsafe extern "C" fn destroy_action(data: Object, _: Object) {
    // SAFETY: the signal closure owns a single Box until GLib finalizes it.
    unsafe {
        drop(Box::from_raw(data.cast::<Action>()));
    }
}

/// Nautilus 50.2.2 retains the reference acquired by append_item even
/// after disposing the menu. Probe once so fixed releases need no workaround.
fn retains_children() -> bool {
    static RETAINS: OnceLock<bool> = OnceLock::new();
    *RETAINS.get_or_init(|| {
        // SAFETY: neither object escapes. The weak pointer lives through both
        // releases, and is explicitly removed if the child survives.
        unsafe {
            let menu = nautilus_menu_new();
            let child = nautilus_menu_item_new(
                c"LANHub::probe".as_ptr(),
                c"LANHub".as_ptr(),
                null(),
                null(),
            );
            let mut weak = child;
            g_object_add_weak_pointer(child, &raw mut weak);
            nautilus_menu_append_item(menu, child);
            g_object_unref(child);
            g_object_unref(menu);
            if weak.is_null() {
                return false;
            }
            g_object_remove_weak_pointer(child, &raw mut weak);
            g_object_unref(child);
            true
        }
    })
}

unsafe extern "C" fn release_retained_child(child: Object, _: Object) {
    // SAFETY: only registered for the extra reference detected above.
    unsafe {
        g_object_unref(child);
    }
}

/// Return a full list reference, as required by get_file_items. Only the
/// selected paths and public destination labels survive menu construction.
pub(crate) fn build(root: PathBuf, targets: Vec<Target>, paths: Vec<CString>) -> *mut List {
    if targets.is_empty() || paths.is_empty() {
        return null_mut();
    }
    let paths: Arc<[CString]> = paths.into();
    let compensate = retains_children();
    // SAFETY: Nautilus copies menu strings. append_item refs the child,
    // the menu property refs the submenu, and the caller owns the parent.
    unsafe {
        let menu = nautilus_menu_new();
        for target in targets {
            let name = CString::new(format!("LANHub::send-{}", target.id)).unwrap();
            let label = CString::new(target.label.as_str()).unwrap();
            let child = nautilus_menu_item_new(name.as_ptr(), label.as_ptr(), null(), null());
            let action = Box::new(Action {
                root: root.clone(),
                target,
                paths: paths.clone(),
            });
            g_signal_connect_data(
                child,
                c"activate".as_ptr(),
                activate,
                Box::into_raw(action).cast(),
                destroy_action,
                0,
            );
            nautilus_menu_append_item(menu, child);
            if compensate {
                g_object_weak_ref(menu, release_retained_child, child);
            }
            g_object_unref(child);
        }
        let parent = nautilus_menu_item_new(
            c"LANHub::send".as_ptr(),
            c"LANHub 发送到".as_ptr(),
            null(),
            c"io.github.sfdsv.lanhub".as_ptr(),
        );
        g_object_set(parent, c"menu".as_ptr(), menu, null::<std::ffi::c_char>());
        g_object_unref(menu);
        g_list_prepend(null_mut(), parent)
    }
}
