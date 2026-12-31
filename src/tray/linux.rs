//! GNOME StatusNotifierItem backed by GIO and libdbusmenu. No GTK display or UI engine is opened.
use anyhow::{Result, ensure};
use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, CString, c_char, c_void},
    os::{
        fd::{FromRawFd, OwnedFd},
        unix::fs::DirBuilderExt,
    },
    ptr::null_mut,
};

type Ptr = *mut c_void;
type Text = *const c_char;
const ITEM: &CStr = c"/StatusNotifierItem";
const MENU: &CStr = c"/Menu";
const INTERFACE: &CStr = c"org.kde.StatusNotifierItem";
const WATCHER: &CStr = c"org.kde.StatusNotifierWatcher";
const XML: &CStr = c"<node><interface name='org.kde.StatusNotifierItem'>
  <property name='Category' type='s' access='read'/>
  <property name='Id' type='s' access='read'/>
  <property name='Title' type='s' access='read'/>
  <property name='Status' type='s' access='read'/>
  <property name='IconName' type='s' access='read'/>
  <property name='ItemIsMenu' type='b' access='read'/>
  <property name='Menu' type='o' access='read'/>
  <method name='Activate'><arg type='i'/><arg type='i'/></method>
  <method name='SecondaryActivate'><arg type='i'/><arg type='i'/></method>
  <signal name='NewIcon'/>
</interface></node>";

/// ABI of GDBusInterfaceVTable. Properties are read-only; all callbacks run on the main context.
#[repr(C)]
struct VTable {
    call: unsafe extern "C" fn(Ptr, Text, Text, Text, Text, Ptr, Ptr, Ptr),
    get: unsafe extern "C" fn(Ptr, Text, Text, Text, Text, Ptr, Ptr) -> Ptr,
    set: Option<unsafe extern "C" fn(Ptr, Text, Text, Text, Text, Ptr, Ptr, Ptr) -> i32>,
    padding: [usize; 8],
}

// Link the installed Linux runtime ABIs without requiring development symlinks.
#[link(
    name = "libdbusmenu-glib.so.4",
    kind = "dylib",
    modifiers = "+verbatim"
)]
unsafe extern "C" {
    fn dbusmenu_server_new(path: Text) -> Ptr;
    fn dbusmenu_server_set_root(server: Ptr, item: Ptr);
    fn dbusmenu_menuitem_new() -> Ptr;
    fn dbusmenu_menuitem_child_append(parent: Ptr, child: Ptr) -> i32;
    fn dbusmenu_menuitem_property_set(item: Ptr, key: Text, value: Text) -> i32;
    fn dbusmenu_menuitem_property_set_int(item: Ptr, key: Text, value: i32) -> i32;
    fn dbusmenu_menuitem_property_set_bool(item: Ptr, key: Text, value: i32) -> i32;
    #[cfg(test)]
    fn dbusmenu_menuitem_property_get_bool(item: Ptr, key: Text) -> i32;
    #[cfg(test)]
    fn dbusmenu_menuitem_property_get_int(item: Ptr, key: Text) -> i32;
}

#[link(name = "libgobject-2.0.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn g_object_unref(object: Ptr);
    fn g_signal_connect_data(
        object: Ptr,
        name: Text,
        handler: unsafe extern "C" fn(Ptr, u32, Text),
        action: Text,
        destroy: Ptr,
        flags: u32,
    ) -> std::ffi::c_ulong;
}

#[link(name = "libglib-2.0.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn g_main_context_iteration(context: Ptr, block: i32) -> i32;
    fn g_timeout_add(ms: u32, callback: extern "C" fn(Ptr) -> i32, data: Ptr) -> u32;
    fn g_unix_fd_add(
        fd: i32,
        condition: i32,
        callback: extern "C" fn(i32, i32, Ptr) -> i32,
        data: Ptr,
    ) -> u32;
    fn g_source_remove(id: u32) -> i32;
    fn g_variant_new_string(value: Text) -> Ptr;
    fn g_variant_new_boolean(value: i32) -> Ptr;
    fn g_variant_new_object_path(value: Text) -> Ptr;
    fn g_variant_new(format: Text, ...) -> Ptr;
}

