//! All callbacks run synchronously on the AppKit main thread.
use std::ffi::{CStr, CString, c_char};
unsafe extern "C" {
    fn hub_run(action: extern "C" fn(*const c_char), poll: extern "C" fn());
    fn hub_update(
        title: *const c_char,
        state: *const c_char,
        enabled: bool,
        login: bool,
        quit: bool,
        notice: *const c_char,
    );
}
extern "C" fn action(name: *const c_char) {
    // SAFETY: Cocoa supplies a NUL-terminated menu command for this call.
    if let Ok(value) = unsafe { CStr::from_ptr(name) }.to_str() {
        crate::dispatch(value)
    }
}
extern "C" fn poll() {
    let s = crate::tick();
    let title = CString::new(s.title).unwrap_or_default();
    let state = CString::new(s.state).unwrap_or_default();
    let notice = CString::new(s.notification.unwrap_or_default()).unwrap_or_default();
    // SAFETY: hub_update copies these strings before returning.
    unsafe {
        hub_update(
            title.as_ptr(),
            state.as_ptr(),
            s.enabled,
            s.auto,
            s.quit,
            notice.as_ptr(),
        )
    }
}
pub fn run() -> anyhow::Result<()> {
    // SAFETY: invoked by main, callbacks remain valid for the entire process.
    unsafe { hub_run(action, poll) }
    Ok(())
}
