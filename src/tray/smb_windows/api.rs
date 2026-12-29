//! Only WNet handles authentication. Neither passwords nor usernames cross
//! the worker IPC, and no command lines or persistent profiles are involved.
use anyhow::{Context, Result, bail, ensure};
use std::{
    mem::{offset_of, size_of, size_of_val},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_ASSIGNED, ERROR_BAD_NET_NAME,
        ERROR_BAD_NETPATH, ERROR_CANCELLED, ERROR_CONNECTION_UNAVAIL,
        ERROR_DEVICE_ALREADY_REMEMBERED, ERROR_DEVICE_IN_USE, ERROR_FILE_NOT_FOUND,
        ERROR_INVALID_PASSWORD, ERROR_LOGON_FAILURE, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS,
        ERROR_NO_NETWORK, ERROR_NOT_CONNECTED, ERROR_OPEN_FILES, ERROR_SESSION_CREDENTIAL_CONFLICT,
        GetLastError, HANDLE,
    },
    NetworkManagement::WNet::{
        CONNECT_INTERACTIVE, CONNECT_TEMPORARY, NETRESOURCEW, RESOURCE_CONNECTED,
        RESOURCETYPE_DISK, WNetAddConnection2W, WNetCancelConnection2W, WNetCloseEnum,
        WNetEnumResourceW, WNetGetConnectionW, WNetGetProviderNameW, WNetOpenEnumW,
    },
    Security::{
        Authentication::Identity::{
            LsaFreeReturnBuffer, LsaGetLogonSessionData, SECURITY_LOGON_SESSION_DATA,
        },
        GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenStatistics,
    },
    Storage::FileSystem::{GetLogicalDrives, QueryDosDeviceW},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

// Winnetwk.h. Query the registered localized name instead of hardcoding
// "Microsoft Windows Network" or letting MPR choose an unrelated provider.
const WNNC_NET_LANMAN: u32 = 0x0002_0000;
const MAX_NAME: usize = 32768;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn string(units: &[u16]) -> Option<String> {
    let n = units.iter().position(|&c| c == 0)?;
    String::from_utf16(&units[..n])
        .ok()
        .filter(|s| !s.is_empty())
}

fn provider() -> Result<String> {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: len is the writable buffer length in UTF-16 units.
    let rc = unsafe { WNetGetProviderNameW(WNNC_NET_LANMAN, buf.as_mut_ptr(), &mut len) };
    ensure!(rc == 0, "找不到 Windows SMB 提供程序（{rc}）");
    string(&buf).context("Windows SMB 提供程序名称无效")
}

/// A token's authentication ID is local to the current boot. Include the
/// logon time so an old ownership record cannot survive LUID reuse.
pub(super) fn session() -> Result<[u8; 16]> {
    let mut token = null_mut();
    let mut stats = TOKEN_STATISTICS::default();
    let mut len = 0;
    let mut data = null_mut();
    // SAFETY: outputs are native structs. Close the token and release the LSA
    // buffer before returning, without copying any account or domain strings.
    let time = unsafe {
        ensure!(
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) != 0,
            "无法核验 Windows 登录令牌"
        );
        let ok = GetTokenInformation(
            token,
            TokenStatistics,
            (&raw mut stats).cast(),
            size_of_val(&stats) as u32,
            &mut len,
        );
        CloseHandle(token);
        ensure!(ok != 0, "无法核验 Windows 登录标识");
        let rc = LsaGetLogonSessionData(&stats.AuthenticationId, &mut data);
        ensure!(rc == 0 && !data.is_null(), "无法核验 Windows 登录会话");
        let end = offset_of!(SECURITY_LOGON_SESSION_DATA, LogonTime) + size_of::<i64>();
        let time = if (*data).Size as usize >= end {
            (*data).LogonTime
        } else {
            0
        };
        LsaFreeReturnBuffer(data.cast());
        time
    };
    ensure!(time > 0, "无法核验 Windows 登录时间");
    let mut id = [0u8; 16];
    id[..4].copy_from_slice(&stats.AuthenticationId.LowPart.to_le_bytes());
    id[4..8].copy_from_slice(&stats.AuthenticationId.HighPart.to_le_bytes());
    id[8..].copy_from_slice(&time.to_le_bytes());
    Ok(id)
}

