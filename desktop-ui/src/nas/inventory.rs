//! Read only local mount metadata. Browsing an SMB server, bookmarking a
//! folder, and having a filesystem path that can be copied to are distinct.
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Share {
    pub(super) name: String,
    pub(super) source: String,
    pub(super) relative: PathBuf,
    // The actual local mount can include a GVfs account. Display source instead.
    pub(super) root: Option<PathBuf>,
    pub(super) uri: String,
    pub(super) server_open: bool,
}

fn component(s: &str) -> Option<&str> {
    (!matches!(s, "" | "." | "..")
        && !s.contains(['/', '\\', ':'])
        && !s.chars().any(char::is_control))
    .then_some(s)
}

fn host_name(host: &str) -> Option<String> {
    let (name, port) = if let Some(bracketed) = host.strip_prefix('[') {
        let (ip, tail) = bracketed.split_once(']')?;
        let address = ip.parse::<std::net::Ipv6Addr>().ok()?;
        let port = if tail.is_empty() {
            None
        } else {
            Some(tail.strip_prefix(':')?)
        };
        (format!("[{address}]"), port)
    } else {
        let (name, port) = host
            .split_once(':')
            .map_or((host, None), |(n, p)| (n, Some(p)));
        if name.is_empty()
            || name.len() > 255
            || name.starts_with(['.', '-'])
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return None;
        }
        (name.to_lowercase(), port)
    };
    match port {
        None | Some("445") => Some(name),
        Some(p) => {
            let port = p.parse::<u16>().ok()?;
            (port != 0).then(|| format!("{name}:{port}"))
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn decode(raw: &str) -> Option<String> {
    let mut result = Vec::with_capacity(raw.len());
    let mut bytes = raw.bytes();
    while let Some(b) = bytes.next() {
        result.push(if b == b'%' {
            let hi = char::from(bytes.next()?).to_digit(16)?;
            let lo = char::from(bytes.next()?).to_digit(16)?;
            (16 * hi + lo) as u8
        } else {
            b
        });
    }
    String::from_utf8(result).ok()
}

fn encode(s: &str) -> String {
    const HEX: &[u8] = b"0123456789ABCDEF";
    let mut result = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            result.push(char::from(b));
        } else {
            result.push('%');
            result.push(char::from(HEX[(b >> 4) as usize]));
            result.push(char::from(HEX[(b & 15) as usize]));
        }
    }
    result
}

impl Share {
    fn new(host: &str, share: Option<&str>) -> Option<Self> {
        let host = host_name(host)?;
        let mut source = format!("//{host}");
        let mut uri = format!("smb://{host}/");
        if let Some(s) = share {
            source.push('/');
            source.push_str(component(s)?);
            uri.push_str(&encode(s));
        }
        Some(Self {
            name: share.unwrap_or(&host).to_owned(),
            source,
            uri,
            relative: PathBuf::new(),
            root: None,
            server_open: false,
        })
    }

    #[cfg(any(target_os = "linux", test))]
    fn bookmark(line: &str) -> Option<Self> {
        let (raw, label) = line.split_once(' ').unwrap_or((line, ""));
        let path = raw.strip_prefix("smb://")?;
        if path.contains(['?', '#']) {
            return None;
        }
        let mut parts = path.strip_suffix('/').unwrap_or(path).split('/');
        let host = parts.next()?;
        let name = match parts.next() {
            None => None,
            Some(part) => Some(decode(part)?),
        };
        let mut item = Self::new(host, name.as_deref())?;
        for part in parts {
            let name = decode(part)?;
            item.relative.push(component(&name)?);
            item.uri.push('/');
            item.uri.push_str(&encode(&name));
            item.name = name;
        }
        let label = label.trim();
        if !label.is_empty() && !label.contains("://") && !label.chars().any(char::is_control) {
            item.name = label.to_owned();
        }
        Some(item)
    }

    fn mounted(mut self, root: Option<PathBuf>) -> Self {
        self.root = root;
        self.server_open = true;
        self
    }

    // A drive mapped directly to a subfolder starts there. Do not append
    // that folder again to its local filesystem path.
    fn extend_source(&mut self, part: &str) -> Option<()> {
        self.source.push('/');
        self.source.push_str(component(part)?);
        self.uri.push('/');
        self.uri.push_str(&encode(part));
        self.name = part.to_owned();
        Some(())
    }

