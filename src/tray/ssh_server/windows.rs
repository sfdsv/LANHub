//! Use Windows PowerShell from the system directory, independently of PATH.
use super::{INSTALLER, setup_result};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::{
    ffi::OsString,
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        Foundation::{CloseHandle, ERROR_CANCELLED, WAIT_OBJECT_0, WAIT_TIMEOUT},
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
            SystemInformation::GetSystemDirectoryW,
            Threading::{GetExitCodeProcess, WaitForSingleObject},
        },
        UI::{
            Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
            WindowsAndMessaging::SW_HIDE,
        },
    },
    core::w,
};

const POWERSHELL: &str = r"WindowsPowerShell\v1.0\powershell.exe";

/// Resolve the OS directory independently of potentially user-set environment variables.
fn system() -> Result<PathBuf> {
    let mut buffer = [0u16; 32768];
    let size = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    ensure!(size > 0 && size < buffer.len(), "无法定位 Windows 系统目录");
    Ok(PathBuf::from(OsString::from_wide(&buffer[..size])))
}

/// PowerShell's encoded command is UTF-16LE without a BOM.
fn encoded(script: &'static str) -> String {
    STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    )
}

/// Probe on demand in a hidden, non-elevated process. Its only stdout is one small JSON object.
pub(super) fn status() -> Result<Value> {
    let dir = system()?;
    let mut child = Command::new(dir.join(POWERSHELL))
        .current_dir(dir)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
        ])
        .arg(encoded(include_str!("status.ps1")))
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("无法启动 Windows 服务状态检查")?;
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() > Duration::from_secs(15) {
            let _ = child.kill();
            let _ = child.wait();
            bail!("检查 OpenSSH Server 状态超时");
        }
        thread::sleep(Duration::from_millis(40));
    }
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "无法读取本机 OpenSSH Server 状态");
    let mut data: Value = serde_json::from_slice(&output.stdout).context("无法解析系统服务状态")?;
    ensure!(
        data["installed"].is_boolean()
            && data["running"].is_boolean()
            && data["automatic"].is_boolean()
            && data["fingerprint"].is_string()
            && data["port"]
                .as_u64()
                .is_some_and(|p| (1..=65535).contains(&p)),
        "系统服务状态不完整"
    );
    data["windows"] = true.into();
    data["message"] = if data["running"] == true {
        "OpenSSH Server 正在运行"
    } else if data["installed"] == true {
        "OpenSSH Server 已安装，尚未启动"
    } else {
        "尚未安装 OpenSSH Server"
    }
    .into();
    Ok(data)
}

/// Launch only a built-in fixed command via the system consent prompt.
/// All buffers remain alive until ShellExecuteExW has returned.
pub(super) fn elevate() -> Result<()> {
    let dir = system()?;
    let exe: Vec<_> = dir
        .join(POWERSHELL)
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let cwd: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
    let args: Vec<_> = format!(
        "-NoLogo -NoProfile -NonInteractive -WindowStyle Hidden -EncodedCommand {}",
        encoded(INSTALLER)
    )
    .encode_utf16()
    .chain([0])
    .collect();
    let mut launch = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: exe.as_ptr(),
        lpParameters: args.as_ptr(),
        lpDirectory: cwd.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    let start = Instant::now();
    // SAFETY: the shell receives live terminated strings and valid output storage.
    unsafe {
        let initialized = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) >= 0;
        let ok = ShellExecuteExW(&mut launch);
        let err = io::Error::last_os_error();
        if initialized {
            CoUninitialize();
        }
        if ok == 0 {
            if err.raw_os_error() == Some(ERROR_CANCELLED as i32) {
                bail!("已取消管理员授权");
            }
            return Err(err).context("无法请求 Windows 管理员授权");
        }
        let process = launch.hProcess;
        ensure!(!process.is_null(), "无法跟踪 OpenSSH Server 安装进度");
        let remaining = Duration::from_secs(600).saturating_sub(start.elapsed());
        let wait = WaitForSingleObject(process, remaining.as_millis() as u32);
        let mut code = 0;
        let done = wait == WAIT_OBJECT_0 && GetExitCodeProcess(process, &mut code) != 0;
        CloseHandle(process);
        ensure!(
            wait != WAIT_TIMEOUT,
            "安装等待超时，系统可能仍在安装，请稍后刷新状态"
        );
        ensure!(done, "无法确认 OpenSSH Server 安装结果");
        setup_result(code)
    }
}
