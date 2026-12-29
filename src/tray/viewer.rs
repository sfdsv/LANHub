//! User-initiated local viewing. Receipts authorize no program or command line.
use crate::{config, records};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

#[cfg(windows)]
fn local_drive(path: &Path) -> Result<()> {
    use std::path::Prefix;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        anyhow::bail!("只支持本机盘符");
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        anyhow::bail!("不允许访问 UNC 或设备路径");
    };
    // Validate the drive before any metadata lookup could contact a network host.
    let drive = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: drive is a local, NUL-terminated UTF-16 root.
    let kind = unsafe { GetDriveTypeW(drive.as_ptr()) };
    ensure!(matches!(kind, 2 | 3 | 6), "不允许访问网络驱动器");
    if path.file_name().is_some() {
        let text = path.to_str().context("无效的接收路径")?.replace('\\', "/");
        ensure!(
            records::local_path(&format!("/{text}"), true).is_some(),
            "接收路径无效"
        );
    }
    Ok(())
}

/// Check ancestor directories from root to leaf, rejecting symlinks and reparse points.
pub fn check_destination(path: &Path) -> Result<fs::Metadata> {
    ensure!(
        path.is_absolute() && !path.components().any(|part| part == Component::ParentDir),
        "只允许本机绝对路径"
    );
    #[cfg(windows)]
    local_drive(path)?;
    let mut ancestors: Vec<_> = path.ancestors().collect();
    ancestors.reverse();
    for dir in &ancestors[..ancestors.len() - 1] {
        let meta = dir.symlink_metadata().context("上级目录不可用")?;
        ensure!(
            meta.is_dir() && records::plain(&meta),
            "不允许通过链接打开目录"
        );
    }
    let meta = path
        .symlink_metadata()
        .context("文件或目录已移走或不可用")?;
    ensure!(
        records::plain(&meta) && (meta.is_file() || meta.is_dir()),
        "仅允许普通文件或目录"
    );
    Ok(meta)
}

fn receipt_dir(home: &Path, create: bool) -> Result<PathBuf> {
    ensure!(check_destination(home)?.is_dir(), "用户目录不可用");
    let mut dir = home.to_owned();
    for part in ["LANHub", ".receipts"] {
        dir.push(part);
        if create {
            let builder = fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            if let Err(error) = builder.create(&dir)
                && error.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(error.into());
            }
        }
        let info = dir.symlink_metadata().context("接收记录目录不可用")?;
        ensure!(
            info.is_dir() && records::plain(&info),
            "接收记录目录不允许使用链接"
        );
    }
    Ok(dir)
}

/// Create only our two private mailbox directories when first enabling receipts.
pub fn receipts(create: bool) -> Result<PathBuf> {
    receipt_dir(&config::home()?, create)
}

/// File-only allowlist. Everything else is selected in the file manager.
fn direct(path: &Path, meta: &fs::Metadata) -> bool {
    if meta.is_dir() {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return false;
        }
    }
    let ext = path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default();
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "txt" | "log" | "png" | "jpg" | "jpeg" | "bmp" | "webp" | "gif"
    )
}

#[cfg(any(target_os = "linux", all(unix, test)))]
fn file_uri(path: &Path) -> String {
    use std::{fmt::Write, os::unix::ffi::OsStrExt};
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte as char);
        } else {
            write!(uri, "%{byte:02X}").unwrap();
        }
    }
    uri
}

#[cfg(target_os = "macos")]
fn launch(path: &Path, reveal: bool) -> Result<()> {
    let mut cmd = std::process::Command::new("/usr/bin/open");
    if reveal {
        cmd.arg("-R");
    } else if path.is_dir() {
        cmd.args(["-a", "Finder"]);
    }
    ensure!(cmd.arg(path).status()?.success(), "Finder 无法打开该位置");
    Ok(())
}
#[cfg(target_os = "linux")]
fn launch(path: &Path, reveal: bool) -> Result<()> {
    use std::process::{Command, Stdio};
    let uri = file_uri(path);
    let mut command = if reveal {
        let mut cmd = Command::new("/usr/bin/gdbus");
        cmd.args([
            "call",
            "--session",
            "--timeout",
            "5",
            "--dest",
            "org.freedesktop.FileManager1",
            "--object-path",
            "/org/freedesktop/FileManager1",
            "--method",
            "org.freedesktop.FileManager1.ShowItems",
        ])
        .arg(json!([uri]).to_string())
        .arg("");
        cmd
    } else {
        let mut cmd = Command::new("/usr/bin/gio");
        cmd.arg("open").arg(uri);
        cmd
    };
    let status = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    ensure!(status.success(), "文件管理器无法打开指定项目");
    Ok(())
}

