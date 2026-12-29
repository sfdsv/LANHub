//! Pure drive and argument handling, independent of Windows process APIs.
use crate::records;
use anyhow::{Context, Result, ensure};
use std::path::PathBuf;

const SSH: &str = "ssh_command=ssh.exe -oBatchMode=yes -oStrictHostKeyChecking=yes -oUpdateHostKeys=no -oForwardAgent=no -oClearAllForwardings=yes -oControlPath=none -oPermitLocalCommand=no -oConnectTimeout=10 -oServerAliveInterval=15 -oServerAliveCountMax=3";

/// Only a single uppercase drive letter is ever incorporated into a state filename.
pub(super) fn record_path(target: &str) -> Result<PathBuf> {
    ensure!(
        matches!(target.as_bytes(), [b'D'..=b'Z', b':']),
        "请选择空闲盘符"
    );
    Ok(PathBuf::from(format!("sshfs-{}.json", &target[..1])))
}

/// The local alias and remote path are separate from the constant SSH command.
/// An empty path after the colon is SSHFS's spelling of the remote home.
pub(super) fn arguments(source: &str, target: &str, token: &str) -> Result<Vec<String>> {
    record_path(target)?;
    let (alias, remote) = source.split_once(':').context("挂载来源无效")?;
    ensure!(
        alias
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
            && alias
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c)),
        "SSH 别名无效"
    );
    ensure!(
        source.len() <= 4096
            && (remote == "~" || remote.starts_with('/'))
            && records::printable(remote)
            && !remote.contains(['"', '\\'])
            && records::identifier(token),
        "远程目录或挂载标识无效"
    );
    let location = if remote == "~" {
        format!("{alias}:")
    } else {
        source.to_owned()
    };
    Ok(vec![
        "-f".into(),
        location,
        target.into(),
        "-o".into(),
        format!("idmap=user,volname=LANHub,fsname=LANHub-{token},reconnect,sshfs_sync"),
        "-o".into(),
        SSH.into(),
    ])
}

/// Recognize common external SSHFS positional arguments. Never expose options,
/// arbitrary service commands or other process arguments to the UI.
pub(super) fn external(args: &[String]) -> Option<(String, String)> {
    let target = args
        .iter()
        .find(|v| matches!(v.as_bytes(), [b'A'..=b'Z' | b'a'..=b'z', b':']))?;
    let src = args.iter().find(|v| {
        let Some((host, path)) = v.split_once(':') else {
            return false;
        };
        !host.is_empty()
            && !host.starts_with('-')
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-@.%!".contains(&c))
            && (path.is_empty() || path.starts_with(['/', '~']))
            && v.as_str() != target
            && records::printable(v)
    })?;
    Some((src.clone(), target.to_ascii_uppercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    const KEY: &str = "0123456789abcdef0123456789abcdef";

    /// Reject malformed destinations before building filenames or launching a process.
    #[test]
    fn drive_is_one_letter() {
        for bad in ["", "C:", "z:", "Z:/", "../E:", "A:A", "X:\0", "Ｘ:"] {
            assert!(record_path(bad).is_err());
            assert!(arguments("box:~", bad, KEY).is_err());
        }
        assert_eq!(record_path("X:").unwrap(), PathBuf::from("sshfs-X.json"));
    }

    /// SSH options are fixed regardless of remote text and authentication never prompts.
    #[test]
    fn remote_is_one_argument() {
        let source = "test_box:/数据 1/-o foo,bar";
        let args = arguments(source, "Y:", KEY).unwrap();
        assert_eq!(args[1], source);
        assert_eq!(args[2], "Y:");
        assert!(args[4].contains(KEY));
        assert!(args[4].contains("sshfs_sync"));
        assert_eq!(args.last().unwrap(), SSH);
        for required in [
            "BatchMode=yes",
            "StrictHostKeyChecking=yes",
            "UpdateHostKeys=no",
        ] {
            assert!(SSH.contains(required));
        }
        assert_eq!(arguments("118:~", "D:", KEY).unwrap()[1], "118:");
    }

    /// Quoted or option-like aliases cannot change the executed command.
    #[test]
    fn no_option_injection() {
        for source in [
            "-V:/",
            "user@host:/",
            "name -p22:~",
            "name:relative",
            "name:/line\nbreak",
            "host:/x\" -oProxyCommand=cmd",
            "host:/x\\",
        ] {
            assert!(arguments(source, "Z:", KEY).is_err());
        }
        assert!(arguments("box:~", "Z:", "not-an-id").is_err());
    }

    /// Inventory exposes only source and drive, never secrets from other arguments.
    #[test]
    fn external_sshfs() {
        let args = [
            "-f",
            "-o",
            "IdentityFile=C:/private/key",
            "person@host:/中文 目录",
            "y:",
        ]
        .map(str::to_owned);
        assert_eq!(
            external(&args),
            Some(("person@host:/中文 目录".into(), "Y:".into()))
        );
        assert_eq!(external(&args[..3]), None);
    }
}