struct Enumeration(HANDLE);

impl Drop for Enumeration {
    fn drop(&mut self) {
        // SAFETY: created exactly once after a successful WNetOpenEnumW.
        unsafe {
            WNetCloseEnum(self.0);
        }
    }
}

/// NETRESOURCE strings are stored in the same buffer and become invalid on
/// the next enumeration call. Copy only aligned, bounded, terminated strings.
fn field(buf: &[usize], ptr: *mut u16) -> Option<String> {
    let offset = ptr.addr().checked_sub(buf.as_ptr().addr())?;
    let remaining = size_of_val(buf).checked_sub(offset)?;
    if !offset.is_multiple_of(2) || remaining < 2 {
        return None;
    }
    // SAFETY: derive the slice from our allocation, never from a foreign
    // pointer. The checked range is inside the initialized, aligned buffer.
    let units = unsafe {
        std::slice::from_raw_parts(buf.as_ptr().cast::<u16>().add(offset / 2), remaining / 2)
    };
    string(units)
}

/// Enumerate the current session's connected disks only. No global network
/// browse, directory probes, remembered mappings, or implicit UNC sessions.
pub(super) fn connected() -> Result<Vec<(String, String)>> {
    let mut handle = null_mut();
    // SAFETY: a null resource is required for RESOURCE_CONNECTED.
    let rc = unsafe {
        WNetOpenEnumW(
            RESOURCE_CONNECTED,
            RESOURCETYPE_DISK,
            0,
            null(),
            &mut handle,
        )
    };
    if matches!(rc, ERROR_NO_NETWORK | ERROR_NO_MORE_ITEMS) {
        return Ok(Vec::new());
    }
    ensure!(rc == 0, "无法读取 Windows 网络映射（{rc}）");
    let enumeration = Enumeration(handle);
    let provider = provider()?;
    let mut disks = Vec::new();
    let mut buf = vec![0usize; 4096];
    loop {
        let capacity = size_of_val(buf.as_slice());
        let mut len = capacity as u32;
        let mut count = u32::MAX;
        // SAFETY: word storage is pointer-aligned for NETRESOURCEW, and
        // len is supplied in bytes. Nothing borrows the previous page.
        let rc = unsafe {
            WNetEnumResourceW(enumeration.0, &mut count, buf.as_mut_ptr().cast(), &mut len)
        };
        match rc {
            ERROR_NO_MORE_ITEMS => break,
            ERROR_MORE_DATA if (capacity + 1..=1024 * 1024).contains(&(len as usize)) => {
                buf.resize((len as usize).div_ceil(size_of::<usize>()), 0);
                continue;
            }
            0 if count == 0 => break,
            0 => {}
            _ => bail!("无法读取 Windows 网络映射（{rc}）"),
        }
        ensure!(
            count as usize <= capacity / size_of::<NETRESOURCEW>(),
            "Windows 网络映射清单无效"
        );
        // SAFETY: the API wrote count complete records into this buffer.
        let page = unsafe {
            std::slice::from_raw_parts(buf.as_ptr().cast::<NETRESOURCEW>(), count as usize)
        };
        for row in page {
            if row.dwType != RESOURCETYPE_DISK
                || field(&buf, row.lpProvider).as_deref() != Some(provider.as_str())
            {
                continue;
            }
            let Some(target) = field(&buf, row.lpLocalName).map(|s| s.to_ascii_uppercase()) else {
                continue;
            };
            if matches!(target.as_bytes(), [b'A'..=b'Z', b':'])
                && let Some(unc) = field(&buf, row.lpRemoteName)
            {
                disks.push((target, unc));
            }
        }
    }
    Ok(disks)
}

