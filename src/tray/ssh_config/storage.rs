//! Serialize local writers and publish a complete same-directory file only
//! after verifying the original contents and OpenSSH's interpretation.
use crate::{config, records};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

const MAX_BYTES: usize = 8 * 1024 * 1024;

fn check(meta: &fs::Metadata, private_config: bool) -> Result<()> {
    ensure!(records::plain(meta), "SSH 配置路径含符号链接或重解析点");
    #[cfg(windows)]
    let _ = private_config;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // A group-writable config remains private behind an owned 0700
        // directory. Never grant that exception to keys, locks or staging files.
        let allowed = meta.mode() & 0o022 == 0
            || (private_config && meta.is_file() && meta.mode() & 0o202 == 0o200);
        // SAFETY: geteuid has no preconditions and returns the caller's UID.
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && allowed,
            "SSH 配置属主或写权限不安全"
        );
        ensure!(
            !meta.is_file() || meta.nlink() == 1,
            "SSH 配置不应存在硬链接"
        );
    }
    Ok(())
}

/// Never follow a substituted key path or silently repair permissions. OpenSSH
/// still enforces its platform's private-key ACL rules at authentication time.
pub fn check_identity(home: &Path, alias: &str) -> Result<()> {
    let mut path = home.join(".ssh");
    for (part, key) in [("lanhub", false), (alias, false), ("id_ed25519", true)] {
        path.push(part);
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        check(&meta, false)?;
        if key {
            ensure!(meta.is_file(), "SSH 专用密钥路径不是普通文件");
            #[cfg(windows)]
            drop(open(&path, OpenOptions::new().read(true), false)?);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    meta.mode() & 0o477 == 0o400,
                    "SSH 专用密钥权限不安全，请仅允许当前用户读取"
                );
            }
        } else {
            ensure!(meta.is_dir(), "SSH 专用密钥目录无效");
        }
    }
    Ok(())
}

fn open(path: &Path, opts: &mut OpenOptions, private_config: bool) -> Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x0020_0000);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "SSH 配置不是普通文件");
    check(&meta, private_config)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the owned file handle and output buffer outlive this call.
        ensure!(
            unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0
                && info.nNumberOfLinks == 1,
            "无法确认 SSH 配置文件唯一性"
        );
    }
    Ok(file)
}

/// The worker runs in its private LANHub directory. Avoid adding lock files
/// to .ssh, where Include globs might otherwise treat them as configuration.
pub fn lock() -> Result<File> {
    let file = open(
        Path::new("ssh-config.lock"),
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false),
        false,
    )?;
    file.try_lock().context("正在修改 SSH 配置，请稍后重试")?;
    Ok(file)
}

pub fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let directory = path.parent().context("缺少 SSH 目录")?;
    let private_config = match directory.symlink_metadata() {
        Ok(meta) => {
            check(&meta, false)?;
            ensure!(meta.is_dir(), "SSH 目录无效");
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                path.ends_with(".ssh/config") && meta.mode() & 0o7777 == 0o700
            }
            #[cfg(windows)]
            {
                false
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match path.symlink_metadata() {
        Ok(meta) => {
            check(&meta, private_config)?;
            ensure!(meta.is_file(), "SSH 配置不是普通文件");
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let mut bytes = Vec::new();
    open(path, OpenOptions::new().read(true), private_config)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "SSH 配置过大");
    Ok(Some(bytes))
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
fn replace(path: &Path, temp: &Path) -> Result<()> {
    Ok(fs::rename(temp, path)?)
}

#[cfg(windows)]
fn replace(path: &Path, temp: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (dest, src) = (wide(path), wide(temp));
    // SAFETY: both NUL-terminated paths live across the call. ReplaceFileW
    // retains the original file's ACL instead of inheriting the staging ACL.
    if unsafe {
        ReplaceFileW(
            dest.as_ptr(),
            src.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn publish(
    path: &Path,
    before: Option<&[u8]>,
    bytes: &[u8],
    verify: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    ensure!(bytes.len() <= MAX_BYTES, "SSH 配置过大");
    let dir = path.parent().context("缺少 SSH 目录")?;
    if !dir.try_exists()? {
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700).create(dir)?;
        }
        #[cfg(windows)]
        builder.create(dir)?;
    }
    check(&dir.symlink_metadata()?, false)?;
    let target = dir.join(format!(".lanhub-{}.tmp", config::random_id()?));
    let mut file = open(
        &target,
        OpenOptions::new().create_new(true).write(true),
        false,
    )?;
    let temp = Temporary(target);
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    verify(&temp.0)?;
    ensure!(
        read(&temp.0)?.as_deref() == Some(bytes) && read(path)?.as_deref() == before,
        "SSH 配置已被其他程序修改，请刷新后重试"
    );
    if before.is_some() {
        ensure!(
            !path.symlink_metadata()?.permissions().readonly(),
            "SSH 配置为只读，未改动原文件"
        );
        replace(path, &temp.0)?;
    } else {
        // Atomic create-if-absent. Never replace a new config from another app.
        fs::hard_link(&temp.0, path)?;
    }
    drop(temp);
    #[cfg(unix)]
    {
        if let Ok(directory) = File::open(dir) {
            let _ = directory.sync_all();
        }
    }
    Ok(())
}
