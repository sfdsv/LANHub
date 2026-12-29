//! Resumable SFTP uploads. Never expose a top-level item until it verifies.
use crate::{
    records::RECEIPT_BYTES,
    sftp::{self, Sftp},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env,
    fmt::Write as _,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Read, Seek},
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

const CHUNK: usize = 128 * 1024;
const MAX_SUFFIX: u32 = 9999;

/// Match the name used for existing LANHub directory staging tokens and receipts.
pub fn hostname() -> Result<String> {
    #[cfg(unix)]
    {
        let mut bytes = [0u8; 256];
        // SAFETY: gethostname writes at most the supplied capacity.
        if unsafe { libc::gethostname(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(std::ffi::CStr::from_bytes_until_nul(&bytes)?
            .to_str()?
            .into())
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetComputerNameExW(format: u32, name: *mut u16, length: *mut u32) -> i32;
        }
        let mut buf = [0u16; 256];
        let mut size = buf.len() as u32;
        // SAFETY: ComputerNamePhysicalDnsHostname (5) returns the host label,
        // and size is in UTF-16 code units excluding the NUL on success.
        if unsafe { GetComputerNameExW(5, buf.as_mut_ptr(), &mut size) } == 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(String::from_utf16(&buf[..size as usize])?)
    }
}

fn check(cancelled: &dyn Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "传输已取消").into());
    }
    Ok(())
}

/// The transfer layer owns the precise boundary around top-level RENAME.
/// A journal must persist intent before that request can leave the process.
pub trait Checkpoint {
    fn ready(&self, stamp: &[u8; 32]) -> Result<String>;
    fn invalid_source(&self);
    fn publishing(&self, path: &str) -> Result<()>;
    fn rejected(&self) -> Result<()>;
    fn published(&self, next: Option<(&Path, &[u8; 32])>) -> Result<()>;
}

struct Progress<'a> {
    done: u64,
    total: u64,
    report: &'a mut dyn FnMut(u64, u64, &str),
    cancelled: &'a dyn Fn() -> bool,
    journal: Option<&'a dyn Checkpoint>,
    stamps: Vec<[u8; 32]>,
}

impl Progress<'_> {
    /// A callback can request cancellation, including immediately before publication.
    fn advance(&mut self, bytes: u64, label: &str) -> Result<()> {
        self.done += bytes;
        (self.report)(self.done, self.total, label);
        check(self.cancelled)
    }
}

#[derive(Debug, PartialEq)]
struct Node {
    path: PathBuf,
    relative: String,
    dir: bool,
    size: u64,
    mtime_ns: i128,
    identity: [u64; 4],
}

fn identity(info: &Metadata) -> [u64; 4] {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        [
            info.dev(),
            info.ino(),
            info.ctime() as u64,
            info.ctime_nsec() as u64,
        ]
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        [
            info.creation_time(),
            info.last_write_time(),
            info.file_attributes() as u64,
            0,
        ]
    }
}

fn is_link(info: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        info.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(unix)]
    {
        info.is_symlink()
    }
}

fn stamp(info: &Metadata) -> Result<i128> {
    Ok(match info.modified()?.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    })
}

fn name(path: &Path) -> Result<&str> {
    let text = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("本地文件名无效")?;
    ensure!(
        !text.contains(['/', '\\']) && !text.chars().any(|c| c.is_ascii_control()),
        "本地文件名无效"
    );
    Ok(text)
}

/// Expand a user-home prefix without canonicalizing away symlinks or junctions.
pub fn normalized_path(raw: &str) -> Result<PathBuf> {
    ensure!(!raw.is_empty(), "本地路径无效");
    let input = Path::new(raw);
    let path = if let Ok(tail) = input.strip_prefix("~") {
        env::home_dir().context("无法确定主目录")?.join(tail)
    } else {
        input.to_owned()
    };
    let mut result = PathBuf::new();
    for part in std::path::absolute(path)?.components() {
        if part == Component::ParentDir {
            result.pop();
        } else {
            result.push(part);
        }
    }
    name(&result)?;
    Ok(result)
}

fn absolute(raw: &str) -> Result<PathBuf> {
    let result = normalized_path(raw)?;
    for parent in result.ancestors().skip(1) {
        ensure!(
            !is_link(&parent.symlink_metadata()?),
            "不支持通过符号链接上传"
        );
    }
    Ok(result)
}