#[link(name = "libgio-2.0.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn g_bus_get_sync(bus: i32, cancel: Ptr, error: Ptr) -> Ptr;
    fn g_bus_watch_name_on_connection(
        bus: Ptr,
        name: Text,
        flags: u32,
        appeared: unsafe extern "C" fn(Ptr, Text, Text, Ptr),
        vanished: Ptr,
        data: Ptr,
        destroy: Ptr,
    ) -> u32;
    fn g_bus_unwatch_name(id: u32);
    fn g_dbus_node_info_new_for_xml(xml: Text, error: Ptr) -> Ptr;
    fn g_dbus_node_info_lookup_interface(node: Ptr, interface: Text) -> Ptr;
    fn g_dbus_node_info_unref(node: Ptr);
    fn g_dbus_connection_register_object(
        bus: Ptr,
        path: Text,
        interface: Ptr,
        table: *const VTable,
        data: Ptr,
        destroy: Ptr,
        error: Ptr,
    ) -> u32;
    fn g_dbus_connection_unregister_object(bus: Ptr, id: u32) -> i32;
    fn g_dbus_connection_emit_signal(
        bus: Ptr,
        target: Text,
        path: Text,
        interface: Text,
        signal: Text,
        args: Ptr,
        error: Ptr,
    ) -> i32;
    fn g_dbus_connection_call(
        bus: Ptr,
        target: Text,
        path: Text,
        interface: Text,
        method: Text,
        args: Ptr,
        reply_type: Ptr,
        flags: u32,
        timeout: i32,
        cancel: Ptr,
        callback: Ptr,
        data: Ptr,
    );
    fn g_dbus_method_invocation_return_value(call: Ptr, args: Ptr);
}

thread_local! {
    // The GIO property getter copies this string. No borrowed Rust pointers cross event iterations.
    static ICON: RefCell<CString> = RefCell::new(c"io.github.sfdsv.lanhub".to_owned());
    static TICK: Cell<bool> = const { Cell::new(false) };
}

/// Read a declared tray property; GIO consumes the returned floating GVariant.
unsafe extern "C" fn property(_: Ptr, _: Text, _: Text, _: Text, key: Text, _: Ptr, _: Ptr) -> Ptr {
    // SAFETY: GIO supplies a valid property name for this call and copies each UTF-8 string.
    unsafe {
        match CStr::from_ptr(key).to_bytes() {
            b"Category" => g_variant_new_string(c"ApplicationStatus".as_ptr()),
            b"Status" => g_variant_new_string(c"Active".as_ptr()),
            b"Menu" => g_variant_new_object_path(MENU.as_ptr()),
            b"ItemIsMenu" => g_variant_new_boolean(1),
            b"IconName" => ICON.with(|icon| g_variant_new_string(icon.borrow().as_ptr())),
            _ => g_variant_new_string(c"LANHub".as_ptr()),
        }
    }
}

/// Prevent application errors from unwinding across GLib callback frames.
fn action(name: &str) {
    let _ = std::panic::catch_unwind(|| crate::dispatch(name));
}

/// Handle direct activation by panels that do not open the D-Bus menu on primary click.
unsafe extern "C" fn activate(
    _: Ptr,
    _: Text,
    _: Text,
    _: Text,
    name: Text,
    _: Ptr,
    call: Ptr,
    _: Ptr,
) {
    // SAFETY: GIO owns the method name and hands us one invocation to complete.
    unsafe {
        action(if CStr::from_ptr(name) == c"Activate" {
            "open"
        } else {
            "inbox"
        });
        g_dbus_method_invocation_return_value(call, null_mut());
    }
}

/// Route only actions bound at menu construction, never arbitrary D-Bus payloads.
unsafe extern "C" fn clicked(_: Ptr, _: u32, key: Text) {
    // SAFETY: Every signal below uses a static NUL-terminated action key as its callback data.
    if let Ok(name) = unsafe { CStr::from_ptr(key) }.to_str() {
        action(name);
    }
}

