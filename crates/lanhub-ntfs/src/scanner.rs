//! Elevated half. Never accepts arbitrary device paths or output files. Only
//! display metadata leaves the process, and only for the selected fixed volume.
use crate::{
    index::{MAX_NODES, write_index},
    windows::*,
};
use disktree::{
    index::ScanProgress,
    mft::{self, Capability},
};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    path::PathBuf,
    sync::{Arc, atomic::Ordering::Relaxed},
    thread,
    time::Duration,
};
use windows_sys::Win32::{
    Storage::FileSystem::SECURITY_ANONYMOUS,
    System::{
        Pipes::GetNamedPipeServerProcessId,
        SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
    },
};

pub(crate) fn client(pid: u32, ticket: &str) -> io::Result<File> {
    // The server must never be able to impersonate this elevated token.
    // OpenOptionsExt also sets SECURITY_SQOS_PRESENT.
    let mut pipe = OpenOptions::new()
        .read(true)
        .write(true)
        .security_qos_flags(SECURITY_ANONYMOUS)
        .open(pipe_name(ticket)?)?;
    let mut owner = 0;
    // SAFETY: pipe holds the live connection and owner is a writable u32.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut owner) } == 0
        || owner != pid
        || owner == 0
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Do not touch the volume until the UI has verified our PID and consented.
    let mut ready = [0];
    pipe.read_exact(&mut ready)?;
    if ready != [1] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(pipe)
}

fn fits_memory(slots: u64) -> bool {
    if !(16..=MAX_NODES as u64).contains(&slots) {
        return false;
    }
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: status is fully initialized, including the required structure size.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        return false;
    }
    // Record merge and tree construction temporarily need more space than the
    // compact UI index. Leave at least half of free physical memory available.
    let estimate = slots * 400 + 96 * 1024 * 1024;
    estimate <= status.ullAvailPhys / 2
}

fn heartbeat(pipe: &mut File, read: u64, total: u64) -> io::Result<()> {
    let mut packet = [PROGRESS; 17];
    packet[1..9].copy_from_slice(&read.min(total).to_le_bytes());
    packet[9..].copy_from_slice(&total.to_le_bytes());
    pipe.write_all(&packet)
}

/// Entry point of the dedicated single-use executable only. Dropping the UI
/// connection stops the process even if the MFT library is still in a read.
pub fn serve(letter: char, serial: u32, pid: u32, ticket: &str) -> io::Result<()> {
    let mut pipe = client(pid, ticket)?;
    if !matches!(volume(letter), Ok((d, id)) if id == serial && d.ntfs) {
        return pipe.write_all(&[UNSUPPORTED]);
    }
    let root = PathBuf::from(format!(r"{letter}:\"));
    let Capability::Ready(vol) = mft::probe(&root) else {
        return pipe.write_all(&[UNSUPPORTED]);
    };
    if vol.mount() != root || !fits_memory(vol.record_slots()) {
        return pipe.write_all(&[TOO_LARGE]);
    }
    let total = vol.mft_bytes();
    heartbeat(&mut pipe, 0, total)?;
    let progress = Arc::new(ScanProgress::default());
    let shared = progress.clone();
    let worker = thread::Builder::new()
        .name("mft".into())
        .spawn(move || mft::scan(&vol, &shared, Some(4)))?;
    while !worker.is_finished() {
        thread::sleep(Duration::from_millis(150));
        heartbeat(&mut pipe, progress.bytes.load(Relaxed), total)?;
    }
    let Ok(Ok(tree)) = worker.join() else {
        return pipe.write_all(&[FAILED]);
    };
    if progress.bytes.load(Relaxed) < total || (tree.nodes.len() <= 1 && tree.errors != 0) {
        return pipe.write_all(&[FAILED]);
    }
    heartbeat(&mut pipe, total, total)?;
    let mut writer = BufWriter::with_capacity(BUFFER, pipe);
    writer.write_all(&[INDEX])?;
    write_index(&mut writer, &tree)?;
    writer.flush()
}
