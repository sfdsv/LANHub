//! Optional Linux SSH helper. Output is one NUL-terminated du record per
//! direct child plus the total. No resident process or network listener.
#[allow(dead_code)]
mod usage;
use std::{
    env,
    io::{self, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::AtomicBool,
};

fn measure() -> io::Result<bool> {
    let home = PathBuf::from(env::var_os("HOME").ok_or(io::ErrorKind::InvalidInput)?);
    let root = env::current_dir()?;
    if !home.is_absolute() || home.parent().is_none() || !root.starts_with(&home) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let summary = usage::scan(&root, &AtomicBool::new(false), |_| {})?;
    if summary.omitted != 0 {
        // Large, flat folders need the complete GNU du listing.
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut out = Vec::new();
    let mut entry = |bytes: u64, path: &Path| -> io::Result<()> {
        write!(out, "{bytes}\t")?;
        out.extend_from_slice(path.as_os_str().as_bytes());
        out.push(0);
        Ok(())
    };
    for child in &summary.children {
        entry(child.bytes, &child.path)?;
    }
    entry(summary.progress.bytes, &root)?;
    io::stdout().lock().write_all(&out)?;
    Ok(summary.progress.errors == 0 && summary.progress.untracked == 0)
}

fn main() -> ExitCode {
    match measure() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(_) => ExitCode::from(2),
    }
}