/// Register again after a shell or AppIndicator extension restart.
unsafe extern "C" fn appeared(bus: Ptr, _: Text, _: Text, _: Ptr) {
    // SAFETY: The watcher lends a live bus. The call consumes the single-string tuple.
    unsafe {
        g_dbus_connection_call(
            bus,
            WATCHER.as_ptr(),
            c"/StatusNotifierWatcher".as_ptr(),
            WATCHER.as_ptr(),
            c"RegisterStatusNotifierItem".as_ptr(),
            g_variant_new(c"(s)".as_ptr(), ITEM.as_ptr()),
            null_mut(),
            0,
            5000,
            null_mut(),
            null_mut(),
            null_mut(),
        );
    }
}

/// Wake the blocking GLib iteration without holding pointers to the Rust stack.
extern "C" fn wake(_: Ptr) -> i32 {
    TICK.set(true);
    1
}

/// Source and file descriptor are owned by the same GLib thread. Failure to
/// register a watch leaves the existing 1.5 second refresh as a fallback.
struct RequestWatch {
    _fd: OwnedFd,
    root: i32,
    outbox: i32,
    source: Cell<u32>,
}

impl RequestWatch {
    fn install() -> Option<Box<Self>> {
        let _ = std::fs::DirBuilder::new()
            .mode(0o700)
            .create("shell-outbox");
        // SAFETY: Both paths are static strings. Only a successfully opened
        // descriptor is put under Rust ownership, and no child inherits it.
        unsafe {
            let fd = libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK);
            if fd < 0 {
                return None;
            }
            let owned = OwnedFd::from_raw_fd(fd);
            let flags = libc::IN_MOVED_TO | libc::IN_ONLYDIR | libc::IN_DONT_FOLLOW;
            let root = libc::inotify_add_watch(fd, c".".as_ptr(), flags | libc::IN_CLOSE_WRITE);
            let outbox = libc::inotify_add_watch(fd, c"shell-outbox".as_ptr(), flags);
            if root < 0 && outbox < 0 {
                return None;
            }
            let watch = Box::new(Self {
                _fd: owned,
                root,
                outbox,
                source: Cell::new(0),
            });
            // GLib receives a stable address. Drop detaches the source before
            // releasing the allocation or closing the descriptor.
            let data = std::ptr::from_ref(&*watch).cast_mut().cast();
            watch.source.set(g_unix_fd_add(fd, 1, requests_ready, data)); // G_IO_IN
            Some(watch)
        }
    }

    /// Coalesce each read to a single tick and ignore our own .processing renames.
    fn pending(&self, mut data: &[u8]) -> bool {
        while data.len() >= size_of::<libc::inotify_event>() {
            // SAFETY: The kernel returns complete records. The header fits in
            // the remaining slice but the byte buffer need not be aligned.
            let event = unsafe { data.as_ptr().cast::<libc::inotify_event>().read_unaligned() };
            data = &data[size_of::<libc::inotify_event>()..];
            let Some((field, rest)) = data.split_at_checked(event.len as usize) else {
                break;
            };
            data = rest;
            let name = field.split(|&byte| byte == 0).next().unwrap_or_default();
            if (event.wd == self.root
                && matches!(name, b"tray.action" | b"tray.exit" | b"tray.message"))
                || (event.wd == self.outbox && name.ends_with(b".json"))
                || event.mask & libc::IN_Q_OVERFLOW != 0
            {
                return true;
            }
        }
        false
    }
}

impl Drop for RequestWatch {
    fn drop(&mut self) {
        let id = self.source.get();
        if id != 0 {
            // SAFETY: A failed callback clears the ID before GLib removes its source.
            unsafe { g_source_remove(id) };
        }
    }
}

/// Read one bounded batch per GLib iteration to avoid starving menu actions.
extern "C" fn requests_ready(fd: i32, condition: i32, data: Ptr) -> i32 {
    // SAFETY: The source is only dispatched while RequestWatch owns its box and fd.
    let watch = unsafe { &*data.cast::<RequestWatch>() };
    if condition & 1 != 0 {
        let mut bytes = [0u8; 4096];
        // SAFETY: The output pointer and capacity refer to the same writable array.
        let n = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
        if n > 0 {
            if watch.pending(&bytes[..n as usize]) {
                TICK.set(true);
            }
            return 1;
        }
        if n < 0
            && matches!(
                std::io::Error::last_os_error().kind(),
                std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
            )
        {
            return 1;
        }
    }
    // A broken source must not spin on a hangup or an invalid descriptor.
    watch.source.set(0);
    0
}

