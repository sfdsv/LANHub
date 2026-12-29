use std::{env, path::PathBuf, process::Command};
fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    for part in ["tray", "clipboard"] {
        let src = format!("packaging/macos/{part}.m");
        println!("cargo:rerun-if-changed={src}");
        let obj = out.join(format!("{part}.o"));
        assert!(
            Command::new("xcrun")
                .args(["clang", "-fobjc-arc", "-Wall", "-Werror", "-c", &src, "-o"])
                .arg(&obj)
                .status()
                .unwrap()
                .success()
        );
        let bin = if part == "tray" {
            "lanhub-tray"
        } else {
            "lanhub"
        };
        println!("cargo:rustc-link-arg-bin={bin}={}", obj.display());
        println!("cargo:rustc-link-arg-bin={bin}=-framework");
        println!("cargo:rustc-link-arg-bin={bin}=AppKit");
    }
}
