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
fn capacity(f: &libc::statfs) -> Volume {
    Volume {
        total: f.f_blocks.saturating_mul(f.f_bsize.into()),
        available: f.f_bavail.saturating_mul(f.f_bsize.into()),
    }
}
pub(super) fn volume(path: &Path) -> io::Result<Volume> {
    Ok(capacity(&filesystem(path)?))
}

fn mount_matches(path: &Path, mount: &[u8], kind: &[u8], source: &[u8]) -> bool {
    // The inventory and fstatfs both supply the kernel's f_mntonname spelling.
    // Compare path components without lossy UTF-8 conversion or following links.
    path == Path::new(OsStr::from_bytes(mount))
        && (kind == b"smbfs" || source.starts_with(b"lanhub-sshfs-"))
}

pub(super) fn mounted_volume(path: &Path) -> io::Result<Volume> {
    // Run only in the timed capacity helper. After unmount, the empty local
    // directory can still exist. Check identity and size on the same handle.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY)
        .open(path)?;
    let mut data = std::mem::MaybeUninit::uninit();
    // SAFETY: the descriptor stays valid during fstatfs. On success the three
    // names in the initialized record are NUL-terminated by the kernel.
    unsafe {
        if libc::fstatfs(file.as_raw_fd(), data.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let f = data.assume_init();
        if !mount_matches(
            path,
            CStr::from_ptr(f.f_mntonname.as_ptr()).to_bytes(),
            CStr::from_ptr(f.f_fstypename.as_ptr()).to_bytes(),
            CStr::from_ptr(f.f_mntfromname.as_ptr()).to_bytes(),
        ) {
            return Err(invalid("挂载点已变化"));
        }
        Ok(capacity(&f))
    }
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
                exhausted: false,
            })
        }
    }
}
pub(super) struct Cursor {
    dir: *mut libc::DIR,
    device: u64,
    exhausted: bool,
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
    // Unlike a failed fstatat, a readdir error need not advance the stream.
    // Report it once and let the walker continue with the parent directory.
    fn finish(&mut self, errno: i32) -> Next {
        self.exhausted = true;
        if errno == 0 { Next::End } else { Next::Error }
    }

    pub(super) fn next(&mut self) -> Next {
        if self.exhausted {
            return Next::End;
        }
        // SAFETY: each dirent is consumed before the next readdir, and fstatat
        // fills the stat buffer only on success. No symlink is followed.
        unsafe {
            let name = loop {
                *libc::__error() = 0;
                let entry = libc::readdir(self.dir);
                if entry.is_null() {
                    return self.finish(*libc::__error());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_directory_read_ends_the_stream() {
        let root = std::env::temp_dir().canonicalize().unwrap();
        let mut cursor = Tree::new(&root).unwrap().open(&root).unwrap();
        assert!(matches!(cursor.finish(libc::EIO), Next::Error));
        assert!(matches!(cursor.next(), Next::End));
    }

    #[test]
    fn capacity_requires_an_existing_network_mount_root() {
        let path = Path::new("/Volumes/研发 文档/");
        let mount = "/Volumes/研发 文档".as_bytes();
        assert!(mount_matches(path, mount, b"smbfs", b"//nas/docs"));
        assert!(mount_matches(path, mount, b"macfuse", b"lanhub-sshfs-test"));
        assert!(!mount_matches(path, b"/", b"apfs", b"/dev/disk1"));
        assert!(!mount_matches(path, mount, b"apfs", b"/dev/disk1"));
        assert!(!mount_matches(path, b"/Volumes", b"smbfs", b"//nas/other"));
        let root = std::env::temp_dir().canonicalize().unwrap();
        assert!(mounted_volume(&root).is_err());
    }
}
