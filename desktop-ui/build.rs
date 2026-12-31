//! Use resource ID 1 for the GPUI Windows window and Explorer.
use std::{env, fs, path::PathBuf, process::Command};
fn main() {
    println!("cargo:rerun-if-changed=lanhub.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let script = out.join("lanhub.rc");
    fs::write(&script, "1 ICON \"lanhub.ico\"\r\n").unwrap();
    let gnu = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu");
    let resource = out.join(if gnu { "lanhub.o" } else { "lanhub.res" });
    let status = if gnu {
        println!("cargo:rerun-if-env-changed=WINDRES");
        let windres = env::var_os("WINDRES").unwrap_or_else(|| {
            let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
            let arch = if arch == "x86" { "i686" } else { &arch };
            format!("{arch}-w64-mingw32-windres").into()
        });
        Command::new(windres)
            .arg("-i")
            .arg(&script)
            .args(["-O", "coff", "-o"])
            .arg(&resource)
            .status()
            .expect("MinGW windres required")
    } else {
        Command::new("rc.exe")
            .args(["/nologo", "/fo"])
            .arg(&resource)
            .arg(&script)
            .status()
            .expect("Windows SDK rc.exe required")
    };
    assert!(status.success(), "could not compile LANHub icon: {status}");
    println!("cargo:rustc-link-arg={}", resource.display());
}