/// One owned reference to a GObject, released on the main thread.
struct Object(Ptr);

impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: Only constructor results with a full reference are wrapped here.
        unsafe { g_object_unref(self.0) }
    }
}

/// Build an item with a static action key. The parent retains each appended item.
fn item(parent: &Object, label: &CStr, key: Option<&'static CStr>) -> Object {
    // SAFETY: Parent and child are live DbusmenuMenuitems. Labels are copied before return.
    unsafe {
        let child = Object(dbusmenu_menuitem_new());
        if label.is_empty() {
            dbusmenu_menuitem_property_set(child.0, c"type".as_ptr(), c"separator".as_ptr());
        } else {
            dbusmenu_menuitem_property_set(child.0, c"label".as_ptr(), label.as_ptr());
            if let Some(key) = key {
                if matches!(key.to_bytes(), b"toggle" | b"toggle-auto") {
                    dbusmenu_menuitem_property_set(
                        child.0,
                        c"toggle-type".as_ptr(),
                        c"checkmark".as_ptr(),
                    );
                }
                g_signal_connect_data(
                    child.0,
                    c"item-activated".as_ptr(),
                    clicked,
                    key.as_ptr(),
                    null_mut(),
                    0,
                );
            } else {
                dbusmenu_menuitem_property_set_bool(child.0, c"enabled".as_ptr(), 0);
            }
        }
        dbusmenu_menuitem_child_append(parent.0, child.0);
        child
    }
}

fn update_clipboard_menu(toggle: &Object, reconnect: &Object, enabled: bool) {
    // SAFETY: The tray retains both menu items for the duration of this call.
    unsafe {
        dbusmenu_menuitem_property_set_int(toggle.0, c"toggle-state".as_ptr(), enabled.into());
        dbusmenu_menuitem_property_set_bool(reconnect.0, c"enabled".as_ptr(), enabled.into());
    }
}

#[test]
fn reconnect_follows_clipboard_toggle() {
    // SAFETY: The isolated menu owns its items and never registers a bus service.
    let root = Object(unsafe { dbusmenu_menuitem_new() });
    let toggle = item(&root, c"Clipboard", Some(c"toggle"));
    let reconnect = item(&root, c"Reconnect", Some(c"reconnect"));
    for enabled in [false, true, false] {
        update_clipboard_menu(&toggle, &reconnect, enabled);
        // SAFETY: The menu objects and static property names remain live.
        unsafe {
            assert_eq!(
                dbusmenu_menuitem_property_get_int(toggle.0, c"toggle-state".as_ptr()),
                i32::from(enabled)
            );
            assert_eq!(
                dbusmenu_menuitem_property_get_bool(reconnect.0, c"enabled".as_ptr()) != 0,
                enabled
            );
        }
    }
}

/// Show a short desktop notification without blocking the menu or invoking a shell.
fn notify(body: String) {
    let _ = std::thread::Builder::new().spawn(move || {
        // A sender label can include markup. The notification must display it literally.
        let body = body
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let _ = std::process::Command::new("notify-send")
            .args([
                "-a",
                "LANHub",
                "-i",
                "io.github.sfdsv.lanhub",
                "--",
                "LANHub",
                &body,
            ])
            .status();
    });
}

