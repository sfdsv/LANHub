//! The UI creates a private local pipe before requesting UAC.
//! A fresh process and a fresh pipe are used for each drive. The UI owns both
//! handles, and closing the pipe cancels the helper at its next heartbeat.
use super::{Drive, Index, read_index};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{File, OpenOptions},
    io::{self, BufReader, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::{Com::*, Pipes::*, Threading::*, WindowsProgramming::DRIVE_FIXED},
    UI::Shell::*,
};

pub(crate) const PROGRESS: u8 = 1;
pub(crate) const INDEX: u8 = 2;
pub(crate) const UNSUPPORTED: u8 = 3;
pub(crate) const TOO_LARGE: u8 = 4;
pub(crate) const FAILED: u8 = 5;
pub(crate) const BUFFER: usize = 256 * 1024;

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain(Some(0)).collect()
}

pub(crate) fn volume(letter: char) -> io::Result<(Drive, u32)> {
    if !letter.is_ascii_uppercase() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let root = wide(format!(r"{letter}:\"));
    let dos = wide(format!("{letter}:"));
    let mut device = [0u16; 512];
    // SAFETY: Both paths are terminated, and the device buffer has the given capacity.
    // Reject SUBST paths and mapped shares before querying space on a device.
    if unsafe { QueryDosDeviceW(dos.as_ptr(), device.as_mut_ptr(), device.len() as u32) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = device.iter().position(|&v| v == 0).unwrap_or(device.len());
    let device = String::from_utf16_lossy(&device[..end]);
    if !device
        .strip_prefix(r"\Device\HarddiskVolume")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
        || unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED
    {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut fs = [0u16; 64];
    let (mut serial, mut available, mut total) = (0, 0, 0);
    // SAFETY: The root, serial number, capacity and filesystem buffers are live
    // for these synchronous calls. Optional outputs are null.
    unsafe {
        if GetVolumeInformationW(
            root.as_ptr(),
            null_mut(),
            0,
            &mut serial,
            null_mut(),
            null_mut(),
            fs.as_mut_ptr(),
            fs.len() as u32,
        ) == 0
            || GetDiskFreeSpaceExW(root.as_ptr(), &mut available, &mut total, null_mut()) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((
        Drive {
            letter,
            ntfs: fs.starts_with(&wide("NTFS")),
            available,
            total,
        },
        serial,
    ))
}

pub fn drives() -> io::Result<Vec<Drive>> {
    // SAFETY: No arguments. No network mount is queried for free space.
    let mask = unsafe { GetLogicalDrives() };
    if mask == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut drives: Vec<_> = ('A'..='Z')
        .filter(|&letter| mask & (1 << (letter as u8 - b'A')) != 0)
        .filter_map(|letter| volume(letter).ok().map(|v| v.0))
        .collect();
    drives.sort_by_key(|d| (d.letter != 'C', d.letter));
    Ok(drives)
}

pub(crate) fn pipe_name(ticket: &str) -> io::Result<String> {
    if ticket.len() != 32 || !ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(format!(r"\\.\pipe\LANHub-NTFS-{ticket}"))
}

fn server(ticket: &str) -> io::Result<File> {
    let name = wide(pipe_name(ticket)?);
    // SAFETY: Only one local instance is allowed. Null security attributes use
    // the creator's default ACL and a non-inheritable handle.
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_REJECT_REMOTE_CLIENTS | PIPE_NOWAIT,
            1,
            64,
            BUFFER as u32,
            0,
            null(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: The handle was just created and ownership transfers only once.
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn verified_helper(path: &Path, expected: Option<&str>) -> io::Result<File> {
    let Some(expected) = expected else {
        return Err(io::Error::other(
            "此版本未绑定高速扫描组件，请重新安装完整安装包",
        ));
    };
    // Keep this read handle open until ShellExecuteExW returns. No write or
    // delete sharing: don't launch a different helper during a package upgrade.
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    if format!("{:x}", hash.finalize()) != expected {
        return Err(io::Error::other("高速扫描组件校验失败，请重新安装同一版本"));
    }
    Ok(file)
}

fn launch(letter: char, serial: u32, ticket: &str) -> io::Result<OwnedHandle> {
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .and_then(Path::parent)
        .ok_or(io::ErrorKind::NotFound)?;
    let helper = dir.join("lanhub-ntfs.exe");
    let _verified = verified_helper(&helper, option_env!("LANHUB_NTFS_SHA256"))?;
    let program = wide(helper);
    let args = wide(format!("{letter} {serial} {} {ticket}", std::process::id()));
    let verb = wide("runas");
    let dir = wide(dir);
    let mut exec = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb.as_ptr(),
        lpFile: program.as_ptr(),
        lpParameters: args.as_ptr(),
        lpDirectory: dir.as_ptr(),
        ..Default::default()
    };
    // SAFETY: Called from the UI's dedicated worker thread. All buffers live
    // through this synchronous request, including the user's UAC decision.
    unsafe {
        let hr = CoInitializeEx(
            null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        if hr < 0 {
            return Err(io::Error::other("无法初始化 Windows 授权窗口"));
        }
        let ok = ShellExecuteExW(&mut exec);
        let error = io::Error::last_os_error();
        CoUninitialize();
        if ok == 0 {
            return Err(error);
        }
        if exec.hProcess.is_null() {
            return Err(io::Error::other("未能启动高速扫描组件"));
        }
        Ok(OwnedHandle::from_raw_handle(exec.hProcess))
    }
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Relaxed) {
        return Err(io::ErrorKind::ConnectionAborted.into());
    }
    Ok(())
}

fn connect(mut pipe: &File, process: &impl AsRawHandle, cancel: &AtomicBool) -> io::Result<()> {
    let start = Instant::now();
    loop {
        check_cancel(cancel)?;
        // SAFETY: Synchronous PIPE_NOWAIT mode, no OVERLAPPED required. The
        // client may already have connected during the UAC round trip.
        unsafe {
            if ConnectNamedPipe(pipe.as_raw_handle(), null_mut()) == 0 {
                let err = io::Error::last_os_error();
                match err.raw_os_error().map(|e| e as u32) {
                    Some(ERROR_PIPE_CONNECTED) => break,
                    Some(ERROR_PIPE_LISTENING) => (),
                    _ => return Err(err),
                }
            }
            if WaitForSingleObject(process.as_raw_handle(), 15) != WAIT_TIMEOUT {
                return Err(io::Error::other("高速扫描组件已退出"));
            }
        }
        if start.elapsed() > Duration::from_secs(15) {
            return Err(io::ErrorKind::TimedOut.into());
        }
    }
    // SAFETY: Both handles are live. Only accept data from the process UAC started.
    let mut client = 0;
    unsafe {
        if GetNamedPipeClientProcessId(pipe.as_raw_handle(), &mut client) == 0
            || client == 0
            || client != GetProcessId(process.as_raw_handle())
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    check_cancel(cancel)?;
    pipe.write_all(b"\x01")
}

struct Reader<'a> {
    pipe: File,
    cancel: &'a AtomicBool,
}

impl Read for Reader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let start = Instant::now();
        loop {
            check_cancel(self.cancel)?;
            match self.pipe.read(buf) {
                // A byte-mode PIPE_NOWAIT can also report an empty successful
                // read while the child is still working. Probe for disconnect
                // instead of letting read_exact interpret it as EOF.
                Ok(0) if !buf.is_empty() => (),
                Err(err) if err.raw_os_error() == Some(ERROR_NO_DATA as i32) => (),
                result => return result,
            }
            let mut available = 0;
            // SAFETY: Only query the byte count on this live pipe.
            if unsafe {
                PeekNamedPipe(
                    self.pipe.as_raw_handle(),
                    null_mut(),
                    0,
                    null_mut(),
                    &mut available,
                    null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if available != 0 {
                continue;
            }
            if start.elapsed() > Duration::from_secs(30) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

fn receive(mut r: impl Read, mut progress: impl FnMut(u64, u64)) -> io::Result<Index> {
    loop {
        let mut tag = [0];
        r.read_exact(&mut tag)?;
        match tag[0] {
            PROGRESS => {
                let mut packet = [0; 16];
                r.read_exact(&mut packet)?;
                let read = u64::from_le_bytes(packet[..8].try_into().unwrap());
                let total = u64::from_le_bytes(packet[8..].try_into().unwrap());
                if total == 0 || read > total {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                progress(read, total);
            }
            INDEX => return read_index(r),
            UNSUPPORTED => return Err(io::Error::other("无法读取该卷的 NTFS 文件表")),
            TOO_LARGE => return Err(io::Error::other("索引过大或可用内存不足")),
            FAILED => return Err(io::Error::other("文件表读取失败")),
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
}

/// Blocks on the user gesture and UAC. Run only on a background thread.
pub fn scan(
    letter: char,
    cancel: &AtomicBool,
    progress: impl FnMut(u64, u64),
) -> io::Result<Index> {
    check_cancel(cancel)?;
    let (drive, serial) = volume(letter)?;
    if !drive.ntfs {
        return Err(io::ErrorKind::Unsupported.into());
    }
    let mut random = [0u8; 16];
    getrandom::getrandom(&mut random).map_err(|_| io::Error::other("无法创建一次性扫描会话"))?;
    let ticket = format!("{:032x}", u128::from_le_bytes(random));
    let pipe = server(&ticket)?;
    check_cancel(cancel)?;
    let process = launch(letter, serial, &ticket)?;
    connect(&pipe, &process, cancel)?;
    receive(
        BufReader::with_capacity(BUFFER, Reader { pipe, cancel }),
        progress,
    )
}

#[cfg(all(test, feature = "scanner"))]
mod tests {
    use super::*;
    use std::process::{Command, id};

    const FILES: u32 = 1_000_000;

    #[test]
    fn local_drives_are_ordered_without_elevation() {
        let list = drives().unwrap();
        assert!(list.windows(2).all(|pair| {
            let key = |d: &Drive| (d.letter != 'C', d.letter);
            key(&pair[0]) < key(&pair[1])
        }));
        for d in list {
            assert!(d.letter.is_ascii_uppercase() && d.total >= d.available);
            println!("{} NTFS={}", d.letter, d.ntfs);
        }
        assert!(volume('/').is_err());
        assert!(pipe_name(r"\\server\share").is_err());
        assert!(scan('C', &AtomicBool::new(true), |_, _| {}).is_err());
    }

    #[test]
    fn helper_pin_rejects_missing_and_wrong_digest() {
        let exe = std::env::current_exe().unwrap();
        assert!(verified_helper(&exe, None).is_err());
        assert!(verified_helper(&exe, Some("invalid")).is_err());
        let hash = format!("{:x}", Sha256::digest(std::fs::read(&exe).unwrap()));
        assert!(verified_helper(&exe, Some(&hash)).is_ok());
    }

    // A normal child process exercises both ends of the same pipe used by
    // ShellExecuteEx. Never request UAC or inspect a real MFT in this fixture.
    #[test]
    fn pipe_child() {
        let Ok(ticket) = std::env::var("LANHUB_TEST_PIPE") else {
            return;
        };
        let parent = std::env::var("LANHUB_TEST_PARENT")
            .unwrap()
            .parse()
            .unwrap();
        let mut pipe = crate::scanner::client(parent, &ticket).unwrap();
        thread::sleep(Duration::from_millis(80));
        for n in [0u64, 256, 1024] {
            pipe.write_all(&[PROGRESS]).unwrap();
            pipe.write_all(&n.to_le_bytes()).unwrap();
            pipe.write_all(&1024u64.to_le_bytes()).unwrap();
        }
        let mut data = vec![INDEX];
        data.extend_from_slice(b"LHI1");
        data.extend_from_slice(&(FILES + 1).to_le_bytes());
        data.extend_from_slice(&(FILES * 8 + 1).to_le_bytes());
        data.extend_from_slice(&0u64.to_le_bytes());
        data.extend_from_slice(&u64::from(FILES).to_le_bytes());
        data.extend_from_slice(&FILES.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.push(b'.');
        let mut writer = io::BufWriter::with_capacity(BUFFER, pipe);
        writer.write_all(&data).unwrap();
        let mut file = [0; 22];
        file[0] = 1;
        file[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        file[12] = 8;
        file[14..].copy_from_slice(b"test.bin");
        for _ in 0..FILES {
            writer.write_all(&file).unwrap();
        }
        writer.flush().unwrap();
    }

    #[test]
    fn non_admin_pipe_attests_pids_and_returns_a_snapshot() {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let ticket = format!("{:032x}", u128::from_le_bytes(random));
        let pipe = server(&ticket).unwrap();
        assert!(server(&ticket).is_err());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "windows::tests::pipe_child"])
            .env("LANHUB_TEST_PIPE", &ticket)
            .env("LANHUB_TEST_PARENT", id().to_string())
            .spawn()
            .unwrap();
        let cancel = AtomicBool::new(false);
        connect(&pipe, &child, &cancel).unwrap();
        let mut seen = Vec::new();
        let mut start = Instant::now();
        let index = receive(
            BufReader::with_capacity(
                BUFFER,
                Reader {
                    pipe,
                    cancel: &cancel,
                },
            ),
            |read, total| {
                seen.push((read, total));
                start = Instant::now();
            },
        )
        .unwrap();
        assert_eq!(seen, [(0, 1024), (256, 1024), (1024, 1024)]);
        println!(
            "Received and indexed {FILES} synthetic entries in {:?}",
            start.elapsed()
        );
        assert_eq!(index.files(index.root()), u64::from(FILES));
        assert!(child.wait().unwrap().success());
    }

    #[test]
    fn bad_reply_cannot_be_treated_as_a_snapshot() {
        for tag in [FAILED, TOO_LARGE, UNSUPPORTED, 0xff, PROGRESS, INDEX] {
            assert!(receive(&[tag][..], |_, _| unreachable!()).is_err());
        }
    }
}