/// Limit retained metadata across the whole selection, including siblings
/// waiting on the traversal stack. File payloads are streamed separately.
const MAX_NODES: usize = 250_000;
const MAX_PATH_BYTES: usize = 48 * 1024 * 1024;

#[derive(Default)]
struct ScanBudget {
    nodes: usize,
    bytes: usize,
}

impl ScanBudget {
    fn reserve(&mut self, path: &Path, relative: &str) -> Result<()> {
        self.nodes += 1;
        self.bytes = self
            .bytes
            .saturating_add(path.as_os_str().len())
            .saturating_add(relative.len());
        ensure!(
            self.nodes <= MAX_NODES && self.bytes <= MAX_PATH_BYTES,
            "所选目录项目过多或路径总长度过大，请分批发送"
        );
        Ok(())
    }
}

/// Preflight and verification iterate in the same sorted preorder without
/// retaining a second complete copy of a directory tree.
fn visit(
    root: &Path,
    cancelled: &dyn Fn() -> bool,
    budget: &mut ScanBudget,
    mut accept: impl FnMut(Node) -> Result<()>,
) -> Result<()> {
    let root_name = name(root)?;
    budget.reserve(root, root_name)?;
    let mut stack = vec![(root.to_owned(), root_name.to_owned())];
    while let Some((path, relative)) = stack.pop() {
        check(cancelled)?;
        let info = path.symlink_metadata().context("无法读取本地路径")?;
        ensure!(!is_link(&info), "不支持上传符号链接");
        let dir = info.is_dir();
        ensure!(dir || info.is_file(), "仅支持上传普通文件和目录");
        if dir {
            let start = stack.len();
            for entry in fs::read_dir(&path).context("无法读取本地目录")? {
                check(cancelled)?;
                let child = entry?.path();
                let label = format!("{relative}/{}", name(&child)?);
                budget.reserve(&child, &label)?;
                stack.push((child, label));
            }
            stack[start..].sort_unstable_by(|a, b| b.1.cmp(&a.1));
        }
        accept(Node {
            path,
            relative,
            dir,
            size: if dir { 0 } else { info.len() },
            // Windows may delay directory timestamp updates. Child membership
            // is represented by the subsequent nodes.
            mtime_ns: if dir { 0 } else { stamp(&info)? },
            identity: identity(&info),
        })?;
    }
    Ok(())
}

fn scan(root: &Path, cancelled: &dyn Fn() -> bool, budget: &mut ScanBudget) -> Result<Vec<Node>> {
    let mut nodes = Vec::with_capacity(1);
    visit(root, cancelled, budget, |node| {
        nodes.push(node);
        Ok(())
    })?;
    Ok(nodes)
}

/// A suffix digest allows each confirmed rename to advance the recovery
/// boundary in constant time without hashing or rewriting the source list.
/// File bytes are still checked separately by the normal resume protocol.
fn hash_source(digest: &mut Sha256, node: &Node) -> Result<()> {
    let path = node.path.to_str().context("本地路径无效")?;
    digest.update((path.len() as u64).to_le_bytes());
    digest.update(path.as_bytes());
    digest.update([u8::from(node.dir)]);
    digest.update(node.size.to_le_bytes());
    digest.update(node.mtime_ns.to_le_bytes());
    for id in node.identity {
        digest.update(id.to_le_bytes());
    }
    Ok(())
}

pub fn selection_stamp(paths: &[String], cancelled: &dyn Fn() -> bool) -> Result<[u8; 32]> {
    let mut tail = [0; 32];
    let mut budget = ScanBudget::default();
    for path in paths.iter().rev() {
        check(cancelled)?;
        let mut digest = Sha256::new();
        digest.update(tail);
        visit(&absolute(path)?, cancelled, &mut budget, |node| {
            hash_source(&mut digest, &node)
        })?;
        tail = digest.finalize().into();
    }
    Ok(tail)
}