/// Serve the status icon and controls until the tray coordinator acknowledges shutdown.
/// Call once from the main thread, in the installation directory. Fails if no session
/// bus is available or if the status item cannot be exported.
pub fn run() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let table = VTable {
        call: activate,
        get: property,
        set: None,
        padding: [0; 8],
    };
    // SAFETY: The default context is driven only here. GIO retains the interface and
    // copies the table; callbacks never borrow menu handles or loop-local state.
    let (bus, registration) = unsafe {
        let bus = g_bus_get_sync(2, null_mut(), null_mut()); // G_BUS_TYPE_SESSION
        ensure!(!bus.is_null(), "LANHub requires a desktop session bus");
        let bus = Object(bus);
        let node = g_dbus_node_info_new_for_xml(XML.as_ptr(), null_mut());
        ensure!(!node.is_null(), "invalid StatusNotifierItem schema");
        let info = g_dbus_node_info_lookup_interface(node, INTERFACE.as_ptr());
        let id = g_dbus_connection_register_object(
            bus.0,
            ITEM.as_ptr(),
            info,
            &table,
            null_mut(),
            null_mut(),
            null_mut(),
        );
        g_dbus_node_info_unref(node);
        ensure!(id != 0, "could not register LANHub status item");
        (bus, id)
    };
    // SAFETY: Both GObject constructors receive valid constant arguments.
    let root = Object(unsafe { dbusmenu_menuitem_new() });
    let server = Object(unsafe { dbusmenu_server_new(MENU.as_ptr()) });
    item(&root, c"打开 LANHub", Some(c"open"));
    item(&root, c"", None);
    let title = item(&root, c"LANHub", None);
    let enabled = item(&root, c"启用剪贴板同步", Some(c"toggle"));
    let reconnect = item(&root, c"重新连接剪贴板", Some(c"reconnect"));
    item(&root, c"", None);
    item(&root, c"发送文件…", Some(c"pick-files"));
    item(&root, c"发送文件夹…", Some(c"pick-folder"));
    item(&root, c"打开接收目录", Some(c"inbox"));
    item(&root, c"传输任务", Some(c"tasks"));
    item(&root, c"", None);
    let auto = (!cwd.join("portable.flag").is_file()).then(|| {
        let toggle = item(&root, c"登录自动启动", Some(c"toggle-auto"));
        item(&root, c"", None);
        toggle
    });
    item(&root, c"退出 LANHub", Some(c"quit"));
    // SAFETY: The server retains its root and all registered callbacks use static data.
    let (watch, timer) = unsafe {
        dbusmenu_server_set_root(server.0, root.0);
        let watch = g_bus_watch_name_on_connection(
            bus.0,
            WATCHER.as_ptr(),
            0,
            appeared,
            null_mut(),
            null_mut(),
            null_mut(),
        );
        (watch, g_timeout_add(1500, wake, null_mut()))
    };
    let _requests = RequestWatch::install();
    let mut previous = String::new();
    loop {
        let snap = crate::tick();
        if snap.quit {
            break;
        }
        if let Some(message) = snap.notification {
            notify(message);
        }
        let label = CString::new(snap.title).unwrap_or_else(|_| c"LANHub".to_owned());
        update_clipboard_menu(&enabled, &reconnect, snap.enabled);
        // SAFETY: These owned items outlive all iterations. libdbusmenu only
        // publishes changed properties, so toggles cannot feed back into clicks.
        unsafe {
            dbusmenu_menuitem_property_set(title.0, c"label".as_ptr(), label.as_ptr());
            if let Some(auto) = &auto {
                dbusmenu_menuitem_property_set_int(
                    auto.0,
                    c"toggle-state".as_ptr(),
                    snap.auto.into(),
                );
            }
        }
        if snap.state != previous {
            previous = snap.state;
            let path = cwd.join(format!("desktop/tray-{previous}.png"));
            let fallback = cwd.join("desktop/lanhub.png");
            let icon = if path.is_file() { &path } else { &fallback };
            if let Some(value) = icon.to_str().and_then(|s| CString::new(s).ok()) {
                ICON.set(value);
            }
            // SAFETY: This is a no-argument signal emitted on our registered object.
            unsafe {
                g_dbus_connection_emit_signal(
                    bus.0,
                    std::ptr::null(),
                    ITEM.as_ptr(),
                    INTERFACE.as_ptr(),
                    c"NewIcon".as_ptr(),
                    null_mut(),
                    null_mut(),
                );
            }
        }
        // Process user actions immediately, keeping polling independent of menu traffic.
        while !TICK.replace(false) {
            // SAFETY: The periodic timer guarantees that our main context wakes up.
            unsafe {
                g_main_context_iteration(null_mut(), 1);
            }
        }
    }
    // SAFETY: All three IDs were created by this run and are removed exactly once.
    unsafe {
        g_source_remove(timer);
        g_bus_unwatch_name(watch);
        g_dbus_connection_unregister_object(bus.0, registration);
    }
    Ok(())
}
