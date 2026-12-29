//! Narrow bindings to the Nautilus 4 and GLib runtime ABIs, matching
//! NautilusMenuProviderInterface, GTypeInfo and GInterfaceInfo.
use std::ffi::{c_char, c_int, c_ulong, c_void};

pub type Object = *mut c_void;
pub type Text = *const c_char;
pub type Type = usize;

#[repr(C)]
pub struct List {
    pub data: Object,
    pub next: *mut List,
    prev: *mut List,
}

#[repr(C)]
pub struct ProviderInterface {
    // GTypeInterface
    interface_type: Type,
    instance_type: Type,
    pub get_file_items: Option<unsafe extern "C" fn(Object, *mut List) -> *mut List>,
    get_background_items: Option<unsafe extern "C" fn(Object, Object) -> *mut List>,
}

#[derive(Default)]
#[repr(C)]
pub struct TypeQuery {
    type_id: Type,
    name: Text,
    pub class_size: u32,
    pub instance_size: u32,
}

#[derive(Default)]
#[repr(C)]
pub struct TypeInfo {
    pub class_size: u16,
    pub base_init: Option<unsafe extern "C" fn(Object)>,
    pub base_finalize: Option<unsafe extern "C" fn(Object)>,
    pub class_init: Option<unsafe extern "C" fn(Object, Object)>,
    pub class_finalize: Option<unsafe extern "C" fn(Object, Object)>,
    pub class_data: Object,
    pub instance_size: u16,
    pub n_preallocs: u16,
    pub instance_init: Option<unsafe extern "C" fn(Object, Object)>,
    pub value_table: Object,
}

#[derive(Default)]
#[repr(C)]
pub struct InterfaceInfo {
    pub init: Option<unsafe extern "C" fn(Object, Object)>,
    pub finalize: Option<unsafe extern "C" fn(Object, Object)>,
    pub data: Object,
}

#[link(name = "libgobject-2.0.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    pub fn g_object_get_type() -> Type;
    pub fn g_object_unref(object: Object);
    pub fn g_object_set(object: Object, property: Text, ...);
    pub fn g_object_add_weak_pointer(object: Object, location: *mut Object);
    pub fn g_object_remove_weak_pointer(object: Object, location: *mut Object);
    pub fn g_object_weak_ref(
        object: Object,
        notify: unsafe extern "C" fn(Object, Object),
        data: Object,
    );
    pub fn g_type_query(ty: Type, query: *mut TypeQuery);
    pub fn g_type_module_register_type(
        module: Object,
        parent: Type,
        name: Text,
        info: *const TypeInfo,
        flags: u32,
    ) -> Type;
    pub fn g_type_module_add_interface(
        module: Object,
        ty: Type,
        iface: Type,
        info: *const InterfaceInfo,
    );
    pub fn g_signal_connect_data(
        object: Object,
        name: Text,
        handler: unsafe extern "C" fn(Object, Object),
        data: Object,
        destroy: unsafe extern "C" fn(Object, Object),
        flags: u32,
    ) -> c_ulong;
}

#[link(name = "libglib-2.0.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    pub fn g_get_user_config_dir() -> Text;
    pub fn g_list_prepend(list: *mut List, data: Object) -> *mut List;
}

#[link(name = "libgio-2.0.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    pub fn g_file_has_uri_scheme(file: Object, scheme: Text) -> c_int;
    pub fn g_file_is_native(file: Object) -> c_int;
    pub fn g_file_peek_path(file: Object) -> Text;
    pub fn g_subprocess_newv(argv: *const Text, flags: u32, error: Object) -> Object;
    pub fn g_application_get_default() -> Object;
    pub fn g_notification_new(title: Text) -> Object;
    pub fn g_application_send_notification(app: Object, id: Text, notification: Object);
}

#[link(
    name = "libnautilus-extension.so.4",
    kind = "dylib",
    modifiers = "+verbatim"
)]
unsafe extern "C" {
    pub fn nautilus_menu_provider_get_type() -> Type;
    pub fn nautilus_file_info_get_location(file: Object) -> Object;
    pub fn nautilus_menu_new() -> Object;
    pub fn nautilus_menu_item_new(name: Text, label: Text, tip: Text, icon: Text) -> Object;
    pub fn nautilus_menu_append_item(menu: Object, item: Object);
}
