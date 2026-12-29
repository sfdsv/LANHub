//! Read the non-blocking mount inventory. Never infer ownership from a path.
use crate::config;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{ffi::CStr, fs, path::Path, process::Command};

pub(crate) struct Volume {
    pub kind: String,
    pub source: String,
    pub target: String,
    pub identity: String,
}
pub(crate) fn volumes() -> Result<Vec<Volume>> {
    // SAFETY: getfsstat receives the allocated capacity in bytes. Each kernel
    // record provides fixed, NUL-terminated mount and filesystem names.
    unsafe {
        let count = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
        ensure!((0..16384).contains(&count), "无法读取挂载表");
        let mut rows = Vec::<libc::statfs>::with_capacity(count as usize + 16);
        let n = libc::getfsstat(
            rows.as_mut_ptr(),
            (rows.capacity() * size_of::<libc::statfs>()) as i32,
            libc::MNT_NOWAIT,
        );
        ensure!(n >= 0 && (n as usize) < rows.capacity(), "挂载表已变化");
        rows.set_len(n as usize);
        Ok(rows
            .iter()
            .filter_map(|v| {
                let text = |p| CStr::from_ptr(p).to_str().ok().map(str::to_owned);
                let id = std::mem::transmute::<libc::fsid_t, [i32; 2]>(v.f_fsid);
                Some(Volume {
                    kind: text(v.f_fstypename.as_ptr())?,
                    source: text(v.f_mntfromname.as_ptr())?,
                    target: text(v.f_mntonname.as_ptr())?,
                    identity: format!("{}:{}", id[0], id[1]),
                })
            })
            .collect())
    }
}
fn executable() -> Option<&'static str> {
    ["/opt/homebrew/bin/sshfs", "/usr/local/bin/sshfs"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
}
fn stored(v: &Volume) -> Option<String> {
    let nonce = v.source.strip_prefix("lanhub-sshfs-")?;
    if !crate::records::identifier(nonce) {
        return None;
    }
    let data = crate::records::document(Path::new(&format!("mount-{nonce}.json")), 16384).ok()?;
    if data["target"] != v.target || data["identity"] != v.identity {
        return None;
    }
    Some(data["source"].as_str()?.to_owned())
}
pub fn status() -> Result<Value> {
    let mut rows = vec![];
    for v in volumes()? {
        if let Some(source) = stored(&v) {
            rows.push(json!({"source":source,"target":v.target,"owned":true}))
        }
    }
    let ready = executable().is_some();
    Ok(
        json!({"available":ready,"message":if ready{"SSHFS 可用"}else{"挂载 SSH 目录需要 macFUSE 和 SSHFS，SFTP 可直接使用"},"mounts":rows,"drives":[]}),
    )
}
pub fn mount(alias: &str, remote: &str, target: &str) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let program = executable().context("请先安装 macFUSE 和 SSHFS")?;
    let dir = Path::new(target);
    ensure!(
        dir.canonicalize()? == dir
            && dir.starts_with(config::home()?)
            && dir.metadata()?.uid() == unsafe { libc::geteuid() }
            && fs::read_dir(dir)?.next().is_none(),
        "请选择个人目录下已有的空目录"
    );
    ensure!(
        !volumes()?.iter().any(|v| v.target == target),
        "挂载位置已占用"
    );
    let id = config::random_id()?;
    let source = format!("{alias}:{}", if remote == "~" { "" } else { remote });
    let marker = format!("lanhub-sshfs-{id}");
    let status=Command::new(program).args(["-o","nosuid,nodev,noexec,idmap=user,umask=0077","-o",
        "ssh_command=/usr/bin/ssh,BatchMode=yes,StrictHostKeyChecking=yes,ControlPath=none,ConnectTimeout=10",
        "-o",&format!("fsname={marker}"),&source,target]).status()?;
    ensure!(status.success(), "SSHFS 挂载失败，请检查 macFUSE 权限");
    let v = volumes()?
        .into_iter()
        .find(|v| v.source == marker && v.target == target)
        .context("无法核对新挂载，请用 Finder 查看")?;
    config::put(
        format!("mount-{id}.json"),
        serde_json::to_vec(&json!({"target":target,"source":source,"identity":v.identity}))?,
    )
}
pub fn unmount(source: &str, target: &str) -> Result<()> {
    let v = volumes()?
        .into_iter()
        .find(|v| v.target == target && stored(v).as_deref() == Some(source))
        .context("挂载已变更")?;
    eject(target)?;
    fs::remove_file(format!("mount-{}.json", &v.source["lanhub-sshfs-".len()..]))?;
    Ok(())
}
pub(crate) fn eject(target: &str) -> Result<()> {
    ensure!(
        Command::new("/usr/sbin/diskutil")
            .args(["unmount", target])
            .status()?
            .success(),
        "无法卸载，请先关闭使用中的文件"
    );
    Ok(())
}