fn selection_stamps(trees: &[Vec<Node>], cancelled: &dyn Fn() -> bool) -> Result<Vec<[u8; 32]>> {
    let mut stamps = Vec::with_capacity(trees.len());
    let mut tail = [0; 32];
    for tree in trees.iter().rev() {
        let mut digest = Sha256::new();
        digest.update(tail);
        for node in tree {
            check(cancelled)?;
            hash_source(&mut digest, node)?;
        }
        tail = digest.finalize().into();
        stamps.push(tail);
    }
    stamps.reverse();
    Ok(stamps)
}

/// Legacy json.dumps used ASCII escapes, including UTF-16 surrogate pairs.
fn quote(text: &str) -> String {
    let mut output = String::with_capacity(text.len() + 2);
    for unit in serde_json::to_string(text)
        .expect("valid string")
        .encode_utf16()
    {
        if unit < 127 {
            output.push(unit as u8 as char);
        } else {
            write!(output, "\\u{unit:04x}").unwrap();
        }
    }
    output
}

fn stage_token(
    host: &str,
    tree: &[Node],
    destination: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<String> {
    let root = tree[0].path.to_str().context("本地路径无效")?;
    let mut hash = Sha256::new();
    hash.update(format!(
        "[{}, {}, {}]",
        quote(host),
        quote(root),
        quote(destination)
    ));
    for node in tree {
        check(cancelled)?;
        let parts = node
            .relative
            .split('/')
            .map(quote)
            .collect::<Vec<_>>()
            .join(", ");
        hash.update(format!(
            "[[{parts}], {}, {}, {}]",
            node.dir, node.size, node.mtime_ns
        ));
    }
    Ok(format!("{:x}", hash.finalize())[..32].to_owned())
}

fn partial_name(path: &Path, candidate: &str) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(path.to_str().context("本地路径无效")?.as_bytes());
    hash.update([0]);
    hash.update(candidate.as_bytes());
    let hex = format!("{:x}", hash.finalize());
    Ok(format!(".lanclip-{}.part", &hex[..24]))
}

struct TransferLock(File);

impl Drop for TransferLock {
    fn drop(&mut self) {
        // Release before close even if a concurrent SSH launch still holds
        // the underlying file description until exec.
        let _ = self.0.unlock();
    }
}

fn lock(locks: &Path, token: &str) -> Result<TransferLock> {
    fs::create_dir_all(locks)?;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(locks.join(token))?;
    file.try_lock()
        .context("正在发送此项目，或无法取得本机传输锁")?;
    Ok(TransferLock(file))
}

fn join(dir: &str, path: &str) -> String {
    format!("{}/{path}", dir.trim_end_matches('/'))
}

/// Match splitext for hidden files, and keep dotted directory names intact.
fn suffixed(base: &str, n: u32, dir: bool) -> String {
    if n == 0 {
        return base.into();
    }
    if !dir
        && let Some((stem, ext)) = base.rsplit_once('.')
        && !stem.trim_start_matches('.').is_empty()
    {
        return format!("{stem} ({n}).{ext}");
    }
    format!("{base} ({n})")
}

/// Only SFTP v3 RENAME is allowed. A concurrent publisher may win between
/// the existence check and rename, so retry only if a destination appeared.
fn publish(
    s: &mut Sftp,
    temp: &str,
    dir: &str,
    node: &Node,
    first: u32,
    progress: &Progress<'_>,
) -> Result<String> {
    for suffix in first..=MAX_SUFFIX {
        check(progress.cancelled)?;
        let final_path = join(dir, &suffixed(&node.relative, suffix, node.dir));
        if s.lstat(&final_path)?.is_some() {
            continue;
        }
        check(progress.cancelled)?;
        if let Some(journal) = progress.journal {
            journal.publishing(&final_path)?;
            // The durability barrier may have taken time. No request has
            // left this process yet, so cancellation can still be definitive.
            if let Err(cancelled) = check(progress.cancelled) {
                journal.rejected()?;
                return Err(cancelled);
            }
        }
        match s.rename(temp, &final_path) {
            Ok(()) => return Ok(final_path),
            Err(error) => {
                // A lost reply after the server renamed the item is not a
                // collision. Keep the intent marker until a user checks it.
                ensure!(s.lstat(temp)?.is_some(), "远端改名结果未知，请核对接收目录");
                if let Some(journal) = progress.journal {
                    journal.rejected()?;
                }
                if s.lstat(&final_path)?.is_none() {
                    return Err(error.context("发布远端文件或目录失败"));
                }
            }
        }
    }
    bail!("远端同名目标过多")
}

