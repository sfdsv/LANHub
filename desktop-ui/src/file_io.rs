//! Blocking remote file operations. The caller owns the worker and cancellation flag.
//! Only OpenSSH handles SFTP authentication. The FTP password never enters SSH.
use crate::{ftp, sftp::Sftp, sites::Site};
use anyhow::{Context, Result, ensure};
use serde_json::json;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

// The shared SFTP client pipelines up to 64 requests of 32 KiB each.
pub(super) const BLOCK: usize = 1024 * 1024;
type Listing = (String, Vec<(String, bool, u64)>);

pub(super) fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "已取消");
    Ok(())
}

fn temporary_name() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| anyhow::anyhow!("无法生成临时文件名"))?;
    Ok(format!(".lanhub-{:032x}.part", u128::from_ne_bytes(bytes)))
}

pub(super) fn ftp_site<'a>(site: &'a Site, password: &'a str) -> Result<ftp::Site<'a>> {
    ensure!(
        matches!(site.protocol.as_str(), "ftp" | "ftps"),
        "未知文件协议"
    );
    Ok(ftp::Site {
        host: &site.host,
        port: site.port,
        user: &site.user,
        password,
        tls: site.protocol == "ftps",
    })
}

fn connect<'a>(site: &Site, browse_cancel: Option<&'a AtomicBool>) -> Result<Sftp<'a>> {
    let session = Sftp::connect_with_browse_cancel(
        &json!({"host":site.host, "port":site.port, "user":site.user}),
        browse_cancel,
    );
    if let Some(cancel) = browse_cancel {
        check(cancel)?;
    }
    session.context("SFTP 连接失败，请核对 SSH 主机指纹、密钥和登录权限")
}

pub(super) fn valid_part(part: &str) -> bool {
    !matches!(part, "" | "." | "..")
        && part.len() <= 4096
        && !part.contains(['/', '\\'])
        && !part.chars().any(char::is_control)
}

fn check_folder(path: &str) -> Result<()> {
    ensure!(
        path.len() <= 8192
            && !path.chars().any(char::is_control)
            && !path.split(['/', '\\']).any(|part| part == ".."),
        "目录路径无效"
    );
    Ok(())
}

fn file_parent(remote: &str) -> Result<&str> {
    ensure!(
        remote.len() <= 8192 && remote.starts_with('/') && remote[1..].split('/').all(valid_part),
        "请选择远端目录中的文件"
    );
    let (dir, _) = remote.rsplit_once('/').context("远端路径无效")?;
    Ok(if dir.is_empty() { "/" } else { dir })
}

fn ftp_folder(path: &str) -> Result<String> {
    let mut dir = String::new();
    for part in path.split('/').filter(|v| !matches!(*v, "" | ".")) {
        ensure!(valid_part(part), "FTP 目录路径无效");
        dir.push('/');
        dir.push_str(part);
    }
    Ok(if dir.is_empty() { "/".into() } else { dir })
}

pub fn list(site: &Site, password: &str, path: &str, cancel: &AtomicBool) -> Result<Listing> {
    check(cancel)?;
    check_folder(path)?;
    if site.protocol == "sftp" {
        list_ssh(&mut connect(site, Some(cancel))?, path, cancel)
    } else {
        let folder = ftp_folder(path)?;
        let entries = ftp::list(&ftp_site(site, password)?, &folder, cancel)?;
        Ok((folder, entries))
    }
}

fn list_ssh(session: &mut Sftp, path: &str, cancel: &AtomicBool) -> Result<Listing> {
    check(cancel)?;
    let folder = session.folder(if path.is_empty() { "~" } else { path })?;
    session.require_dir(&folder)?;
    check(cancel)?;
    let mut result = Vec::new();
    for entry in session.list_visible(&folder, &|| cancel.load(Ordering::Relaxed))? {
        check(cancel)?;
        let directory = entry.attrs.is_dir();
        if !valid_part(&entry.name) || !(directory || entry.attrs.is_file()) {
            continue;
        }
        result.push((entry.name, directory, entry.attrs.size));
    }
    result.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    check(cancel)?;
    Ok((folder, result))
}

pub fn upload(
    site: &Site,
    password: &str,
    remote: &str,
    local: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    check(cancel)?;
    file_parent(remote)?;
    ensure!(
        local.is_absolute() && local.symlink_metadata()?.is_file(),
        "请选择本机普通文件，不能上传链接或目录"
    );
    if site.protocol == "sftp" {
        upload_ssh(&mut connect(site, None)?, remote, local, cancel)
    } else {
        ftp::upload(&ftp_site(site, password)?, remote, local, cancel)
    }
}

fn upload_ssh(session: &mut Sftp, remote: &str, local: &Path, cancel: &AtomicBool) -> Result<()> {
    check(cancel)?;
    let mut file = File::open(local).context("无法打开本机文件")?;
    ensure!(
        upload_open(session, remote, &mut file, cancel, |_| {}, |_, _, _| Ok(()))?,
        "远端已有同名文件，请先更改文件名"
    );
    Ok(())
}