    fn same_mount(&self, live: &Self) -> bool {
        self.root.is_some()
            && self.root == live.root
            && self.source.eq_ignore_ascii_case(&live.source)
    }
}

#[cfg(any(target_os = "linux", test))]
mod linux {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::fs;

    pub(super) fn mount_field(value: &str) -> String {
        value
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\012", "\n")
            .replace("\\134", "\\")
    }

    fn kernel_mounts(table: &str, gvfs: &Path) -> (Vec<Share>, bool) {
        let mut rows = Vec::<Share>::new();
        let mut fuse = false;
        for line in table.lines() {
            let Some((prefix, suffix)) = line.split_once(" - ") else {
                continue;
            };
            let mut fields = prefix.split_ascii_whitespace().skip(3);
            let (Some(root), Some(target)) = (fields.next(), fields.next()) else {
                continue;
            };
            let target = PathBuf::from(mount_field(target));
            let mut fs = suffix.split_ascii_whitespace();
            let kind = fs.next();
            if target == gvfs {
                fuse = kind == Some("fuse.gvfsd-fuse");
            }
            rows.retain(|row| row.root.as_ref() != Some(&target));
            if !matches!(kind, Some("cifs" | "smb3")) || !target.starts_with("/") {
                continue;
            }
            let Some(source) = fs.next().and_then(|s| s.strip_prefix("//")) else {
                continue;
            };
            let Some((host, name)) = source.trim_end_matches('/').split_once('/') else {
                continue;
            };
            if let Some(mut share) = Share::new(host, Some(&mount_field(name))) {
                // A bind of a subdirectory must not satisfy a bookmark for the whole share.
                if root != "/" {
                    let suffix = mount_field(root);
                    if !suffix.starts_with('/')
                        || suffix[1..]
                            .split('/')
                            .try_for_each(|part| share.extend_source(part))
                            .is_none()
                    {
                        continue;
                    }
                }
                rows.push(share.mounted(Some(target)));
            }
        }
        (rows, fuse)
    }

    fn gvfs_name(name: &str) -> Option<Share> {
        let mut host = None;
        let mut share = None;
        let mut port = None;
        for pair in name.strip_prefix("smb-share:")?.split(',') {
            let (key, value) = pair.split_once('=')?;
            match key {
                "server" if host.is_none() => host = Some(decode(value)?),
                "share" if share.is_none() => share = Some(decode(value)?),
                "port" if port.is_none() => port = Some(value),
                "user" | "domain" => (),
                _ => return None,
            }
        }
        let mut host = host?;
        if let Some(port) = port {
            host.push(':');
            host.push_str(port);
        }
        Share::new(&host, Some(&share?))
    }

    fn bytes(v: &Value) -> Option<String> {
        let mut bytes = v
            .as_array()?
            .iter()
            .map(|n| u8::try_from(n.as_u64()?).ok())
            .collect::<Option<Vec<_>>>()?;
        if bytes.pop() != Some(0) || bytes.contains(&0) {
            return None;
        }
        String::from_utf8(bytes).ok()
    }