fn check_source(node: &Node, info: &Metadata) -> Result<()> {
    ensure!(
        !is_link(info)
            && info.is_file()
            && info.len() == node.size
            && identity(info) == node.identity
            && stamp(info)? == node.mtime_ns,
        "本地文件在传输期间发生变化：{}",
        node.relative
    );
    Ok(())
}

fn source(node: &Node) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(&node.path).context("无法读取本地文件")?;
    check_source(node, &file.metadata()?)?;
    Ok(file)
}

fn local_hash(file: &mut File, mut bytes: u64, cancelled: &dyn Fn() -> bool) -> Result<Sha256> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; CHUNK];
    while bytes > 0 {
        check(cancelled)?;
        let len = bytes.min(CHUNK as u64) as usize;
        file.read_exact(&mut buf[..len])
            .context("本地文件读取失败")?;
        hash.update(&buf[..len]);
        bytes -= len as u64;
    }
    Ok(hash)
}

/// SFTP handle lifetime includes close acknowledgements, even on cancellation.
fn using<T>(
    s: &mut Sftp,
    file: sftp::File,
    work: impl FnOnce(&mut Sftp, &sftp::File) -> Result<T>,
) -> Result<T> {
    let result = work(s, &file);
    let closed = s.close(&file);
    let value = result?;
    closed?;
    Ok(value)
}

fn size(s: &mut Sftp, path: &str) -> Result<Option<u64>> {
    let Some(attrs) = s.lstat(path)? else {
        return Ok(None);
    };
    ensure!(attrs.is_file(), "远端临时文件不安全，已拒绝访问");
    Ok(Some(attrs.size))
}

