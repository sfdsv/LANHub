//! The application bundle supplies the launcher. Finder services are registered
//! by Launch Services, not by writing Linux scripts into the home directory.
use crate::config;
use anyhow::{Result, ensure};
use std::{fs, path::PathBuf, process::Command};
fn startup() -> Result<PathBuf> {
    Ok(config::home()?.join("Library/LaunchAgents/io.github.sfdsv.lanhub.plist"))
}
pub fn menus(_: &serde_json::Value) -> Result<()> {
    Ok(())
}
pub fn launcher() -> Result<()> {
    ensure!(
        std::env::current_exe()?
            .with_file_name("lanhub-tray")
            .is_file(),
        "请先安装 LANHub.app"
    );
    Ok(())
}
pub fn auto() -> bool {
    startup().is_ok_and(|p| p.is_file())
}
pub fn set_auto(enabled: bool) -> Result<()> {
    let path = startup()?;
    if !enabled {
        if path.try_exists()? {
            fs::remove_file(path)?
        }
        return Ok(());
    }
    launcher()?;
    fs::create_dir_all(path.parent().unwrap())?;
    let temp = path.with_extension(format!("{}.tmp", config::random_id()?));
    let exe = std::env::current_exe()?.with_file_name("lanhub-tray");
    let body = serde_json::json!({"Label":"io.github.sfdsv.lanhub","ProgramArguments":[exe,"background"],"RunAtLoad":true});
    let output = Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "-o", "-", "--", "-"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut child = output;
    std::io::Write::write_all(
        &mut child.stdin.take().unwrap(),
        body.to_string().as_bytes(),
    )?;
    let data = child.wait_with_output()?;
    ensure!(data.status.success(), "无法生成启动配置");
    fs::write(&temp, data.stdout)?;
    fs::rename(temp, path)?;
    Ok(())
}
