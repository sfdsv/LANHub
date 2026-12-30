//! SFTP v3 for transfers and directory browsing. SSH options and authentication
//! are owned by OpenSSH. Never interpolate paths or aliases into a shell script.
mod inspection;
mod ssh;
pub use inspection::inspect_inbox;
mod wire;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{process::Command, sync::atomic::AtomicBool};
use wire::{ATTRS, DATA, EOF, HANDLE, MISSING, NAME, Packet, Wire, number, string};
mod config;
#[cfg(test)]
mod tests;
pub use config::aliases;
pub use config::aliases_from_config;
pub use ssh::{executable, resolve_with_config};
pub use ssh::{resolve, trust, validate_target};

#[cfg(all(any(test, feature = "test-server"), unix))]
pub const LOCAL_SERVER: &str = if cfg!(target_os = "macos") {
    "/usr/libexec/sftp-server"
} else {
    "/usr/lib/openssh/sftp-server"
};

const CHUNK: usize = 32 * 1024;
const MAX_IO: usize = 64 * CHUNK;
const OPEN: u8 = 3;
const CLOSE: u8 = 4;
const READ: u8 = 5;
const WRITE: u8 = 6;
const LSTAT: u8 = 7;
const OPENDIR: u8 = 11;
const READDIR: u8 = 12;
const REMOVE: u8 = 13;
const MKDIR: u8 = 14;
#[cfg(test)]
const RMDIR: u8 = 15;
const REALPATH: u8 = 16;
const RENAME: u8 = 18;

/// A protocol handle belongs to exactly one live SFTP session.
pub struct File(Vec<u8>);
pub struct Entry {
    pub name: String,
    pub attrs: Attrs,
}
#[derive(Clone, Debug)]
pub struct Attrs {
    pub size: u64,
    mode: u32,
}

impl Attrs {
    pub fn is_file(&self) -> bool {
        self.mode & 0o170000 == 0o100000
    }
    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }
    pub fn is_symlink(&self) -> bool {
        self.mode & 0o170000 == 0o120000
    }

    /// A directory listing includes all attributes inline, including optional
    /// uid/gid, timestamps and opaque extensions which LANHub does not use.
    fn decode(packet: &mut Packet) -> Result<Self> {
        let flags = packet.u32()?;
        ensure!(flags & !0x8000000f == 0, "未知的文件属性");
        let size = if flags & 1 != 0 { packet.u64()? } else { 0 };
        if flags & 2 != 0 {
            packet.u64()?;
        }
        let mode = if flags & 4 != 0 { packet.u32()? } else { 0 };
        if flags & 8 != 0 {
            packet.u64()?;
        }
        if flags & 0x80000000 != 0 {
            let count = packet.u32()?;
            ensure!(count <= 4096, "远端文件属性过多");
            for _ in 0..count {
                packet.string()?;
                packet.string()?;
            }
        }
        let attrs = Self { size, mode };
        ensure!(!attrs.is_file() || flags & 1 != 0, "缺少远端文件大小");
        Ok(attrs)
    }
}

fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

fn normalize(path: &str) -> Result<String> {
    ensure!(path.starts_with('/'), "需要远端绝对路径");
    let mut out = String::new();
    for part in path.split('/').filter(|p| !matches!(*p, "" | ".")) {
        ensure!(valid_name(part), "远端路径无效");
        out.push('/');
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('/');
    }
    Ok(out)
}

fn folder_path(raw: &str, home: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let windows = matches!(home.as_bytes(),[b'/', drive, b':']|[b'/', drive, b':', b'/', ..] if drive.is_ascii_alphabetic());
    if windows && matches!(bytes,[drive,b':',b'/'|b'\\',..] if drive.is_ascii_alphabetic()) {
        return normalize(&format!("/{}", raw.replace('\\', "/")));
    }
    if raw.starts_with('/') {
        return normalize(raw);
    }
    let tail = match raw {
        "~" => "",
        "" => "LANHub",
        _ if raw.starts_with("~/") => &raw[2..],
        _ if raw.starts_with('~') => bail!("远端目录无效"),
        _ => raw,
    };
    normalize(&format!("{home}/{tail}"))
}

fn path_field(path: &str) -> Result<Vec<u8>> {
    ensure!(normalize(path)? == path, "SFTP 路径不规范");
    let mut buf = Vec::new();
    string(&mut buf, path.as_bytes());
    Ok(buf)
}