/// Both single-file uploads and directory publishing use exclusive temporary
/// creation and SFTP v3 non-replacing rename. The latter additionally checks
/// the uploaded bytes against the already-open local file before committing.
/// Returns false if a destination already exists, without creating a stage.
pub(super) fn upload_open(
    session: &mut Sftp,
    remote: &str,
    file: &mut File,
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize),
    verify: impl FnOnce(&mut Sftp, &str, &mut File) -> Result<()>,
) -> Result<bool> {
    check(cancel)?;
    let dir = file_parent(remote)?;
    session.require_dir(dir)?;
    if session.lstat(remote)?.is_some() {
        return Ok(false);
    }
    let before = file.metadata()?;
    ensure!(before.is_file(), "请选择普通文件");
    let mut buffer = vec![0; before.len().min(BLOCK as u64) as usize];
    let tmp = format!("{}/{}", dir.trim_end_matches('/'), temporary_name()?);
    check(cancel)?;
    let handle = session.open_new(&tmp)?;
    let transfer = (|| -> Result<()> {
        let mut offset = 0;
        while offset < before.len() {
            check(cancel)?;
            let len = (before.len() - offset).min(BLOCK as u64) as usize;
            file.read_exact(&mut buffer[..len])
                .context("读取本机文件失败")?;
            session.write(&handle, offset, &buffer[..len])?;
            offset += len as u64;
            progress(len);
        }
        let after = file.metadata()?;
        ensure!(
            before.len() == after.len() && before.modified().ok() == after.modified().ok(),
            "上传期间本机文件已修改，请重试"
        );
        Ok(())
    })();
    let close = session.close(&handle);
    let result = transfer.and(close).and_then(|_| {
        check(cancel)?;
        session.require_dir(dir)?;
        verify_size(session, &tmp, before.len())?;
        verify(session, &tmp, file)?;
        session.require_dir(dir)?;
        check(cancel)?;
        // SFTP v3 RENAME, not posix-rename, also rejects a racing writer.
        session
            .rename(&tmp, remote)
            .context("发布失败，请检查是否存在同名文件")
    });
    if result.is_err()
        && session.require_dir(dir).is_ok()
        && session
            .lstat(&tmp)
            .is_ok_and(|a| a.is_some_and(|a| a.is_file()))
    {
        let _ = session.remove(&tmp);
    }
    result.map(|_| true)
}

pub(super) fn verify_size(session: &mut Sftp, path: &str, size: u64) -> Result<()> {
    ensure!(
        session
            .lstat(path)?
            .is_some_and(|a| a.is_file() && a.size == size),
        "传输期间远端文件已变化，请重试"
    );
    Ok(())
}