/// Return the first DOS-device name, excluding historical definitions.
fn device(local: &[u16]) -> Result<Option<String>> {
    let mut buf = vec![0u16; MAX_NAME];
    // SAFETY: local is a terminated drive name, and buf is writable.
    let n = unsafe { QueryDosDeviceW(local.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 {
        let error = unsafe { GetLastError() };
        ensure!(error == ERROR_FILE_NOT_FOUND, "无法核验本地盘符（{error}）");
        return Ok(None);
    }
    Ok(Some(string(&buf).context("无法识别 Windows 驱动器")?))
}

fn connection(local: &[u16]) -> Result<String, u32> {
    let mut buf = vec![0u16; MAX_NAME];
    let mut len = buf.len() as u32;
    // SAFETY: both strings are valid for this synchronous, read-only call.
    let rc = unsafe { WNetGetConnectionW(local.as_ptr(), buf.as_mut_ptr(), &mut len) };
    if rc == 0 {
        Ok(string(&buf).unwrap_or_default())
    } else {
        Err(rc)
    }
}

pub(super) fn current(target: &str, unc: &str) -> Option<String> {
    let local = wide(target);
    let name = connection(&local).ok()?;
    if !name.eq_ignore_ascii_case(unc) {
        return None;
    }
    device(&local).ok()?
}

pub(super) fn connect(unc: &str, target: &str) -> Result<()> {
    let mut local = wide(target);
    let mut remote = wide(unc);
    let mut name = wide(&provider()?);
    let mask = unsafe { GetLogicalDrives() };
    ensure!(
        mask != 0 && mask & (1 << (target.as_bytes()[0] - b'A')) == 0 && device(&local)?.is_none(),
        "盘符已被占用或无法核验，请重新选择"
    );
    match connection(&local) {
        Err(ERROR_NOT_CONNECTED) => {}
        Ok(_) | Err(ERROR_CONNECTION_UNAVAIL) => bail!("盘符已关联网络映射，请重新选择"),
        Err(code) => bail!("无法核验 Windows 网络盘符（{code}）"),
    }
    let resource = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpLocalName: local.as_mut_ptr(),
        lpRemoteName: remote.as_mut_ptr(),
        lpProvider: name.as_mut_ptr(),
        ..Default::default()
    };
    // SAFETY: NETRESOURCEW owns no strings, all buffers outlive the call.
    // Null credentials delegate any necessary prompt to the system provider.
    let rc = unsafe {
        WNetAddConnection2W(
            &resource,
            null(),
            null(),
            CONNECT_INTERACTIVE | CONNECT_TEMPORARY,
        )
    };
    match rc {
        0 => Ok(()),
        ERROR_CANCELLED => bail!("已取消 SMB 映射"),
        ERROR_ALREADY_ASSIGNED | ERROR_DEVICE_ALREADY_REMEMBERED => {
            bail!("盘符已被占用，请重新选择")
        }
        ERROR_SESSION_CREDENTIAL_CONFLICT => {
            bail!("已用其他账号连接此服务器，请先核对现有 Windows 连接")
        }
        ERROR_ACCESS_DENIED | ERROR_LOGON_FAILURE | ERROR_INVALID_PASSWORD => {
            bail!("SMB 登录失败或无共享访问权限")
        }
        ERROR_BAD_NET_NAME | ERROR_BAD_NETPATH => bail!("找不到 SMB 共享，请核对主机和共享名"),
        _ => bail!("Windows SMB 映射失败（{rc}）"),
    }
}

pub(super) fn disconnect(target: &str) -> Result<()> {
    let local = wide(target);
    // SAFETY: only the verified drive letter is passed. Do not affect other
    // shares, update saved profiles, or force the closure of open files.
    match unsafe { WNetCancelConnection2W(local.as_ptr(), 0, 0) } {
        0 => Ok(()),
        ERROR_OPEN_FILES | ERROR_DEVICE_IN_USE => bail!("SMB 盘仍在使用，请关闭相关文件后重试"),
        ERROR_NOT_CONNECTED => bail!("SMB 盘已断开，请刷新"),
        code => bail!("Windows 无法断开 SMB 盘（{code}）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumeration_strings_must_be_aligned_terminated_and_in_range() {
        let mut buf = [usize::MAX; 4];
        let ptr = buf.as_mut_ptr().cast::<u16>();
        let bytes = size_of_val(&buf);
        assert_eq!(field(&buf, null_mut()), None);
        assert_eq!(field(&buf, ptr), None);
        assert_eq!(field(&buf, ptr.wrapping_byte_add(1)), None);
        assert_eq!(field(&buf, ptr.wrapping_byte_add(bytes)), None);
        buf[0] = b'X' as usize | ((b':' as usize) << 16);
        buf[1] = 0;
        assert_eq!(field(&buf, ptr).as_deref(), Some("X:"));
    }
}
