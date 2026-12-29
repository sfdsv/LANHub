//! Read-only process and drive identity. Only the short-lived release helper
//! is allowed to attach to the SSHFS control console.
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    io,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{FILETIME, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{GetLogicalDrives, QueryDosDeviceW},
    System::{
        Console::{
            AttachConsole, CTRL_BREAK_EVENT, FreeConsole, GenerateConsoleCtrlEvent,
            GetConsoleProcessList, SetConsoleCtrlHandler,
        },
        SystemInformation::GetSystemDirectoryW,
        Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
            QueryFullProcessImageNameW, WaitForSingleObject,
        },
    },
    UI::Shell::CommandLineToArgvW,
};

/// Locate Windows PowerShell without consulting PATH.
pub(super) fn powershell() -> Result<PathBuf> {
    let mut path = [0u16; 1024];
    let n = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
    ensure!(n > 0 && n < path.len(), "找不到系统目录");
    Ok(PathBuf::from(OsString::from_wide(&path[..n]))
        .join(r"WindowsPowerShell\v1.0\powershell.exe"))
}

/// Use Windows argument boundaries when comparing a live command line with a saved plan.
pub(super) fn arguments(line: &str) -> Option<Vec<String>> {
    if line.is_empty() || line.len() > 131072 || line.contains('\0') {
        return None;
    }
    let line: Vec<_> = line.encode_utf16().chain([0]).collect();
    let mut count = 0;
    // SAFETY: the system allocates count terminated strings in one LocalFree block.
    unsafe {
        let ptr = CommandLineToArgvW(line.as_ptr(), &mut count);
        if ptr.is_null() {
            return None;
        }
        let args = std::slice::from_raw_parts(ptr, count as usize)
            .iter()
            .skip(1)
            .map(|&p| {
                let mut length = 0;
                while *p.add(length) != 0 {
                    length += 1
                }
                String::from_utf16_lossy(std::slice::from_raw_parts(p, length))
            })
            .collect();
        LocalFree(ptr.cast());
        Some(args)
    }
}

/// The local drive mask includes fixed disks and network mappings.
pub(super) fn drives() -> Result<u32> {
    let mask = unsafe { GetLogicalDrives() };
    ensure!(mask != 0, "无法读取 Windows 盘符");
    Ok(mask)
}

/// A WinFsp disk receives a new device GUID each time it is mounted.
pub(super) fn device(target: &str) -> Option<String> {
    let input: Vec<_> = target.encode_utf16().chain([0]).collect();
    let mut output = [0u16; 1024];
    let n = unsafe { QueryDosDeviceW(input.as_ptr(), output.as_mut_ptr(), output.len() as u32) };
    if n == 0 {
        return None;
    }
    let end = output.iter().position(|c| *c == 0)?;
    String::from_utf16(&output[..end]).ok()
}

/// Hold the original process object while comparing identities, even if its PID is recycled.
pub(super) fn process_handle(pid: u32, expected: &Path) -> Result<OwnedHandle> {
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    ensure!(!raw.is_null(), "挂载进程已结束或无权核验");
    // SAFETY: OpenProcess returned a new handle owned by this invocation.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut image = [0u16; 2048];
    let mut n = image.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(raw, 0, image.as_mut_ptr(), &mut n) };
    ensure!(
        ok != 0
            && OsString::from_wide(&image[..n as usize]).eq_ignore_ascii_case(expected.as_os_str()),
        "挂载进程路径不匹配"
    );
    Ok(handle)
}

/// FILETIME has 100 ns units and is stable across worker lifetimes.
pub(super) fn created(process: &impl AsRawHandle) -> Result<u64> {
    let (mut start, mut exit, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    let ok = unsafe {
        GetProcessTimes(
            process.as_raw_handle(),
            &mut start,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    ensure!(ok != 0, "无法核验挂载进程创建时间");
    Ok((u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime))
}

/// CTRL_BREAK is broadcast within a console. Leave the sender alive to verify the result.
unsafe extern "system" fn ignore_break(event: u32) -> i32 {
    i32::from(event == CTRL_BREAK_EVENT)
}

/// Request a normal console break only if this private console belongs to the
/// verified SSHFS instance and its bundled transport. Never terminate by PID.
pub(super) fn interrupt(pid: u32, process: &OwnedHandle, ssh: &Path) -> Result<()> {
    // SAFETY: this helper has no user console or desktop interaction.
    unsafe {
        FreeConsole();
        if AttachConsole(pid) == 0 {
            return Err(io::Error::last_os_error()).context("无法连接挂载控制台");
        }
        let result = (|| {
            let mut members = [0u32; 4];
            let n = GetConsoleProcessList(members.as_mut_ptr(), members.len() as u32) as usize;
            ensure!((2..=3).contains(&n), "控制台存在其他进程");
            let members = &members[..n];
            ensure!(
                members.contains(&pid) && members.contains(&process::id()),
                "控制台身份不匹配"
            );
            let mut transport = None;
            for &other in members {
                if other != pid && other != process::id() {
                    transport = Some(process_handle(other, ssh)?);
                }
            }
            ensure!(
                SetConsoleCtrlHandler(Some(ignore_break), 1) != 0,
                "无法设置控制信号"
            );
            ensure!(
                WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT,
                "挂载已结束"
            );
            ensure!(
                GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, 0) != 0,
                "无法请求 SSHFS 退出"
            );
            let done = WaitForSingleObject(
                process.as_raw_handle(),
                Duration::from_secs(7).as_millis() as u32,
            );
            drop(transport);
            ensure!(done == WAIT_OBJECT_0, "SSHFS 尚未退出，未强制结束");
            Ok(())
        })();
        FreeConsole();
        result
    }
}
