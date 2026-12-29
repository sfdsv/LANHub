//! LANHub's Nautilus 4 menu provider. All network and transfer work stays
//! in the user's LANHub processes, outside the file manager.
mod ffi;
mod menu;
#[cfg(test)]
mod tests;

use ffi::*;
use std::{
    ffi::{CStr, OsStr, c_int},
    os::unix::ffi::OsStrExt,
    panic::catch_unwind,
    path::Path,
    ptr::{null, null_mut},
    sync::atomic::{AtomicUsize, Ordering},
};

static PROVIDER: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn file_items(_: Object, files: *mut List) -> *mut List {
    catch_unwind(|| {
        if files.is_null() {
            return null_mut();
        }
        // SAFETY: GLib owns the immutable config directory string. The
        // file-info list belongs to Nautilus until this callback returns.
        unsafe {
            let dir = g_get_user_config_dir();
            if dir.is_null() {
                return null_mut();
            }
            let config = Path::new(OsStr::from_bytes(CStr::from_ptr(dir).to_bytes()));
            if !config.is_absolute() {
                return null_mut();
            }
            let root = config.join("lanhub");
            let targets = menu::targets(&root);
            if targets.is_empty() {
                return null_mut();
            }
            let Some(paths) = menu::local_paths(files) else {
                return null_mut();
            };
            menu::build(root, targets, paths)
        }
    })
    .unwrap_or(null_mut())
}

unsafe extern "C" fn init_interface(interface: Object, _: Object) {
    // SAFETY: installed only on NautilusMenuProviderInterface by initialize.
    unsafe { (*interface.cast::<ProviderInterface>()).get_file_items = Some(file_items) };
}

/// Register a stateless GObject subclass when Nautilus loads this module.
///
/// # Safety
/// The host passes its live GTypeModule during registration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nautilus_module_initialize(module: Object) {
    // SAFETY: the provider has no custom class or instance fields. Query
    // the parent sizes from GLib and let the module copy both descriptors.
    unsafe {
        let parent = g_object_get_type();
        let mut sizes = TypeQuery::default();
        g_type_query(parent, &mut sizes);
        let (Ok(class_size), Ok(instance_size)) =
            (sizes.class_size.try_into(), sizes.instance_size.try_into())
        else {
            return;
        };
        let info = TypeInfo {
            class_size,
            instance_size,
            ..Default::default()
        };
        let ty = g_type_module_register_type(
            module,
            parent,
            c"LANHubNativeMenuProvider".as_ptr(),
            &info,
            0,
        );
        if ty != 0 {
            let iface = InterfaceInfo {
                init: Some(init_interface),
                ..Default::default()
            };
            g_type_module_add_interface(module, ty, nautilus_menu_provider_get_type(), &iface);
            PROVIDER.store(ty, Ordering::Release);
        }
    }
}

/// Return the statically allocated list of registered types.
///
/// # Safety
/// Both output pointers must be writable by the calling Nautilus loader.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nautilus_module_list_types(types: *mut *const Type, count: *mut c_int) {
    if types.is_null() || count.is_null() {
        return;
    }
    let registered = PROVIDER.load(Ordering::Acquire) != 0;
    // SAFETY: module initialization and enumeration run sequentially in
    // Nautilus. The backing word is stable for the lifetime of the library.
    unsafe {
        *types = if registered {
            PROVIDER.as_ptr()
        } else {
            null()
        };
        *count = c_int::from(registered);
    }
}

/// No global objects or connections are owned by the provider.
#[unsafe(no_mangle)]
pub extern "C" fn nautilus_module_shutdown() {}
