//! Isolated, single-threaded GtkMountOperation. Only the operating system
//! receives the credentials. Keep GTK and its dependencies off the worker's
//! normal startup path, including on machines without a graphical session.
use anyhow::{Result, ensure};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::null_mut;

type Ptr = *mut c_void;
type Ready = unsafe extern "C" fn(Ptr, Ptr, Ptr);
type Finish = unsafe extern "C" fn(Ptr, Ptr, *mut Ptr) -> c_int;

struct Reply {
    finish: Finish,
    success: Option<bool>,
}

unsafe extern "C" fn ready(file: Ptr, result: Ptr, data: Ptr) {
    // SAFETY: run keeps this Reply alive on the GTK thread until GIO invokes
    // the completion callback. Do not relay GError messages with server data.
    unsafe {
        let reply = &mut *data.cast::<Reply>();
        reply.success = Some((reply.finish)(file, result, null_mut()) != 0);
    }
}

pub(super) fn run(uri: &str, expected: &str) -> Result<()> {
    let uri = CString::new(uri)?;
    // SAFETY: the fixed function signatures below match GTK3, GIO, GLib and
    // GObject. The short-lived dialog process keeps these libraries loaded
    // until exit, including while GLib still has outstanding event sources.
    let library =
        unsafe { libc::dlopen(c"libgtk-3.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    ensure!(!library.is_null(), "无法加载 GTK 3");
    macro_rules! symbol {
        ($name:ident, $ty:ty) => {
            let $name = {
                let p = unsafe {
                    libc::dlsym(library, concat!(stringify!($name), "\0").as_ptr().cast())
                };
                ensure!(!p.is_null(), "无法加载 GTK 挂载接口");
                unsafe { std::mem::transmute::<Ptr, $ty>(p) }
            };
        };
    }
    symbol!(
        gtk_init_check,
        unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) -> c_int
    );
    symbol!(gtk_mount_operation_new, unsafe extern "C" fn(Ptr) -> Ptr);
    symbol!(
        g_file_new_for_uri,
        unsafe extern "C" fn(*const c_char) -> Ptr
    );
    symbol!(g_file_get_uri, unsafe extern "C" fn(Ptr) -> *mut c_char);
    symbol!(
        g_uri_unescape_string,
        unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_char
    );
    symbol!(g_free, unsafe extern "C" fn(Ptr));
    symbol!(
        g_file_mount_enclosing_volume,
        unsafe extern "C" fn(Ptr, c_int, Ptr, Ptr, Ready, Ptr)
    );
    symbol!(g_file_mount_enclosing_volume_finish, Finish);
    symbol!(
        g_main_context_iteration,
        unsafe extern "C" fn(Ptr, c_int) -> c_int
    );
    symbol!(g_object_unref, unsafe extern "C" fn(Ptr));

    let mut reply = Reply {
        finish: g_file_mount_enclosing_volume_finish,
        success: None,
    };
    // SAFETY: GIO callbacks are dispatched in the caller's default main
    // context. Keep the file, operation and callback storage alive until done.
    unsafe {
        ensure!(
            gtk_init_check(null_mut(), null_mut()) != 0,
            "请在图形桌面中挂载"
        );
        let file = g_file_new_for_uri(uri.as_ptr());
        ensure!(!file.is_null(), "无法创建 SMB 地址");
        // Some Unicode names can be rewritten to a different SMB share by
        // GVfs case folding. Refuse substitutions before requesting login.
        let actual = g_file_get_uri(file);
        ensure!(!actual.is_null(), "无法核对 SMB 地址");
        let decoded = g_uri_unescape_string(actual, null_mut());
        g_free(actual.cast());
        ensure!(!decoded.is_null(), "无法解析 SMB 地址");
        let same = CStr::from_ptr(decoded)
            .to_str()
            .is_ok_and(|s| s.trim_end_matches('/').to_lowercase() == expected.to_lowercase());
        g_free(decoded.cast());
        ensure!(same, "系统更改了 SMB 地址，请核对共享名");
        let operation = gtk_mount_operation_new(null_mut());
        ensure!(!operation.is_null(), "无法建立系统认证窗口");
        g_file_mount_enclosing_volume(
            file,
            0,
            operation,
            null_mut(),
            ready,
            (&raw mut reply).cast(),
        );
        while reply.success.is_none() {
            g_main_context_iteration(null_mut(), 1);
        }
        g_object_unref(operation);
        g_object_unref(file);
    }
    ensure!(reply.success == Some(true), "SMB 连接失败或已取消");
    Ok(())
}
