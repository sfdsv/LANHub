use super::*;
use serde_json::json;
use std::{
    ffi::{CString, c_char},
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn g_file_new_for_uri(uri: Text) -> Object;
    fn g_object_get(object: Object, property: Text, ...);
    fn nautilus_menu_get_items(menu: Object) -> *mut List;
    fn nautilus_menu_item_activate(item: Object);
    fn nautilus_menu_item_list_free(list: *mut List);
}

const ID: &str = "0123456789abcdef0123456789abcdef";

struct Profile(PathBuf);

impl Profile {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "lanhub-nautilus-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        fs::create_dir(&dir).unwrap();
        let p = Self(dir);
        let tray = p.0.join("lanhub-tray");
        fs::write(
            &tray,
            r#"#!/bin/sh
printf '%s\0' "$@" > "$0.tmp"
mv "$0.tmp" "$0.argv"
"#,
        )
        .unwrap();
        fs::set_permissions(tray, fs::Permissions::from_mode(0o700)).unwrap();
        p.grant(true);
        p
    }
    fn grant(&self, send: bool) {
        let cfg = json!({"devices":[
            {"id":ID,"name":"测试设备","menu":true,"send":send},
            {"id":"b".repeat(32),"name":"隐藏","menu":false,"send":true},
            {"id":"c".repeat(32),"name":"撤权","menu":true,"send":false}
        ]});
        fs::write(self.0.join("devices.json"), cfg.to_string()).unwrap();
    }
    fn submenu(&self) -> *mut List {
        let paths = ["/tmp/中文 $() '文件.txt", "/tmp/空 目录"]
            .into_iter()
            .map(|p| CString::new(p).unwrap())
            .collect();
        let parents = menu::build(self.0.clone(), menu::targets(&self.0), paths);
        assert!(!parents.is_null());
        // SAFETY: parent list and copied child list each own their elements.
        unsafe {
            let mut menu: Object = null_mut();
            g_object_get(
                (*parents).data,
                c"menu".as_ptr(),
                &raw mut menu,
                null::<c_char>(),
            );
            assert!(!menu.is_null());
            let children = nautilus_menu_get_items(menu);
            g_object_unref(menu);
            nautilus_menu_item_list_free(parents);
            assert!(!children.is_null() && (*children).next.is_null());
            children
        }
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn local_files_only() {
    // SAFETY: GIO owns each file until the matching unref.
    unsafe {
        for (uri, expected) in [
            (c"file:///tmp/a%20b", Some(c"/tmp/a b")),
            (c"sftp://example.invalid/tmp/a", None),
            (c"trash:///file", None),
        ] {
            let file = g_file_new_for_uri(uri.as_ptr());
            assert_eq!(menu::local_path(file).as_deref(), expected);
            g_object_unref(file);
        }
        assert!(file_items(null_mut(), null_mut()).is_null());
    }
}

#[test]
fn missing_or_damaged_profiles_are_invisible() {
    let p = Profile::new();
    assert_eq!(menu::targets(&p.0).len(), 1);
    let config = p.0.join("devices.json");
    for invalid in [
        "null",
        "[",
        "{}",
        r#"{"devices":[{"id":"bad","menu":true,"send":true,"name":"无效"}]}"#,
        r#"{"devices":[{"id":"0123456789abcdef0123456789abcdef","menu":1,"send":true,"name":"错误类型"}]}"#,
    ] {
        fs::write(&config, invalid).unwrap();
        assert!(menu::targets(&p.0).is_empty());
    }
    p.grant(true);
    fs::rename(&config, p.0.join("copy")).unwrap();
    symlink("copy", &config).unwrap();
    assert!(menu::targets(&p.0).is_empty());
    fs::remove_file(&config).unwrap();
    p.grant(true);
    fs::remove_file(p.0.join("lanhub-tray")).unwrap();
    assert!(menu::targets(&p.0).is_empty());
}

#[test]
fn menu_release_drops_children() {
    let p = Profile::new();
    for _ in 0..256 {
        let children = p.submenu();
        // SAFETY: the temporary weak pointer is removed before leaving the
        // iteration, even if this runtime leaks a menu reference.
        unsafe {
            let mut child = (*children).data;
            g_object_add_weak_pointer(child, &raw mut child);
            nautilus_menu_item_list_free(children);
            if !child.is_null() {
                g_object_remove_weak_pointer(child, &raw mut child);
                panic!("menu still retains its action");
            }
        }
    }
}

#[test]
fn activation_rechecks_grants_and_preserves_arguments() {
    let p = Profile::new();
    let children = p.submenu();
    let result = p.0.join("lanhub-tray.argv");
    p.grant(false);
    // SAFETY: copying the items retains their refs after the parent was released.
    unsafe {
        nautilus_menu_item_activate((*children).data);
    }
    thread::sleep(Duration::from_millis(120));
    assert!(!result.exists());
    p.grant(true);
    unsafe {
        nautilus_menu_item_activate((*children).data);
        nautilus_menu_item_list_free(children);
    }
    let start = Instant::now();
    while !result.exists() {
        assert!(start.elapsed() < Duration::from_secs(4));
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fs::read_to_string(result).unwrap(),
        format!("send-id\0{ID}\0/tmp/中文 $() '文件.txt\0/tmp/空 目录\0")
    );
}
