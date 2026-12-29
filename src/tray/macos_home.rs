//! Keep writable state outside the app bundle, including on first launch.
use anyhow::{Result, ensure};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
};
pub fn profile() -> Result<PathBuf> {
    let root = if let Some(root) = std::env::var_os("LANHUB_HOME") {
        PathBuf::from(root)
    } else {
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("missing home"))?)
            .join("Library/Application Support/LANHub")
    };
    ensure!(root.is_absolute(), "无效的应用数据目录");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    let m = root.symlink_metadata()?;
    ensure!(
        m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o077 == 0,
        "LANHub 目录必须为当前用户私有目录"
    );
    Ok(root)
}
