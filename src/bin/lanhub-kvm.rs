//! A visible tray session grants input control independently of clipboard sharing.
//! The tray is the sole parent. Its pipe closing ends this process's authority.
#[cfg(not(any(windows, target_os = "macos")))]
fn main() {}

#[cfg(any(windows, target_os = "macos"))]
#[path = "../tray/display.rs"]
#[allow(dead_code)]
mod display;
#[cfg(any(windows, target_os = "macos"))]
#[path = "../tray/input_grant.rs"]
mod input_grant;
#[cfg(any(windows, target_os = "macos"))]
#[path = "../kvm/mod.rs"]
mod kvm;
#[cfg(any(windows, target_os = "macos"))]
#[path = "../peer.rs"]
mod peer;
#[cfg(any(windows, target_os = "macos"))]
#[path = "../tray/records.rs"]
#[allow(dead_code)]
mod records;

#[cfg(any(windows, target_os = "macos"))]
fn main() {
    // No stdout logging apart from public, bounded lifecycle messages.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let set = tokio::task::LocalSet::new();
    let result = set.block_on(&runtime, kvm::run());
    drop(set);
    runtime.shutdown_timeout(std::time::Duration::from_millis(150));
    match result {
        Ok(()) => println!("stopped"),
        Err(message) => {
            println!("error {message}");
            std::process::exit(1);
        }
    }
}