fn remote_hash(
    s: &mut Sftp,
    path: &str,
    bytes: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<Sha256> {
    check(cancelled)?;
    let handle = s.open_read(path)?;
    using(s, handle, |s, file| {
        let mut hash = Sha256::new();
        let mut offset = 0;
        while offset < bytes {
            check(cancelled)?;
            let len = (bytes - offset).min(CHUNK as u64) as usize;
            let data = s.read(file, offset, len)?;
            ensure!(!data.is_empty() && data.len() <= len, "远端文件长度异常");
            hash.update(&data);
            offset += data.len() as u64;
        }
        ensure!(s.read(file, bytes, 1)?.is_empty(), "远端文件长度异常");
        Ok(hash)
    })
}

fn verify_file(s: &mut Sftp, path: &str, node: &Node, cancelled: &dyn Fn() -> bool) -> Result<()> {
    ensure!(
        size(s, path)? == Some(node.size),
        "续传文件大小不符：{}",
        node.relative
    );
    let mut file = source(node)?;
    let local = local_hash(&mut file, node.size, cancelled)?;
    let remote = remote_hash(s, path, node.size, cancelled)?;
    ensure!(
        local.finalize() == remote.finalize(),
        "续传文件内容已变化，已停止发布：{}",
        node.relative
    );
    check_source(node, &file.metadata()?)
}

/// Only reuse an existing partial after comparing every byte in its prefix.
/// The source cursor and the incremental hash are both positioned at offset.
fn resume_prefix(
    s: &mut Sftp,
    temp: &str,
    src: &mut File,
    length: u64,
    cancelled: &dyn Fn() -> bool,
) -> Result<(u64, Sha256)> {
    if let Some(bytes) = size(s, temp)? {
        if bytes > 0 && bytes <= length {
            let local = local_hash(src, bytes, cancelled)?;
            let remote = remote_hash(s, temp, bytes, cancelled)?;
            if local.clone().finalize() == remote.finalize() {
                return Ok((bytes, local));
            }
            src.rewind()?;
        }
        check(cancelled)?;
        s.remove(temp)?;
    }
    Ok((0, Sha256::new()))
}

/// Transfer into an exclusive sibling. Directory members are read back
/// together during the final tree verification rather than twice on upload.
fn send_file(
    s: &mut Sftp,
    node: &Node,
    dir: &str,
    locks: &Path,
    progress: &mut Progress<'_>,
) -> Result<String> {
    let staged = node.relative.contains('/');
    let base = name(&node.path)?;
    let mut suffix = 0;
    let candidate = loop {
        check(progress.cancelled)?;
        let candidate = suffixed(base, suffix, false);
        if s.lstat(&join(dir, &candidate))?.is_none() {
            break candidate;
        }
        ensure!(!staged, "续传目录出现同名项目，已停止");
        ensure!(suffix < MAX_SUFFIX, "远端同名目标过多");
        suffix += 1;
    };
    let partial = partial_name(&node.path, &candidate)?;
    let temp = join(dir, &partial);
    // The parent tree lock already covers all of its staged members.
    let _lock = if staged {
        None
    } else {
        Some(lock(locks, &partial)?)
    };
    let mut src = source(node)?;
    let (mut offset, mut digest) =
        resume_prefix(s, &temp, &mut src, node.size, progress.cancelled)?;
    let handle = if offset > 0 {
        progress.advance(offset, &format!("续传 · {}", node.relative))?;
        s.open_write(&temp)?
    } else {
        progress.advance(0, &node.relative)?;
        s.open_new(&temp)?
    };
    using(s, handle, |s, file| {
        let mut buf = vec![0; CHUNK];
        while offset < node.size {
            check(progress.cancelled)?;
            let len = (node.size - offset).min(CHUNK as u64) as usize;
            let chunk = &mut buf[..len];
            src.read_exact(chunk).context("本地文件读取失败")?;
            check(progress.cancelled)?;
            s.write(file, offset, chunk)?;
            if !staged {
                digest.update(chunk);
            }
            offset += len as u64;
            progress.advance(len as u64, &node.relative)?;
        }
        Ok(())
    })?;
    check_source(node, &src.metadata()?)?;
    ensure!(size(s, &temp)? == Some(node.size), "远端临时文件校验失败");
    check(progress.cancelled)?;
    if staged {
        let path = join(dir, base);
        s.rename(&temp, &path)?;
        return Ok(path);
    }
    let remote = remote_hash(s, &temp, node.size, progress.cancelled)?;
    ensure!(
        remote.finalize() == digest.finalize(),
        "远端文件回读校验失败"
    );
    check_source(node, &node.path.symlink_metadata()?)?;
    ensure!(size(s, &temp)? == Some(node.size), "远端临时文件校验失败");
    publish(s, &temp, dir, node, suffix, progress)
}

fn member(stage: &str, relative: &str) -> String {
    match relative.split_once('/') {
        Some((_, tail)) => join(stage, tail),
        None => stage.into(),
    }
}

/// Verify every byte and the exact child set. A remote staging area may have
/// changed while the user paused, even when all expected files are present.
fn verify_tree(
    s: &mut Sftp,
    tree: &[Node],
    stage: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let mut children: HashMap<&str, HashMap<&str, &Node>> = HashMap::new();
    for node in tree {
        check(cancelled)?;
        let path = member(stage, &node.relative);
        if node.dir {
            ensure!(
                s.lstat(&path)?.is_some_and(|attrs| attrs.is_dir()),
                "续传目录已被替换"
            );
            children.insert(&node.relative, HashMap::new());
        } else {
            verify_file(s, &path, node, cancelled)?;
        }
        if let Some((parent, leaf)) = node.relative.rsplit_once('/') {
            children
                .get_mut(parent)
                .context("本地目录结构无效")?
                .insert(leaf, node);
        }
    }
    let mut expected = tree.iter();
    visit(
        &tree[0].path,
        cancelled,
        &mut ScanBudget::default(),
        |current| {
            ensure!(
                expected.next() == Some(&current),
                "本地目录在传输期间发生变化，请重新发送"
            );
            Ok(())
        },
    )?;
    ensure!(
        expected.next().is_none(),
        "本地目录在传输期间发生变化，请重新发送"
    );
    for node in tree.iter().filter(|n| n.dir) {
        check(cancelled)?;
        let path = member(stage, &node.relative);
        ensure!(
            s.lstat(&path)?.is_some_and(|attrs| attrs.is_dir()),
            "续传目录已被替换"
        );
        let expected = children
            .get_mut(node.relative.as_str())
            .context("本地目录结构无效")?;
        for entry in s.list(&path, cancelled)? {
            check(cancelled)?;
            let child = expected
                .remove(entry.name.as_str())
                .context("续传目录包含额外项目，已停止发布")?;
            let ok = if child.dir {
                entry.attrs.is_dir()
            } else {
                entry.attrs.is_file() && entry.attrs.size == child.size
            };
            ensure!(ok, "续传项目已变更，已停止发布：{}", child.relative);
        }
        ensure!(
            expected.is_empty(),
            "续传目录缺失项目，已停止发布：{}",
            node.relative
        );
    }
    Ok(())
}

fn send_tree(
    s: &mut Sftp,
    tree: &[Node],
    base: &str,
    locks: &Path,
    host: &str,
    progress: &mut Progress<'_>,
) -> Result<String> {
    let root = &tree[0];
    if !root.dir {
        return send_file(s, root, base, locks, progress);
    }
    let token = stage_token(host, tree, base, progress.cancelled)?;
    let _lock = lock(locks, &token)?;
    let stage = join(base, &format!(".lanhub-{token}.part"));
    if s.lstat(&stage)?.is_some() {
        s.require_dir(&stage)?;
        progress.advance(0, &format!("续传目录 · {}", root.relative))?;
    } else {
        s.mkdir(&stage)?;
    }
    for node in &tree[1..] {
        check(progress.cancelled)?;
        let path = member(&stage, &node.relative);
        if node.dir {
            s.mkdirs(&path)?;
        } else if s.lstat(&path)?.is_some() {
            verify_file(s, &path, node, progress.cancelled)?;
            progress.advance(node.size, &format!("续传 · 已校验 {}", node.relative))?;
        } else {
            let (dir, _) = path.rsplit_once('/').context("远端目录无效")?;
            send_file(s, node, dir, locks, progress)?;
        }
    }
    progress.advance(0, &format!("校验目录 · {}", root.relative))?;
    verify_tree(s, tree, &stage, progress.cancelled)?;
    publish(s, &stage, base, root, 0, progress)
}

fn receipt(s: &mut Sftp, dir: &str, host: &str, paths: &[String]) -> Result<()> {
    let data = serde_json::to_vec(&json!({"v":1,"sender":host,"paths":paths}))?;
    ensure!(data.len() as u64 <= RECEIPT_BYTES, "收件记录超过 64 KiB");
    let mut id = [0u8; 16];
    getrandom::getrandom(&mut id).map_err(|_| anyhow::anyhow!("无法生成收件记录编号"))?;
    let prefix = join(dir, &format!("{:032x}", u128::from_be_bytes(id)));
    let temp = format!("{prefix}.tmp");
    let file = s.open_new(&temp)?;
    let result = (|| {
        using(s, file, |s, file| s.write(file, 0, &data))?;
        ensure!(
            size(s, &temp)? == Some(data.len() as u64),
            "收件记录写入不完整"
        );
        s.rename(&temp, &format!("{prefix}.json"))
    })();
    if result.is_err() {
        let _ = s.remove(&temp);
    }
    result
}

/// Emit independently readable v1 receipts, counting escaped JSON bytes rather
/// than path characters. Never create a receipt directory without a grant.
fn receipts(s: &mut Sftp, folder: &str, host: &str, paths: &[String]) -> Result<()> {
    let dir = s.folder(folder)?;
    s.require_dir(&dir)?;
    let overhead = serde_json::to_vec(&json!({"v":1,"sender":host,"paths":[]}))?.len();
    let mut used = overhead;
    let mut first = 0;
    for (i, path) in paths.iter().enumerate() {
        let size = serde_json::to_vec(path)?.len();
        if i > first && used + 1 + size > RECEIPT_BYTES as usize {
            receipt(s, &dir, host, &paths[first..i])?;
            first = i;
            used = overhead;
        }
        used += usize::from(i > first) + size;
    }
    if first < paths.len() {
        receipt(s, &dir, host, &paths[first..])?;
    }
    Ok(())
}

/// Confirmed renames always form a prefix of the user's ordered selection.
/// An error after a rename must not discard that prefix or trigger its retry.
#[derive(Debug, Default)]
pub struct Delivery {
    pub paths: Vec<String>,
    pub warning: String,
    pub incomplete: bool,
}

impl Delivery {
    pub fn warn(&mut self, message: &str) {
        if !self.warning.is_empty() {
            self.warning.push_str(" · ");
        }
        self.warning.push_str(message);
    }
}

fn deliver(
    s: &mut Sftp,
    device: &Value,
    trees: &[Vec<Node>],
    host: &str,
    locks: &Path,
    progress: &mut Progress<'_>,
) -> Result<Delivery> {
    check(progress.cancelled)?;
    let folder = device["folder"]
        .as_str()
        .filter(|value| !value.is_empty())
        .unwrap_or("~/LANHub");
    let base = s.folder(folder)?;
    s.mkdirs(&base)?;
    let mut delivery = Delivery::default();
    for (i, tree) in trees.iter().enumerate() {
        let next = check(progress.cancelled)
            .and_then(|()| send_tree(s, tree, &base, locks, host, progress));
        match next {
            Ok(path) => {
                delivery.paths.push(path);
                if let Some(journal) = progress.journal {
                    let remaining = trees
                        .get(i + 1)
                        .map(|t| (t[0].path.as_path(), &progress.stamps[i + 1]));
                    if let Err(error) = journal.published(remaining) {
                        delivery.incomplete = remaining.is_some();
                        delivery.warn(&format!(
                            "已送达 {} 项，恢复记录未更新，请核对后仅重发未完成项：{error}",
                            i + 1
                        ));
                        break;
                    }
                }
            }
            Err(error) if delivery.paths.is_empty() => return Err(error),
            Err(error) => {
                delivery.incomplete = true;
                let n = delivery.paths.len();
                delivery.warn(&format!(
                    "部分送达 {n}/{} 项，仅重发未完成的 {} 项。下一项「{}」",
                    trees.len(),
                    trees.len() - n,
                    tree[0].relative
                ));
                if !(progress.cancelled)() {
                    delivery.warn(&error.to_string());
                }
                break;
            }
        }
    }
    // Retrying an already verified batch would create another copy.
    if let Some(dir) = device["receipt_dir"].as_str().filter(|v| !v.is_empty())
        && let Err(error) = receipts(s, dir, host, &delivery.paths)
    {
        delivery.warn(&format!("文件已送达，未能完整写入收件记录（{error}）"));
    }
    Ok(delivery)
}

/// Validate the entire selection before opening SSH. The callback receives
/// verified resume bytes as well as newly written bytes, capped by the total.
pub fn upload(
    device: &Value,
    paths: &[String],
    progress: &mut dyn FnMut(u64, u64, &str),
    cancelled: &dyn Fn() -> bool,
    journal: Option<&dyn Checkpoint>,
) -> Result<Delivery> {
    check(cancelled)?;
    if paths.is_empty() {
        return Ok(Delivery::default());
    }
    let mut trees = Vec::with_capacity(paths.len());
    let mut total = 0u64;
    let mut budget = ScanBudget::default();
    for path in paths {
        check(cancelled)?;
        let tree = absolute(path)
            .and_then(|p| scan(&p, cancelled, &mut budget))
            .inspect_err(|_| {
                if !cancelled()
                    && let Some(checkpoint) = journal
                {
                    checkpoint.invalid_source();
                }
            })?;
        for node in &tree {
            total = total.checked_add(node.size).context("文件总大小超出上限")?;
        }
        trees.push(tree);
    }
    let host = hostname()?;
    let (stamps, endpoint) = if let Some(checkpoint) = journal {
        let stamps = selection_stamps(&trees, cancelled)?;
        let endpoint = checkpoint.ready(&stamps[0])?;
        (stamps, Some(endpoint))
    } else {
        (Vec::new(), None)
    };
    let locks = env::var_os("LANHUB_HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join("locks");
    let mut state = Progress {
        done: 0,
        total,
        report: progress,
        cancelled,
        journal,
        stamps,
    };
    check(cancelled)?;
    let mut s = match endpoint {
        Some(endpoint) => Sftp::connect_pinned(device, &endpoint, None)?,
        None => Sftp::connect(device)?,
    };
    deliver(&mut s, device, &trees, &host, &locks, &mut state)
}

#[cfg(test)]
#[path = "transfer_tests.rs"]
pub(crate) mod tests;