#[cfg(windows)]
fn launch(path: &Path, reveal: bool) -> Result<()> {
    use std::{
        os::windows::ffi::OsStrExt,
        ptr::{null, null_mut},
    };
    use windows_sys::{
        Win32::{
            System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            UI::{
                Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems, ShellExecuteW},
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
        core::w,
    };
    let raw: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: raw is the validated local UTF-16 name. The shell receives a PIDL
    // for selection, avoiding interpretation of a filename as Explorer switches.
    let success = unsafe {
        let init = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
        ensure!(init >= 0, "无法初始化 Windows 文件管理器");
        let ok = if reveal {
            let item = ILCreateFromPathW(raw.as_ptr());
            if item.is_null() {
                false
            } else {
                let result = SHOpenFolderAndSelectItems(item, 0, null(), 0);
                ILFree(item);
                result >= 0
            }
        } else {
            ShellExecuteW(
                null_mut(),
                w!("open"),
                raw.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            ) as isize
                > 32
        };
        CoUninitialize();
        ok
    };
    ensure!(success, "文件管理器无法打开指定项目");
    Ok(())
}

/// Called only for a freshly verified LANHub drive, never a receipt path.
#[cfg(windows)]
pub fn open_mount(target: &str) -> Result<()> {
    ensure!(
        matches!(target.as_bytes(), [b'D'..=b'Z', b':']),
        "挂载盘符无效"
    );
    launch(&PathBuf::from(format!("{target}\\")), false)
}

pub fn open_dir(path: &Path) -> Result<()> {
    ensure!(check_destination(path)?.is_dir(), "接收目录不可用");
    launch(path, false)
}

/// Always re-read the receipt. Never accept a destination supplied by the renderer.
fn resolve(dir: &Path, req: &Value) -> Result<(PathBuf, bool)> {
    let id = req["record"]
        .as_str()
        .filter(|s| records::identifier(s))
        .context("收件记录参数无效")?;
    let index = req["index"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .context("收件记录序号无效")?;
    let folder = req["folder"].as_bool().context("收件记录参数无效")?;
    let entry = records::incoming(&dir.join(format!("{id}.json"))).context("收件记录无效")?;
    let path = PathBuf::from(entry["paths"][index].as_str().context("收件记录序号无效")?);
    let info = check_destination(&path)?;
    let reveal = folder || !direct(&path, &info);
    Ok((path, reveal))
}

pub fn open_received(req: &Value) -> Result<Value> {
    let (path, reveal) = resolve(&receipts(false)?, req)?;
    launch(&path, reveal)?;
    Ok(json!(if reveal { "revealed" } else { "opened" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempHome(PathBuf);
    impl TempHome {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = (if cfg!(target_os = "macos") {
                std::env::temp_dir().canonicalize().unwrap()
            } else {
                std::env::temp_dir()
            })
            .join(format!(
                "lanhub-viewer-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sftp(path: &Path) -> String {
        let text = path.to_str().unwrap().replace('\\', "/");
        if cfg!(windows) {
            format!("/{text}")
        } else {
            text
        }
    }

    #[test]
    fn local_document_and_reveal_only_types() {
        let home = TempHome::new();
        let dir = receipt_dir(&home.0, true).unwrap();
        assert_eq!(receipt_dir(&home.0, false).unwrap(), dir);
        let names = [
            "图片 1.PNG",
            "run.exe",
            "shortcut.lnk",
            "app.desktop",
            "code.cmd",
            "target.url",
        ];
        let mut paths = vec![];
        for name in names {
            let path = home.0.join(name);
            fs::write(&path, b"test").unwrap();
            paths.push(sftp(&path));
        }
        paths.push(sftp(&home.0));
        let id = "e".repeat(32);
        let file = dir.join(format!("{id}.json"));
        fs::write(
            &file,
            json!({"v":1,"sender":"电脑","paths":paths}).to_string(),
        )
        .unwrap();
        let mut req = json!({"record":id, "folder":false, "index":0,"path":"/ignored"});
        for (i, name) in names.iter().enumerate() {
            req["index"] = i.into();
            let (target, reveal) = resolve(&dir, &req).unwrap();
            assert_eq!(target, home.0.join(name));
            assert_eq!(reveal, i != 0);
        }
        req["index"] = names.len().into();
        assert_eq!(resolve(&dir, &req).unwrap(), (home.0.clone(), false));
        req["folder"] = true.into();
        assert!(resolve(&dir, &req).unwrap().1);
        for index in [json!(-1), json!(true), json!(99)] {
            req["index"] = index;
            assert!(resolve(&dir, &req).is_err());
        }
        req["index"] = 0.into();
        fs::remove_file(home.0.join(names[0])).unwrap();
        assert!(resolve(&dir, &req).is_err());
        assert!(resolve(&dir, &json!({"record":"../wrong","folder":true,"index":0})).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn no_links_or_executables_and_quoted_uris() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = TempHome::new();
        let path = home.0.join("script.txt");
        fs::write(&path, b"test").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!direct(&path, &check_destination(&path).unwrap()));
        let alias = home.0.join("LANHub");
        symlink(&home.0, &alias).unwrap();
        assert!(receipt_dir(&home.0, true).is_err());
        assert!(!home.0.join(".receipts").exists());
        assert!(check_destination(&alias.join("script.txt")).is_err());
        assert!(check_destination(&alias).is_err());
        assert!(check_destination(Path::new("/tmp/../tmp")).is_err());
        assert_eq!(
            file_uri(Path::new("/tmp/A#', %中")),
            "file:///tmp/A%23%27%2C%20%25%E4%B8%AD"
        );
    }

    #[cfg(windows)]
    #[test]
    fn reject_nonlocal_or_device_paths() {
        for path in [
            r"\\host\share\file.txt",
            r"\\?\C:\file.txt",
            r"\\.\CON",
            r"C:local",
        ] {
            assert!(check_destination(Path::new(path)).is_err());
        }
    }
}