    fn tracker_share(record: &Value, gvfs: &Path, fuse: bool) -> Option<Share> {
        let spec = &record[10][1];
        let field = |key: &str| bytes(&spec[key]["data"]);
        let mut host = field("server")?;
        if let Some(port) = field("port") {
            host.push(':');
            host.push_str(&port);
        }
        match field("type")?.as_str() {
            "smb-server" => Some(Share::new(&host, None)?.mounted(None)),
            "smb-share" => {
                let share = Share::new(&host, Some(&field("share")?))?;
                let root = bytes(&record[9]).map(PathBuf::from).filter(|path| {
                    fuse && path.parent() == Some(gvfs)
                        && path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("smb-share:"))
                });
                Some(share.mounted(root))
            }
            _ => None,
        }
    }

    #[cfg(target_os = "linux")]
    fn tracker() -> Option<Value> {
        use std::process::{Command, Stdio};
        let output = Command::new("/usr/bin/busctl")
            .args([
                "--user",
                "--timeout=4s",
                "--json=short",
                "call",
                "org.gtk.vfs.Daemon",
                "/org/gtk/vfs/mounttracker",
                "org.gtk.vfs.MountTracker",
                "ListMounts2",
                "b",
                "false",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        serde_json::from_slice(&output.stdout).ok()
    }

    #[cfg(target_os = "linux")]
    pub(super) fn live() -> Vec<Share> {
        let uid = rustix::process::getuid().as_raw();
        let gvfs = PathBuf::from(format!("/run/user/{uid}/gvfs"));
        let table = fs::read("/proc/self/mountinfo").unwrap_or_default();
        let (mut rows, fuse) = kernel_mounts(&String::from_utf8_lossy(&table), &gvfs);
        if let Some(value) = tracker()
            && let Some(entries) = value["data"][0].as_array()
        {
            rows.extend(
                entries
                    .iter()
                    .filter_map(|record| tracker_share(record, &gvfs, fuse)),
            );
        }
        if fuse && let Ok(dirs) = fs::read_dir(&gvfs) {
            // Only list the GVfs mount table itself. Never stat the remote folders.
            for entry in dirs.flatten() {
                let path = entry.path();
                if rows.iter().any(|s| s.root.as_ref() == Some(&path)) {
                    continue;
                }
                if let Some(item) = entry.file_name().to_str().and_then(gvfs_name) {
                    if let Some(missing) = rows.iter_mut().find(|row| {
                        row.root.is_none() && row.source.eq_ignore_ascii_case(&item.source)
                    }) {
                        missing.root = Some(path);
                    } else {
                        rows.push(item.mounted(Some(path)));
                    }
                }
            }
        }
        rows
    }

    // Preserve each bookmark as a shortcut. If two different mounts have the
    // same share name, never guess which account a bookmark should write to.
    fn merge(rows: &mut Vec<Share>, mut bookmark: Share) {
        let mut matches = rows.iter().filter(|r| {
            r.relative.as_os_str().is_empty()
                && r.source.eq_ignore_ascii_case(&bookmark.source)
                && r.server_open
        });
        if let Some(live) = matches.next() {
            if bookmark.relative.as_os_str().is_empty() {
                return;
            }
            if matches.next().is_none() {
                bookmark.root.clone_from(&live.root);
                bookmark.server_open = true;
            }
        }
        if !rows.iter().any(|r| {
            r.source.eq_ignore_ascii_case(&bookmark.source) && r.relative == bookmark.relative
        }) {
            rows.push(bookmark);
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn with_bookmarks() -> Vec<Share> {
        use std::io::Read;
        let mut rows = live();
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
        if let Some(config) = config {
            for version in ["gtk-3.0", "gtk-4.0"] {
                let path = config.join(version).join("bookmarks");
                if !path.is_file() {
                    continue;
                }
                let Ok(file) = fs::File::open(path) else {
                    continue;
                };
                let mut text = String::new();
                if file
                    .take(1024 * 1024 + 1)
                    .read_to_string(&mut text)
                    .is_err()
                    || text.len() > 1024 * 1024
                {
                    continue;
                }
                for entry in text.lines().filter_map(Share::bookmark).take(512) {
                    merge(&mut rows, entry);
                }
            }
        }
        rows
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn mounted_server_and_decoded_shortcuts_are_distinct() {
            let mut rows = vec![
                Share::new("NAS", None).unwrap().mounted(None),
                Share::new("nas", Some("文档"))
                    .unwrap()
                    .mounted(Some("/mnt/docs".into())),
            ];
            for line in [
                "smb://NAS/ 服务器",
                "smb://NAS/%E6%96%87%E6%A1%A3/",
                "smb://nas/文档/开发/QA%201 测试资料",
                "smb://NAS/文档/开发/QA%201/",
                "smb://nas/文档/100%25/",
                "smb://offline/demo/",
            ] {
                merge(&mut rows, Share::bookmark(line).unwrap());
            }
            assert_eq!(rows.len(), 5);
            assert!(rows[0].server_open && rows[0].root.is_none());
            assert_eq!(rows[2].name, "测试资料");
            assert_eq!(rows[2].relative, Path::new("开发/QA 1"));
            assert!(rows[2].same_mount(&rows[1]));
            assert_eq!(
                rows[2].uri,
                "smb://nas/%E6%96%87%E6%A1%A3/%E5%BC%80%E5%8F%91/QA%201"
            );
            assert_eq!(rows[3].relative, Path::new("100%"));
            assert!(rows[4].root.is_none() && !rows[4].server_open);
        }

        #[test]
        fn reject_credentials_traversal_and_invalid_escapes() {
            for line in [
                "smb://user:pw@nas/share",
                "smb://nas:0/share",
                "smb://nas/../data",
                "smb://nas/%2Fetc",
                "smb://nas/share/%2e%2E",
                "smb://nas/share/a%5Cb",
                "smb://nas/share/%00",
                "smb://nas/share/%FF",
                "smb://nas/share/%2",
                "smb://nas/share//etc",
                "smb://nas/share?q=secret",
                "file:///tmp",
            ] {
                assert!(Share::bookmark(line).is_none(), "{line}");
            }
            assert_eq!(
                Share::bookmark("smb://nas/share/%252e%252e")
                    .unwrap()
                    .relative,
                Path::new("%2e%2e")
            );
        }

        #[test]
        fn mountinfo_requires_correct_filesystem_and_unescapes_names() {
            let table = r"1 0 0:1 / /run/user/1/gvfs rw - fuse.gvfsd-fuse gvfsd-fuse rw
2 0 1:1 / /mnt/net\040drive rw - cifs //NAS/Team\040A rw,username=ignored
3 0 1:2 / /data rw - smb3 //nas/部门 rw
4 0 1:3 / /tmp rw - ext4 /dev/x rw";
            let (rows, fuse) = kernel_mounts(table, Path::new("/run/user/1/gvfs"));
            assert!(fuse);
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].source, "//nas/Team A");
            assert_eq!(rows[0].root.as_deref(), Some(Path::new("/mnt/net drive")));
            assert_eq!(rows[1].source, "//nas/部门");
            let moved = Share::new("other", Some("Team A"))
                .unwrap()
                .mounted(rows[0].root.clone());
            assert!(!rows[0].same_mount(&moved));
        }

        #[test]
        fn tracker_keeps_real_fuse_paths_but_does_not_publish_userinfo() {
            let gvfs = Path::new("/run/user/1/gvfs");
            let root = gvfs.join("smb-share:server=nas,share=部门,user=private");
            let name = gvfs_name(root.file_name().unwrap().to_str().unwrap()).unwrap();
            assert_eq!(name.source, "//nas/部门");
            let bytes = |s: &str| s.bytes().chain([0]).collect::<Vec<u8>>();
            let mut row = vec![Value::Null; 12];
            row[9] = json!(bytes(root.to_str().unwrap()));
            row[10] = json!([[],{"type":{"data":bytes("smb-share")},"server":{"data":bytes("nas")},"share":{"data":bytes("部门")}}]);
            let mut row = Value::Array(row);
            let item = tracker_share(&row, gvfs, true).unwrap();
            assert_eq!(item.root.as_ref(), Some(&root));
            assert_eq!(item.source, name.source);
            assert_eq!(item.uri, name.uri);
            assert!(tracker_share(&row, gvfs, false).unwrap().root.is_none());
            row[9] = json!(bytes("/tmp/smb-share:server=nas,share=部门"));
            assert!(tracker_share(&row, gvfs, true).unwrap().root.is_none());
            row[10][1]["type"]["data"] = json!(bytes("smb-server"));
            assert_eq!(tracker_share(&row, gvfs, true).unwrap().source, "//nas");
        }
    }
}

#[cfg(any(windows, target_os = "macos", test))]
fn unc(source: &str) -> Option<Share> {
    let path = source.replace('\\', "/");
    let mut parts = path.strip_prefix("//")?.trim_end_matches('/').split('/');
    let mut share = Share::new(parts.next()?, Some(parts.next()?))?;
    for part in parts {
        share.extend_source(part)?;
    }
    Some(share)
}

#[cfg(any(windows, test))]
fn drive_path(target: &str) -> Option<PathBuf> {
    let drive = target.trim_end_matches(['\\', '/']);
    if !matches!(drive.as_bytes(),[letter,b':'] if letter.is_ascii_alphabetic()) {
        return None;
    }
    Some(PathBuf::from(format!("{}\\", drive.to_ascii_uppercase())))
}

#[cfg(windows)]
fn current_mapping(path: &Path) -> Option<Share> {
    #[link(name = "mpr")]
    unsafe extern "system" {
        fn WNetGetConnectionW(local: *const u16, remote: *mut u16, length: *mut u32) -> u32;
    }
    let path = drive_path(path.to_str()?)?;
    let local = [u16::from(path.to_str()?.as_bytes()[0]), u16::from(b':'), 0];
    let mut remote = vec![0u16; 32768];
    let mut length = remote.len() as u32;
    // SAFETY: local is a terminated drive name. remote has length writable
    // UTF-16 code units and remains alive until this synchronous call returns.
    if unsafe { WNetGetConnectionW(local.as_ptr(), remote.as_mut_ptr(), &mut length) } != 0 {
        return None;
    }
    let end = remote.iter().position(|&c| c == 0)?;
    Some(unc(&String::from_utf16(&remote[..end]).ok()?)?.mounted(Some(path)))
}

#[cfg(target_os = "macos")]
fn mac_source(value: &str) -> Option<Share> {
    let raw = value
        .strip_prefix("smb:")
        .unwrap_or(value)
        .strip_prefix("//")?;
    let (server, share) = raw.split_once('/')?;
    let host = server.rsplit('@').next()?;
    let mut path = format!("//{host}");
    for part in share.trim_end_matches('/').split('/') {
        let decoded = decode(part).unwrap_or_else(|| part.to_owned());
        path.push('/');
        path.push_str(component(&decoded)?);
    }
    unc(&path)
}

// Copying a tree must not implicitly fetch a nested network or bind mount.
#[cfg(target_os = "linux")]
pub(super) fn contains_mount(roots: &[PathBuf]) -> std::io::Result<bool> {
    let table = std::fs::read_to_string("/proc/self/mountinfo")?;
    Ok(table
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .any(|raw| {
            let mount = PathBuf::from(linux::mount_field(raw));
            roots
                .iter()
                .any(|root| mount != *root && mount.starts_with(root))
        }))
}

pub(super) fn discover(mounts: &[Value]) -> Vec<Share> {
    #[cfg(target_os = "linux")]
    {
        let _ = mounts;
        linux::with_bookmarks()
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        mounts
            .iter()
            .filter(|entry| entry["protocol"] == "smb")
            .filter_map(|entry| {
                let target = entry["target"].as_str()?;
                let source = entry["source"].as_str()?;
                #[cfg(windows)]
                let (share, path) = (unc(source)?, drive_path(target)?);
                #[cfg(target_os = "macos")]
                let (share, path) = {
                    let path = PathBuf::from(target);
                    if path.parent() != Some(Path::new("/Volumes")) {
                        return None;
                    }
                    (mac_source(source)?, path)
                };
                Some(share.mounted(Some(path)))
            })
            .collect()
    }
}

pub(super) fn still_mounted(share: &Share) -> bool {
    let Some(root) = share.root.as_deref() else {
        return false;
    };
    #[cfg(target_os = "linux")]
    {
        let _ = root;
        linux::live().iter().any(|item| share.same_mount(item))
    }
    #[cfg(windows)]
    {
        current_mapping(root).is_some_and(|item| share.same_mount(&item))
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(output) = std::process::Command::new("/sbin/mount")
            .arg("-t")
            .arg("smbfs")
            .output()
        else {
            return false;
        };
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).lines().any(|line| {
                let Some((source, target)) = line.split_once(" on ") else {
                    return false;
                };
                let Some((target, _)) = target.rsplit_once(" (smbfs") else {
                    return false;
                };
                Path::new(target) == root
                    && mac_source(source).is_some_and(|live| {
                        share.same_mount(&live.mounted(Some(root.to_path_buf())))
                    })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_drive_roots_and_unc_never_become_relative_paths() {
        assert_eq!(drive_path("z:").unwrap(), Path::new("Z:\\"));
        for drive in ["C", "Z:folder", "Z:\\data", "1:", "\\\\nas\\share"] {
            assert!(drive_path(drive).is_none());
        }
        assert_eq!(unc("\\\\NAS\\Team").unwrap().source, "//nas/Team");
        assert!(unc("//user:pw@nas/share").is_none());
        let sub = unc("//NAS/Team/QA 1").unwrap();
        assert_eq!(sub.source, "//nas/Team/QA 1");
        assert!(sub.relative.as_os_str().is_empty());
        assert!(unc("//nas/Team/../admin").is_none());
    }
}