pub struct Sftp<'a> {
    wire: Wire<'a>,
    home: Option<String>,
}

impl<'a> Sftp<'a> {
    pub fn connect(device: &Value) -> Result<Self> {
        Self::connect_with_browse_cancel(device, None)
    }

    pub fn connect_with_browse_cancel(
        device: &Value,
        cancel: Option<&'a AtomicBool>,
    ) -> Result<Self> {
        Self::start(&mut ssh::sftp_command(device)?, cancel)
    }

    /// Connect through the original alias using the exact endpoint returned
    /// by [resolve]. Callers must validate it against any saved authorization
    /// before calling. Pass a cancellation flag only for read-only operations.
    pub fn connect_pinned(
        device: &Value,
        endpoint: &str,
        cancel: Option<&'a AtomicBool>,
    ) -> Result<Self> {
        ensure!(
            !cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)),
            "已取消"
        );
        Self::start(&mut ssh::pinned_sftp_command(device, endpoint)?, cancel)
    }

    #[cfg(all(any(test, feature = "test-server"), unix))]
    pub fn local() -> Result<Self> {
        Self::start(&mut Command::new(LOCAL_SERVER), None)
    }

    fn start(command: &mut Command, browse_cancel: Option<&'a AtomicBool>) -> Result<Self> {
        Ok(Self {
            wire: Wire::start(command, browse_cancel)?,
            home: None,
        })
    }

    pub fn home(&mut self) -> Result<String> {
        if let Some(home) = &self.home {
            return Ok(home.clone());
        }
        let mut buf = Vec::new();
        string(&mut buf, b".");
        let mut reply = self.wire.request(REALPATH, buf)?;
        reply.expect(NAME)?;
        ensure!(reply.u32()? == 1, "无法确定远端主目录");
        let home = normalize(reply.text()?)?;
        self.home = Some(home.clone());
        Ok(home)
    }

    pub fn folder(&mut self, raw: &str) -> Result<String> {
        folder_path(raw, &self.home()?)
    }

    pub fn lstat(&mut self, path: &str) -> Result<Option<Attrs>> {
        let mut reply = self.wire.request(LSTAT, path_field(path)?)?;
        if reply.is_status(MISSING) {
            return Ok(None);
        }
        reply.expect(ATTRS)?;
        Ok(Some(Attrs::decode(&mut reply)?))
    }

    fn modify(&mut self, kind: u8, body: Vec<u8>) -> Result<()> {
        self.wire.request(kind, body)?.expect(wire::STATUS)
    }

    pub fn mkdir(&mut self, path: &str) -> Result<()> {
        let mut buf = path_field(path)?;
        number(&mut buf, 4);
        number(&mut buf, 0o700);
        self.modify(MKDIR, buf)
    }

    pub fn remove(&mut self, path: &str) -> Result<()> {
        self.modify(REMOVE, path_field(path)?)
    }

    #[cfg(test)]
    pub fn rmdir(&mut self, path: &str) -> Result<()> {
        self.modify(RMDIR, path_field(path)?)
    }

    /// The ordinary v3 rename fails on collision. Do not use OpenSSH's
    /// posix-rename extension, which would overwrite the destination.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let mut buf = path_field(from)?;
        buf.extend(path_field(to)?);
        self.modify(RENAME, buf)
    }

    /// Reject links at every level, even after a concurrent mkdir.
    fn walk_dir(&mut self, path: &str, create: bool) -> Result<String> {
        ensure!(normalize(path)? == path, "远端目录无效");
        let mut dir = String::new();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let next = format!("{dir}/{part}");
            let attrs = match self.lstat(&next)? {
                Some(attr) => attr,
                None if !create => break,
                None => {
                    let result = self.mkdir(&next);
                    match self.lstat(&next)? {
                        Some(attr) => attr,
                        None => {
                            result?;
                            bail!("新建目录不可访问");
                        }
                    }
                }
            };
            ensure!(
                !attrs.is_symlink() && attrs.is_dir(),
                "远端路径不是目录或存在符号链接"
            );
            dir = next;
        }
        if dir.is_empty() {
            dir.push('/');
        }
        Ok(dir)
    }

    pub fn mkdirs(&mut self, path: &str) -> Result<()> {
        self.walk_dir(path, true)?;
        Ok(())
    }

    pub fn require_dir(&mut self, path: &str) -> Result<()> {
        ensure!(self.walk_dir(path, false)? == path, "远端目录不存在");
        Ok(())
    }

    fn handle(&mut self, kind: u8, buf: Vec<u8>) -> Result<File> {
        let mut response = self.wire.request(kind, buf)?;
        response.expect(HANDLE)?;
        let handle = response.string()?;
        ensure!(handle.len() <= 256, "无效的 SFTP 文件句柄");
        Ok(File(handle.to_vec()))
    }

    fn open(&mut self, path: &str, flags: u32) -> Result<File> {
        let mut buf = path_field(path)?;
        number(&mut buf, flags);
        if flags & 8 != 0 {
            number(&mut buf, 4);
            number(&mut buf, 0o600);
        } else {
            ensure!(
                self.lstat(path)?.is_some_and(|a| a.is_file()),
                "只能打开普通文件"
            );
            number(&mut buf, 0);
        }
        self.handle(OPEN, buf)
    }

    pub fn open_read(&mut self, path: &str) -> Result<File> {
        self.open(path, 1)
    }
    pub fn open_write(&mut self, path: &str) -> Result<File> {
        self.open(path, 2)
    }
    pub fn open_new(&mut self, path: &str) -> Result<File> {
        self.open(path, 2 | 8 | 32)
    }

    pub fn close(&mut self, file: &File) -> Result<()> {
        let mut buf = Vec::new();
        string(&mut buf, &file.0);
        self.modify(CLOSE, buf)
    }

    /// Send up to 64 chunks as one batch. A short read is a contiguous prefix,
    /// never a concatenation of later blocks across an unfilled gap.
    pub fn read(&mut self, file: &File, offset: u64, len: usize) -> Result<Vec<u8>> {
        ensure!(
            len <= MAX_IO && offset.checked_add(len as u64).is_some(),
            "无效的 SFTP 读取长度"
        );
        if len == 0 {
            return Ok(Vec::new());
        }
        let mut batch = Vec::new();
        for pos in (0..len).step_by(CHUNK) {
            let mut buf = Vec::new();
            string(&mut buf, &file.0);
            buf.extend((offset + pos as u64).to_be_bytes());
            number(&mut buf, (len - pos).min(CHUNK) as u32);
            batch.push(buf);
        }
        let mut result = Vec::with_capacity(len);
        for mut reply in self.wire.batch(READ, batch)? {
            if reply.is_status(EOF) {
                break;
            }
            reply.expect(DATA)?;
            let data = reply.string()?;
            let maximum = (len - result.len()).min(CHUNK);
            ensure!(
                !data.is_empty() && data.len() <= maximum,
                "SFTP 返回无效数据长度"
            );
            result.extend_from_slice(data);
            if data.len() < maximum {
                break;
            }
        }
        Ok(result)
    }

    pub fn write(&mut self, file: &File, offset: u64, data: &[u8]) -> Result<()> {
        ensure!(
            data.len() <= MAX_IO && offset.checked_add(data.len() as u64).is_some(),
            "无效的 SFTP 写入长度"
        );
        if data.is_empty() {
            return Ok(());
        }
        let mut batch = Vec::new();
        for (index, payload) in data.chunks(CHUNK).enumerate() {
            let mut buf = Vec::with_capacity(payload.len() + file.0.len() + 16);
            string(&mut buf, &file.0);
            buf.extend((offset + (index * CHUNK) as u64).to_be_bytes());
            string(&mut buf, payload);
            batch.push(buf);
        }
        for mut reply in self.wire.batch(WRITE, batch)? {
            reply.expect(wire::STATUS)?;
        }
        Ok(())
    }

    /// Verification must reject any entry we cannot represent. Browsers may
    /// skip those names but must never use that filtered list for publication.
    pub fn list(&mut self, path: &str, cancelled: &dyn Fn() -> bool) -> Result<Vec<Entry>> {
        self.read_dir(path, false, cancelled)
    }

    pub fn list_visible(&mut self, path: &str, cancelled: &dyn Fn() -> bool) -> Result<Vec<Entry>> {
        self.read_dir(path, true, cancelled)
    }

    fn read_dir(
        &mut self,
        path: &str,
        browsing: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<Entry>> {
        ensure!(!cancelled(), "已取消");
        let dir = self.handle(OPENDIR, path_field(path)?)?;
        let entries = (|| -> Result<_> {
            let mut entries = Vec::new();
            let mut bytes = 0usize;
            loop {
                ensure!(!cancelled(), "已取消");
                let mut buf = Vec::new();
                string(&mut buf, &dir.0);
                let mut reply = self.wire.request(READDIR, buf)?;
                ensure!(!cancelled(), "已取消");
                if reply.is_status(EOF) {
                    break;
                }
                reply.expect(NAME)?;
                let count = reply.u32()?;
                ensure!((1..=65536).contains(&count), "远端目录条目数无效");
                for _ in 0..count {
                    let raw = reply.string()?.to_vec();
                    reply.string()?;
                    let attrs = Attrs::decode(&mut reply)?;
                    let name = String::from_utf8(raw);
                    if matches!(name.as_deref(), Ok(".") | Ok("..")) {
                        continue;
                    }
                    let Some(name) = name.ok().filter(|s| valid_name(s)) else {
                        if browsing {
                            continue;
                        }
                        bail!("远端目录中存在无效文件名");
                    };
                    bytes += name.len();
                    ensure!(
                        entries.len() < 200_000 && bytes <= 32 * 1024 * 1024,
                        "远端目录过大"
                    );
                    entries.push(Entry { name, attrs });
                }
            }
            Ok(entries)
        })();
        let closed = self.close(&dir);
        let result = entries?;
        closed?;
        Ok(result)
    }
}

