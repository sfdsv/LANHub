#![cfg_attr(windows, windows_subsystem = "windows")]
//! Only a drive, its observed serial number and one local pipe are accepted.
//! There is no command for opening a path, deleting files, or executing a program.
use std::{ffi::OsString, process::ExitCode};

fn request(args: impl Iterator<Item = OsString>) -> Option<(char, u32, u32, String)> {
    let mut args = args.map(|s| s.into_string().ok());
    let drive = args.next()??;
    let letter = drive.chars().next()?;
    let serial = args.next()??.parse().ok()?;
    let pid = args.next()??.parse().ok()?;
    let ticket = args.next()??;
    (drive.len() == 1
        && letter.is_ascii_uppercase()
        && pid != 0
        && ticket.len() == 32
        && ticket.bytes().all(|b| b.is_ascii_hexdigit())
        && args.next().is_none())
    .then_some((letter, serial, pid, ticket))
}

fn main() -> ExitCode {
    let Some(_request) = request(std::env::args_os().skip(1)) else {
        return ExitCode::from(2);
    };
    #[cfg(windows)]
    {
        let (drive, serial, pid, ticket) = _request;
        if lanhub_ntfs::serve(drive, serial, pid, &ticket).is_ok() {
            return ExitCode::SUCCESS;
        }
    }
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_a_drive_and_one_local_session() {
        let ticket = "0123456789abcdef0123456789abcdef";
        let check = |args: &[&str]| request(args.iter().map(OsString::from)).is_some();
        assert!(check(&["D", "0", "12", ticket]));
        assert!(check(&["C", "4294967295", "12", ticket]));
        for bad in ["", "C:", r"C:\", "c", "1", "é", "Z/file", r"\\server\share"] {
            assert!(!check(&[bad, "0", "12", ticket]));
        }
        assert!(!check(&["C", "5", "0", ticket]));
        assert!(!check(&["C", "5", "12", r"\\remote\pipe\test"]));
        assert!(!check(&["C", "5", "12", ticket, "--output"]));
        assert!(!check(&["--invalid"]));
    }
}
