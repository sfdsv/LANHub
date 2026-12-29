//! Use resource ID 1 for the GPUI Windows window and Explorer.
use std::{env, fs, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=lanhub.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let script = out.join("lanhub.rc");
    let resource = out.join("lanhub.res");
    fs::write(&script, "1 ICON \"lanhub.ico\"\r\n").unwrap();
    let status = Command::new("rc.exe")
        .arg("/nologo")
        .arg("/fo")
        .arg(&resource)
        .arg(script)
        .status()
        .expect("Windows SDK rc.exe required");
    assert!(status.success());
    println!("cargo:rustc-link-arg={}", resource.display());
}
