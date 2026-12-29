use super::*;
use serde_json::json;

/// Rejection must happen before probing the system or requesting UAC.
#[test]
fn requires_boolean_consent() {
    for request in [
        json!({}),
        json!({"confirm":false}),
        json!({"confirm":1}),
        json!({"confirm":"true"}),
    ] {
        assert!(install(&request).unwrap_err().to_string().contains("确认"));
    }
}

/// The fixed UTF-16LE command must fit within the Windows command line limit.
#[test]
fn installer_is_bounded_and_fail_closed() {
    let len = (INSTALLER.encode_utf16().count() * 2).div_ceil(3) * 4;
    assert!(len < 31000);
    assert!(setup_result(0).is_ok());
    for error in [1, 10, 11, 12, 13, 14, 15, 16, 0xffff_ffff] {
        assert!(setup_result(error).is_err());
    }
}

/// Unix has an SSH client indicator, not a Windows installation path.
#[cfg(unix)]
#[test]
fn client_only() {
    let data = status().unwrap();
    assert_eq!(data["windows"], false);
    assert!(data["installed"].is_boolean());
    assert!(
        install(&json!({"confirm":true}))
            .unwrap_err()
            .to_string()
            .contains("Windows")
    );
}

/// Only exercise the installer under Linux with in-memory fake Windows cmdlets.
/// No service, firewall, key or elevation API exists in this test environment.
#[cfg(target_os = "linux")]
#[test]
fn simulate_windows_setup() {
    use std::process::Command;
    let shell = "/usr/bin/pwsh";
    if !std::path::Path::new(shell).is_file() {
        eprintln!("PowerShell not available for Linux simulation");
        return;
    }
    let script = format!("{}\n{INSTALLER}", include_str!("mock.ps1"));
    let guard = "guard Block 22 TCP Inbound True\nadd\n";
    let remove = "remove LANHub-OpenSSH-Setup-Block\n";
    let start = "set sshd Automatic\nstart sshd\n";
    let scope = "Allow Domain Private LocalSubnet 22 TCP Inbound True\n";
    let disable = "disable OpenSSH-Server-In-TCP\n";
    for (scenario, code, expected) in [
        ("running", 0, String::new()),
        ("stopped", 0, start.to_owned()),
        ("custom", 14, String::new()),
        ("existing-rule", 11, String::new()),
        ("other-rule", 11, String::new()),
        ("range-rule", 11, String::new()),
        (
            "other-app",
            0,
            format!("{guard}edit {scope}{remove}{start}"),
        ),
        ("occupied", 11, String::new()),
        ("config", 11, String::new()),
        ("fresh", 0, format!("{guard}edit {scope}{remove}{start}")),
        ("no-rule", 0, format!("{guard}new {scope}{remove}{start}")),
        ("restart", 15, format!("{guard}edit {scope}{remove}")),
        ("dism-error", 13, format!("{guard}{disable}{remove}")),
        ("broad", 12, format!("{guard}edit {scope}{disable}{remove}")),
        ("unsafe", 16, format!("{guard}edit {scope}")),
    ] {
        let output = Command::new(shell)
            .env("LANHUB_TEST_SCENARIO", scenario)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &script,
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{scenario}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            expected,
            "{scenario}"
        );
    }
}
