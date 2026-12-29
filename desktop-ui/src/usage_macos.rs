//! Keep the directory descriptor pinned while enumerating. Never descend
//! through a symbolic link or cross into another volume.
use super::*;
use std::{
    ffi::{CStr, CString},
    fs::{File, OpenOptions},
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
};

fn filesystem(path: &Path) -> io::Result<libc::statfs> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    let mut data = std::mem::MaybeUninit::uninit();
    // SAFETY: statfs initializes the complete record on success.
    unsafe {
        if libc::statfs(name.as_ptr(), data.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(data.assume_init())
    }
}
pub(super) fn volume(path: &Path) -> io::Result<Volume> {
    let f = filesystem(path)?;
    Ok(Volume {
        total: f.f_blocks.saturating_mul(f.f_bsize.into()),
        available: f.f_bavail.saturating_mul(f.f_bsize.into()),
    })
}
pub(super) fn check(path: &Path) -> io::Result<()> {
    for p in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let m = p.symlink_metadata()?;
        if !(m.is_file() || m.is_dir()) || filesystem(p)?.f_flags & libc::MNT_LOCAL as u32 == 0 {
            return Err(invalid(
                "仅支持本地普通文件或目录，请勿选择符号链接和网络卷",
            ));
        }
    }
    Ok(())
}
pub(super) fn same(entry: &Entry) -> bool {
    entry.path.symlink_metadata().is_ok_and(|m| {
        entry.stamp
            == Stamp {
                device: m.dev(),
                inode: m.ino(),
                modified: [m.ctime() as u64, m.ctime_nsec() as u64],
            }
            && m.is_dir() == entry.is_dir
            && (entry.is_dir || (m.is_file() && m.len() == entry.apparent))
    })
}
pub(super) struct Tree {
    root: PathBuf,
    file: File,
    device: u64,
}
impl Tree {
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY)
            .open(path)?;
        Ok(Self {
            root: path.into(),
            device: file.metadata()?.dev(),
            file,
        })
    }
    pub(super) fn open(&self, path: &Path) -> io::Result<Cursor> {
        let rel = path
            .strip_prefix(&self.root)
            .map_err(|_| invalid("路径超出扫描范围"))?;
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(invalid("无效子目录"));
        }
        let name = CString::new(if rel.as_os_str().is_empty() {
            b".".as_slice()
        } else {
            rel.as_os_str().as_bytes()
        })?;
        // SAFETY: file and name remain live, ownership moves to fdopendir only on success.
        unsafe {
            let fd = libc::openat(
                self.file.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY | libc::O_CLOEXEC,
            );
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            let file = File::from_raw_fd(fd);
            if file.metadata()?.dev() != self.device {
                return Err(invalid("卷已变更"));
            }
            let dir = libc::fdopendir(fd);
            if dir.is_null() {
                return Err(io::Error::last_os_error());
            }
            let _ = file.into_raw_fd();
            Ok(Cursor {
                dir,
                device: self.device,
            })
        }
    }
}
pub(super) struct Cursor {
    dir: *mut libc::DIR,
    device: u64,
}
// SAFETY: Cursor exclusively owns DIR, and next requires exclusive access.
unsafe impl Send for Cursor {}
impl Drop for Cursor {
    fn drop(&mut self) {
        unsafe {
            libc::closedir(self.dir);
        }
    }
}
impl Cursor {
    pub(super) fn next(&mut self) -> Next {
        // SAFETY: each dirent is consumed before the next readdir, and fstatat
        // fills the stat buffer only on success. No symlink is followed.
        unsafe {
            *libc::__error() = 0;
            let name = loop {
                let entry = libc::readdir(self.dir);
                if entry.is_null() {
                    return if *libc::__error() == 0 {
                        Next::End
                    } else {
                        Next::Error
                    };
                }
                let name = CStr::from_ptr((*entry).d_name.as_ptr());
                if !matches!(name.to_bytes(), b"." | b"..") {
                    break name;
                }
            };
            let mut stat = std::mem::MaybeUninit::uninit();
            if libc::fstatat(
                libc::dirfd(self.dir),
                name.as_ptr(),
                stat.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            ) != 0
            {
                return Next::Error;
            }
            let m = stat.assume_init();
            let kind = m.st_mode & libc::S_IFMT;
            if m.st_dev as u32 as u64 != self.device
                || !matches!(kind, libc::S_IFREG | libc::S_IFDIR)
            {
                return Next::Skip;
            }
            Next::Item(Item {
                name: OsString::from_vec(name.to_bytes().to_vec()),
                dir: kind == libc::S_IFDIR,
                stamp: Stamp {
                    device: self.device,
                    inode: m.st_ino,
                    modified: [m.st_ctime as u64, m.st_ctime_nsec as u64],
                },
                bytes: (m.st_blocks.max(0) as u64).saturating_mul(512),
                apparent: m.st_size.max(0) as u64,
                key: (kind == libc::S_IFREG && m.st_nlink > 1).then_some(m.st_ino),
            })
        }
    }
}