impl Sftp<'_> {
    /// Only replace previously published metadata. File uploads always use rename.
    pub fn replace(&mut self, from: &str, to: &str) -> Result<()> {
        let mut buf = Vec::new();
        string(&mut buf, b"posix-rename@openssh.com");
        buf.extend(path_field(from)?);
        buf.extend(path_field(to)?);
        self.modify(200, buf)
    }
}

fn target_folder(device: &Value) -> Result<&str> {
    match &device["folder"] {
        Value::Null => Ok("~/LANHub"),
        val => val.as_str().context("远端接收目录无效"),
    }
}

/// Write a unique temporary file and read its bytes back before removing it.
pub fn probe(device: &Value) -> Result<String> {
    let mut s = Sftp::connect(device)?;
    let folder = s.folder(target_folder(device)?)?;
    s.mkdirs(&folder)?;
    let mut sample = [0; 32];
    getrandom::getrandom(&mut sample).map_err(|_| anyhow::anyhow!("无法生成测试数据"))?;
    let tag: String = sample[..12].iter().map(|b| format!("{b:02x}")).collect();
    let path = format!("{}/.lanhub-probe-{tag}.tmp", folder.trim_end_matches('/'));
    let file = s.open_new(&path)?;
    let result = (|| -> Result<()> {
        let write = s.write(&file, 0, &sample);
        let close = s.close(&file);
        write?;
        close?;
        let file = s.open_read(&path)?;
        let read = s.read(&file, 0, sample.len() + 1);
        let close = s.close(&file);
        ensure!(read? == sample, "测试文件内容不匹配");
        close
    })();
    s.remove(&path).context("远端测试文件清理失败")?;
    result?;
    Ok(format!(
        "连接成功，远端目录 {folder} 可读写。测试文件已删除。"
    ))
}

/// The folder editor falls back to the nearest existing ancestor. A history
/// lookup must fail if the exact requested destination has disappeared.
pub fn browse(device: &Value, show_files: bool) -> Result<Value> {
    let mut s = Sftp::connect(device)?;
    let target = s.folder(target_folder(device)?)?;
    let path = s.walk_dir(&target, false)?;
    ensure!(!show_files || path == target, "远程目录已移动或不存在");
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for entry in s.list_visible(&path, &|| false)? {
        if entry.attrs.is_dir() {
            folders.push(entry.name);
        } else if show_files && entry.attrs.is_file() {
            files.push(entry.name);
        }
        ensure!(
            folders.len() + files.len() <= 5000,
            "此目录项目过多，请指定更具体的目录"
        );
    }
    folders.sort_by_cached_key(|s| s.to_lowercase());
    let parent = path
        .rsplit_once('/')
        .map(|(p, _)| p)
        .filter(|p| !p.is_empty())
        .unwrap_or("/");
    let mut result = json!({"path":path,"parent":parent,"folders":folders});
    if show_files {
        files.sort_by_cached_key(|s| s.to_lowercase());
        result["files"] = json!(files);
    }
    Ok(result)
}