fn download_ssh(session: &mut Sftp, remote: &str, tmp: &Path, cancel: &AtomicBool) -> Result<()> {
    check(cancel)?;
    session.require_dir(file_parent(remote)?)?;
    let size = session
        .lstat(remote)?
        .filter(|a| a.is_file())
        .context("远端文件不存在或不是普通文件")?
        .size;
    check(cancel)?;
    let handle = session.open_read(remote)?;
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(tmp).context("无法在目标目录新建临时文件")?;
    let transfer = (|| -> Result<()> {
        let mut offset = 0;
        while offset < size {
            check(cancel)?;
            let len = (size - offset).min(BLOCK as u64) as usize;
            let bytes = session.read(&handle, offset, len)?;
            ensure!(!bytes.is_empty(), "远端文件提前结束，请重试");
            file.write_all(&bytes)
                .context("写入本机文件失败，请检查可用空间")?;
            offset += bytes.len() as u64;
        }
        file.sync_data()?;
        Ok(())
    })();
    drop(file);
    let result = transfer.and(session.close(&handle)).and_then(|_| {
        check(cancel)?;
        verify_size(session, remote, size)
    });
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Publish in the same directory without ever replacing another writer's file.
/// This also works on filesystems such as exFAT that lack hard links.
#[cfg(target_os = "linux")]
fn publish_new(from: &Path, to: &Path) -> Result<()> {
    use std::{
        ffi::{CString, c_char, c_int, c_uint},
        os::unix::ffi::OsStrExt,
    };
    unsafe extern "C" {
        fn renameat2(
            old_dir: c_int,
            old_path: *const c_char,
            new_dir: c_int,
            new_path: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }
    const AT_FDCWD: c_int = -100;
    const RENAME_NOREPLACE: c_uint = 1;
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: the two C strings remain valid for this synchronous call.
    if unsafe {
        renameat2(
            AT_FDCWD,
            from.as_ptr(),
            AT_FDCWD,
            to.as_ptr(),
            RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(windows)]
fn publish_new(from: &Path, to: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileW(from: *const u16, to: *const u16) -> i32;
    }
    fn wide(path: &Path) -> Result<Vec<u16>> {
        let mut s = path.as_os_str().encode_wide().collect::<Vec<_>>();
        ensure!(!s.contains(&0), "本机路径无效");
        s.push(0);
        Ok(s)
    }
    let (from, to) = (wide(from)?, wide(to)?);
    // SAFETY: both strings are NUL-terminated and borrowed only during the call.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn publish_new(from: &Path, to: &Path) -> Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both C strings remain valid during this call. RENAME_EXCL
    // rejects an existing destination even on volumes without hard links.
    if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn publish_new(from: &Path, to: &Path) -> Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)?;
    Ok(())
}

fn publish(
    local: &Path,
    cancel: &AtomicBool,
    write: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    ensure!(
        local.is_absolute()
            && local.file_name().is_some()
            && !local
                .components()
                .any(|c| c == std::path::Component::ParentDir),
        "请选择本机完整文件路径"
    );
    #[cfg(windows)]
    if let Some(name) = local.file_name() {
        let name = name.to_string_lossy();
        ensure!(
            !name.contains(':') && !name.ends_with(['.', ' ']),
            "本机文件名无效"
        );
    }
    ensure!(!local.try_exists()?, "本机已有同名文件，请更改下载文件名");
    let tmp = local.with_file_name(temporary_name()?);
    check(cancel)?;
    write(&tmp)?;
    let result = check(cancel)
        .and_then(|_| publish_new(&tmp, local).context("保存失败，请检查同名冲突和本机写入权限"));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

pub fn download(
    site: &Site,
    password: &str,
    remote: &str,
    local: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    check(cancel)?;
    file_parent(remote)?;
    publish(local, cancel, |tmp| {
        if site.protocol == "sftp" {
            download_ssh(&mut connect(site, None)?, remote, tmp, cancel)
        } else {
            ftp::download(&ftp_site(site, password)?, remote, tmp, cancel)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Sandbox(PathBuf);
    impl Sandbox {
        fn new() -> Result<Self> {
            let root = std::env::temp_dir();
            #[cfg(unix)]
            let root = root.canonicalize()?;
            let path = root.join(temporary_name()?);
            fs::create_dir(&path)?;
            Ok(Self(path))
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn validate_components_and_normalize_login_relative_folders() -> Result<()> {
        assert_eq!(ftp_folder("")?, "/");
        assert_eq!(ftp_folder("发布//./install/")?, "/发布/install");
        assert_eq!(file_parent("/file")?, "/");
        assert_eq!(file_parent("/D:/a b/发布.zip")?, "/D:/a b");
        for bad in [
            "/",
            "relative",
            "/file/",
            "/..",
            "//file",
            "/a/./file",
            "/dir/../name",
            "/x\\y",
            "/x\n",
        ] {
            assert!(file_parent(bad).is_err(), "{bad:?}");
        }
        assert!(check_folder(r"D:\a\..\b").is_err());
        assert!(check_folder("/a/../b").is_err());
        Ok(())
    }

    #[test]
    fn cancellation_and_local_name_races_do_not_publish_or_overwrite() -> Result<()> {
        let box_dir = Sandbox::new()?;
        let dest = box_dir.0.join("test.bin");
        let cancel = AtomicBool::new(false);
        let result = publish(&dest, &cancel, |tmp| {
            fs::write(tmp, b"partial")?;
            cancel.store(true, Ordering::Relaxed);
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read_dir(&box_dir.0)?.count(), 0);
        cancel.store(false, Ordering::Relaxed);
        let result = publish(&dest, &cancel, |tmp| {
            fs::write(tmp, b"replacement")?;
            fs::write(&dest, b"original")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&dest)?, b"original");
        assert_eq!(fs::read_dir(&box_dir.0)?.count(), 1);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn local_sftp_lists_and_round_trips_multiple_batches() -> Result<()> {
        if !Path::new(lanhub_sftp::LOCAL_SERVER).is_file() {
            return Ok(());
        }
        let box_dir = Sandbox::new()?;
        let src = box_dir.0.join("original.bin");
        let remote = box_dir.0.join("test 目录");
        let dest = box_dir.0.join("下载.bin");
        let payload = (0..(2 * BLOCK + 32761))
            .map(|n| n as u8)
            .collect::<Vec<_>>();
        fs::write(&src, &payload)?;
        fs::create_dir(&remote)?;
        fs::create_dir(remote.join("child"))?;
        fs::write(remote.join(r"draft\notes"), b"skip")?;
        std::os::unix::fs::symlink(&src, remote.join("link"))?;
        let dir = remote.to_str().unwrap();
        let path = format!("{dir}/数据 1.bin");
        let cancel = AtomicBool::new(false);
        let mut session = Sftp::local()?;
        let missing = remote.join("not-yet-created");
        assert!(list_ssh(&mut session, missing.to_str().unwrap(), &cancel).is_err());
        assert!(!missing.exists());
        upload_ssh(&mut session, &path, &src, &cancel)?;
        fs::write(&src, b"do not overwrite")?;
        assert!(upload_ssh(&mut session, &path, &src, &cancel).is_err());
        let (folder, rows) = list_ssh(&mut session, dir, &cancel)?;
        assert_eq!(folder, dir);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].1);
        assert_eq!(rows[1], ("数据 1.bin".into(), false, payload.len() as u64));
        publish(&dest, &cancel, |tmp| {
            download_ssh(&mut session, &path, tmp, &cancel)
        })?;
        assert_eq!(fs::read(dest)?, payload);
        Ok(())
    }
}
