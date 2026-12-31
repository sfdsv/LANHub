//! Shared validation of on-disk records for the tray and transient worker.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::{self, Metadata, OpenOptions},
    io::{Read, Write},
    path::Path,
};

pub(crate) const RECEIPT_BYTES: u64 = 64 * 1024;

pub(crate) fn random_id() -> Result<String> {
    let mut data = [0; 16];
    getrandom::getrandom(&mut data).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(format!("{:032x}", u128::from_le_bytes(data)))
}

/// Publish only complete records. The containing application directory is private.
pub(crate) fn put(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> Result<()> {
    let path = path.as_ref();
    let tmp = path.with_extension(format!("{}.tmp", random_id()?));
    let mut opts = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.create_new(true).write(true).open(&tmp)?;
    let result = file.write_all(data.as_ref());
    drop(file);
    if let Err(err) = result.and_then(|_| fs::rename(&tmp, path)) {
        let _ = fs::remove_file(tmp);
        return Err(err.into());
    }
    Ok(())
}

pub(crate) fn plain(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 == 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(unix)]
    {
        !meta.is_symlink()
    }
}

/// Restrict reads to bounded, regular JSON files, including after open.
pub(crate) fn document(path: &Path, limit: u64) -> Result<Value> {
    Ok(serde_json::from_slice(&document_bytes(path, limit)?)?)
}

pub(crate) fn document_bytes(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let meta = path.symlink_metadata()?;
    ensure!(plain(&meta) && meta.is_file() && (1..=limit).contains(&meta.len()));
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
    let file = options.open(path)?;
    let opened = file.metadata()?;
    ensure!(plain(&opened) && opened.is_file());
    // Atomic replacement is a read conflict, not evidence that a saved
    // authorization has changed. Still reject this particular read.
    let changed = || std::io::Error::new(std::io::ErrorKind::Interrupted, "读取时文件已变化");
    ensure!(opened.len() == meta.len(), changed());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            (meta.dev(), meta.ino()) == (opened.dev(), opened.ino()),
            changed()
        );
    }
    let mut data = Vec::with_capacity(meta.len() as usize + 1);
    file.take(meta.len() + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 == meta.len(), changed());
    Ok(data)
}

/// Match the worker's local-time labels so incoming and outgoing rows sort together.
#[cfg(unix)]
pub(crate) fn local_time(meta: &Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let stamp: libc::time_t = meta.mtime();
    let mut out = std::mem::MaybeUninit::uninit();
    // SAFETY: localtime_r initializes the caller's tm on non-null return.
    let t = unsafe { libc::localtime_r(&stamp, out.as_mut_ptr()).as_ref()? };
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        1900 + t.tm_year,
        1 + t.tm_mon,
        t.tm_mday,
        t.tm_hour,
        t.tm_min
    ))
}

#[cfg(windows)]
pub(crate) fn local_time(meta: &Metadata) -> Option<String> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    };
    let ticks = meta.last_write_time();
    let stamp = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let (mut utc, mut t) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    // SAFETY: all buffers are distinct, null selects the current time zone.
    unsafe {
        if FileTimeToSystemTime(&stamp, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut t) == 0
        {
            return None;
        }
    }
    Some(format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute
    ))
}

pub(crate) fn identifier(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn printable(s: &str) -> bool {
    !s.chars().any(|c| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
}

pub(crate) fn reserved(part: &str) -> bool {
    if part.ends_with(['.', ' ']) || part.contains([':', '<', '>', '"', '|', '?', '*']) {
        return true;
    }
    let name = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        name.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || name
        .strip_prefix("COM")
        .or_else(|| name.strip_prefix("LPT"))
        .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
}

/// Convert canonical SFTP absolute paths lexically. Never stat a path from a receipt.
pub(crate) fn local_path(path: &str, windows: bool) -> Option<String> {
    let tail = path.strip_prefix('/')?;
    if path.contains('\\')
        || !printable(path)
        || tail.split('/').any(|p| matches!(p, "" | "." | ".."))
    {
        return None;
    }
    let mut parts = tail.split('/');
    let drive = parts.next()?;
    let is_drive =
        drive.len() == 2 && drive.as_bytes()[0].is_ascii_alphabetic() && drive.ends_with(':');
    if windows != is_drive || (windows && (!tail.contains('/') || parts.any(reserved))) {
        return None;
    }
    Some(if windows {
        tail.replace('/', "\\")
    } else {
        path.into()
    })
}

pub(crate) fn incoming(path: &Path) -> Option<Value> {
    let raw = document(path, RECEIPT_BYTES).ok()?;
    let sender = raw["sender"].as_str()?;
    if raw["v"].as_u64()? != 1
        || sender.trim().is_empty()
        || sender.chars().count() > 255
        || !printable(sender)
    {
        return None;
    }
    let paths = raw["paths"]
        .as_array()?
        .iter()
        .map(|p| local_path(p.as_str()?, cfg!(windows)))
        .collect::<Option<Vec<_>>>()?;
    let id = path.file_stem()?.to_str()?;
    let when = local_time(&path.symlink_metadata().ok()?)?;
    (!paths.is_empty()).then(|| {
        json!({
            "id":id, "target": sender, "paths": paths, "direction":"in",
            "when":when, "state":"已接收", "progress":100
        })
    })
}

pub(crate) fn outgoing(row: &Value) -> Option<Value> {
    let id = row["id"].as_str()?;
    let paths = row["paths"].as_array()?;
    if !identifier(id) || paths.is_empty() || !paths.iter().all(Value::is_string) {
        return None;
    }
    let mut item = json!({
        "id":id, "target":row["target"].as_str()?, "deviceId": row["deviceId"].as_str()?,
        "paths":paths, "direction":"out", "when":row["when"].as_str()?, "state":"完成", "progress":100
    });
    if row["warning"].is_string() {
        item["warning"] = row["warning"].clone();
    }
    Some(item)
}

pub(crate) fn status(root: &Path) -> Option<String> {
    let record = fs::read_to_string(root.join("connection")).ok()?;
    let mut fields = record.split_whitespace();
    let pid: u32 = fields.next()?.parse().ok()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let actual = fs::metadata(format!("/proc/{pid}/exe")).ok()?;
        let expected = fs::metadata(root.join("lanhub")).ok()?;
        if (actual.dev(), actual.ino()) != (expected.dev(), expected.ino()) {
            return None;
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    if fs::read_to_string(root.join("agent.pid"))
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?
        != pid
    {
        return None;
    }
    match (fields.next()?, fields.next()) {
        (s @ ("connected" | "waiting" | "disconnected"), None) => Some(s.to_owned()),
        _ => None,
    }
}
