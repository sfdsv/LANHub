//! Explicit, recoverable Linux home cleanup over the same pinned SSH endpoint as the scan.
use super::{Endpoint, Job, RemoteEntry, Reply, ssh_command};
use async_channel::Receiver;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    io::{self, Read},
    process::Stdio,
    sync::atomic::Ordering::Relaxed,
    thread,
};

// Also tested against descendants before moving a whole directory. Static ASCII names only.
const PROTECTED: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".pki",
    ".config",
    ".local",
    ".dotfiles",
    ".password-store",
    ".kube",
    ".aws",
    ".azure",
    ".docker",
    ".git",
    ".hg",
    ".svn",
    ".netrc",
    ".git-credentials",
    ".bashrc",
    ".zshrc",
    ".profile",
    ".bash_profile",
    ".env",
    ".npmrc",
    ".pypirc",
    "authorized_keys",
    "authorized_keys2",
    "known_hosts",
    "id_rsa",
    "id_ecdsa",
    "id_ed25519",
    "id_dsa",
    "credentials",
    "credentials.json",
    "credentials.toml",
    "nuget.config",
    "settings.xml",
    "settings-security.xml",
    "gradle.properties",
    ".env.local",
    "device.der",
    "peer.der",
    "devices.json",
    "keyrings",
];
const SECRET_EXT: &[&str] = &[".key", ".pem", ".ppk", ".p12", ".pfx", ".kdbx"];

fn component(name: &str) -> bool {
    (1..=255).contains(&name.len())
        && !matches!(name, "." | "..")
        && name.trim() == name
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(c, '/' | '\\' | '\u{fffd}' | '\u{feff}' | '\u{061c}'
                    | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}')
        })
}

fn safe_name(name: &str) -> bool {
    if !component(name) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    !PROTECTED.contains(&lower.as_str()) && !SECRET_EXT.iter().any(|ext| lower.ends_with(ext))
}

fn valid_identity(value: &str) -> bool {
    let mut fields = value.split(':');
    let decimal = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    fields.next().is_some_and(decimal)
        && fields.next().is_some_and(decimal)
        && fields.next().is_some_and(|time| {
            time.split_once('.')
                .is_some_and(|(s, ns)| decimal(s) && decimal(ns) && ns.len() == 10)
        })
        && fields.next().is_none()
}

pub fn eligible(relative: &str, item: &RemoteEntry) -> bool {
    if !safe_name(&item.name) || item.identity.len() > 96 || !valid_identity(&item.identity) {
        return false;
    }
    if relative.is_empty() {
        return !item.name.starts_with('.') || (item.dir && item.name == ".cache");
    }
    if relative.len() >= 4096 || !relative.split('/').all(safe_name) {
        return false;
    }
    // Permit developer caches but do not expose their sibling credentials or account state.
    let mut path = relative
        .split('/')
        .chain(std::iter::once(item.name.as_str()));
    match path.next().unwrap_or_default() {
        ".cache" => true,
        ".vscode-server" | ".vscode-server-insiders" => match path.next() {
            Some("data") => matches!(
                path.next(),
                Some("logs" | "CachedData" | "CachedExtensionVSIXs" | "CachedProfilesData")
            ),
            Some("extensions" | "bin" | "cli") => true,
            _ => false,
        },
        ".nuget" => matches!(path.next(), Some("packages" | "plugins-cache")),
        ".cargo" => matches!(path.next(), Some("registry" | "git")),
        ".npm" => matches!(path.next(), Some("_cacache" | "_logs" | "_npx")),
        ".gradle" => matches!(path.next(), Some("caches" | "daemon" | "wrapper")),
        ".m2" => path.next() == Some("repository"),
        ".dotnet" => path.next() == Some("TelemetryStorageService"),
        name => !name.starts_with('.'),
    }
}

// Traverse only physical, user-owned parents. Refuse nested bind mounts even on the same
// device, including mounts below a directory that would otherwise be moved wholesale.
// Check the scanned object's inode, device, ctime, kind and owner again just before gio.
const SCRIPT: &str = r#"
set -euo pipefail
decode() { printf '%s' "$1" | base64 -d; }
home=$(decode "$1")
path=$(decode "$2")
expected=$(decode "$3")
user=$(decode "$4")
kind=$5
[[ $(uname -s) == Linux && $UID != 0 && $UID == "$EUID" && $HOME == "$home" ]] || exit 41
IFS=: read -r login _ uid gid _ registered _ < <(getent passwd "$UID") || exit 41
[[ $uid == "$UID" && $login == "$user" && $registered == "$home" ]] || exit 41
[[ -x /usr/bin/gio ]] || exit 44
target="$home/$path"
trash="$home/.local/share/Trash"

check_mounts() {
    local where root=no
    while IFS=' ' read -r _ _ _ _ where _; do
        printf -v where '%b' "$where"
        [[ $where == / ]] && root=yes
        [[ $where == "$home/"* ]] || continue
        if [[ $target == "$where" || $target == "$where/"* || $where == "$target/"* ||
              $trash == "$where" || $trash == "$where/"* || $where == "$trash/"* ]]; then
            exit 42
        fi
    done < /proc/self/mountinfo
    [[ $root == yes ]] || exit 42
}

# Allow a private primary group on distributions using umask 0002.
check_dir() {
    local owner group mode group_name group_id members
    [[ ! -L $1 && -d $1 ]] || exit 42
    read -r owner group mode < <(stat -c '%u %g %a' -- "$1") || exit 42
    [[ $owner == "$UID" ]] && (( !(8#$mode & 0002) )) || exit 42
    if (( 8#$mode & 0020 )); then
        IFS=: read -r group_name _ group_id members < <(getent group "$gid") || exit 42
        [[ $group == "$gid" && $group_id == "$gid" && $group_name == "$user" &&
           ( -z $members || $members == "$user" ) ]] || exit 42
    fi
}

check_mounts
check_dir "$home"
cd -P -- "$home" || exit 42
[[ $PWD == "$home" ]] || exit 42
check_trash() {
    local part
    for part in .local .local/share .local/share/Trash .local/share/Trash/files .local/share/Trash/info; do
        part="$home/$part"
        [[ ! -e $part && ! -L $part ]] || check_dir "$part"
    done
}
parent=$home
IFS=/ read -ra components <<< "$path"
name=${components[-1]}
unset 'components[-1]'
for part in "${components[@]}"; do
    parent="$parent/$part"
    check_dir "$parent"
    cd -P -- "$parent" || exit 42
    [[ $PWD == "$parent" ]] || exit 42
done
verify() {
    [[ ! -L ./$name && $PWD/$name == "$target" ]] || exit 42
    actual=$(find -P "./$name" -maxdepth 0 -printf '%D:%i:%C@:%y:%U:%n') || exit 43
    [[ $kind != f || ${actual##*:} == 1 ]] || exit 42
    [[ ${actual%:*} == "$expected:$kind:$UID" ]] || exit 43
}
verify
if [[ $kind == d ]]; then
    blocked=$(timeout 90 find -P "./$name" -xdev -mindepth 1 \
        \( ! \( -type f -o -type d -o -type l \) -o ! -uid "$UID" @NAMES@ \) \
        -printf x -quit) || exit 45
    [[ -z $blocked ]] || exit 45
fi
check_mounts
check_trash
[[ $(pwd -P) == "$parent" ]] || exit 42
verify
/usr/bin/gio trash -- "$target" || exit 46
printf 'LANHUB_TRASH_OK\n'
"#;

fn script(user: &str, home: &str, relative: &str, item: &RemoteEntry) -> Reply<String> {
    if !component(user)
        || !home
            .strip_prefix('/')
            .is_some_and(|p| p.split('/').all(component))
        || home.len() + relative.len() + item.name.len() + 2 >= 4096
        || !eligible(relative, item)
    {
        return Err("无法安全核对路径或该项目受保护".into());
    }
    let path = if relative.is_empty() {
        item.name.clone()
    } else {
        format!("{relative}/{}", item.name)
    };
    let mut checks = String::new();
    for name in PROTECTED {
        checks.push_str(&format!(" -o -iname '{name}'"));
    }
    for ext in SECRET_EXT {
        checks.push_str(&format!(" -o -iname '*{ext}'"));
    }
    // Only the fixed script is shell quoted. No user data appears in shell source.
    let body = SCRIPT.replace("@NAMES@", &checks).replace('\'', "'\\''");
    Ok(format!(
        r#"/usr/bin/env -i HOME="$HOME" PATH=/usr/bin:/bin LC_ALL=C GIO_USE_VFS=local /bin/bash --noprofile --norc -c '{body}' lanhub {} {} {} {} {}"#,
        STANDARD.encode(home),
        STANDARD.encode(path),
        STANDARD.encode(&item.identity),
        STANDARD.encode(user),
        if item.dir { "d" } else { "f" },
    ))
}

const UNKNOWN: &str = "未确认移动结果，请刷新目录并查看远端回收站";

fn submit(endpoint: &Endpoint, script: &str) -> Reply<()> {
    // Unlike read-only probes, never kill or retry a submitted move on UI cancellation.
    let mut cmd = ssh_command(endpoint, script)?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .env_remove("LANHUB_TOKEN")
        .env_remove("LANHUB_PORT")
        .spawn()
        .map_err(|_| "无法启动 SSH")?;
    let mut stdout = child.stdout.take().unwrap();
    let mut marker = [0; b"LANHUB_TRASH_OK\n".len()];
    let ack = stdout.read_exact(&mut marker).is_ok() && &marker == b"LANHUB_TRASH_OK\n";
    let _ = io::copy(&mut stdout, &mut io::sink());
    match child.wait().ok().and_then(|s| s.code()) {
        Some(0) if ack => Ok(()),
        Some(41) => Err("请核对远端登录用户及主目录".into()),
        Some(42) => Err("路径包含挂载、链接或不安全的目录".into()),
        Some(43) => Err("项目已变化或不属于当前用户，请刷新".into()),
        Some(44) => Err("远端未安装 gio，无法移入回收站".into()),
        Some(45) => Err("目录中有受保护项目或无法完成安全检查".into()),
        Some(46) => Err("移入远端回收站失败，请检查权限和回收站支持".into()),
        _ => Err(UNKNOWN.into()),
    }
}

pub fn move_item(
    endpoint: Endpoint,
    home: String,
    relative: String,
    item: RemoteEntry,
    job: &Job,
) -> Receiver<Reply<()>> {
    let (tx, rx) = async_channel::bounded(1);
    let stop = job.token();
    thread::spawn(move || {
        let result = script(&endpoint.user, &home, &relative, &item).and_then(|command| {
            if stop.load(Relaxed) {
                return Err("已取消".into());
            }
            submit(&endpoint, &command)
        });
        let _ = tx.send_blocking(result);
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> RemoteEntry {
        RemoteEntry {
            name: name.to_string(),
            dir: true,
            bytes: 0,
            identity: "66306:397395:1798687120.6983258650".into(),
        }
    }

    #[test]
    fn permits_scanned_items_but_protects_home_credentials_and_configuration() {
        for (parent, name) in [
            ("", "下载 (2026)"),
            ("", ".cache"),
            (".vscode-server", "extensions"),
            (".nuget/packages", "lib"),
            (".cache", "old"),
            (".vscode-server/data", "logs"),
        ] {
            assert!(eligible(parent, &entry(name)), "{parent}/{name}");
        }
        for (parent, name) in [
            ("", ".nuget"),
            ("", ".vscode-server"),
            ("", ".ssh"),
            ("", ".profile"),
            ("", ".local"),
            (".local/share", "Trash"),
            (".config", "app"),
            ("project/.ssh", "config"),
            ("tmp", "id_ed25519"),
            ("tmp", "key.PEM"),
            (".cache", "authorized_keys"),
            (".vscode-server", "data"),
            (".cargo/bin", "cargo"),
            (".vscode-server/data/User", "settings.json"),
            (".nuget/NuGet", "NuGet.Config"),
        ] {
            assert!(!eligible(parent, &entry(name)), "{parent}/{name}");
        }
    }

    #[test]
    fn refuses_aliases_malformed_names_and_stale_formats_before_ssh() {
        for path in ["../x", "a/..", "a//b", "/a", "a/", ".", "./x", "a\\b"] {
            assert!(!eligible(path, &entry("x")));
        }
        for name in [
            "",
            "..",
            ".",
            "../x",
            "a/b",
            "a\\b",
            "x\n",
            "a\0b",
            " y",
            "x\u{200b}",
            "a\u{202e}b",
            "\u{fffd}",
        ] {
            assert!(!eligible("", &entry(name)));
        }
        for home in ["", "/", "/tmp/../root", "/home/me/", "C:\\Users\\me"] {
            assert!(script("me", home, "", &entry("x")).is_err());
        }
        for raw in [
            "",
            "1:2:3",
            "1:2:3.0",
            "a:2:3.0000000000",
            "1:2:3.0000000000;true",
        ] {
            let mut item = entry("x");
            item.identity = raw.to_string();
            assert!(!eligible("", &item));
        }
    }

    #[test]
    fn shell_receives_data_only_as_base64_and_has_no_permanent_fallback() {
        let mut file = entry("photo ' $(false); *.jpg");
        file.dir = false;
        let command = script("alice", "/home/alice", "Downloads", &file).unwrap();
        assert!(!command.contains(&file.name));
        assert!(command.contains(&STANDARD.encode(format!("Downloads/{}", file.name))));
        assert!(command.ends_with(" f"));
        assert!(command.contains("gio trash --"));
        assert!(!command.contains("--empty"));
        assert!(!command.contains("rm -"));
        assert!(!command.contains("@NAMES@"));
        #[cfg(target_os = "linux")]
        {
            let status = std::process::Command::new("/bin/bash")
                .args(["-n", "-c", &command])
                .status()
                .unwrap();
            assert!(status.success());
            let status = std::process::Command::new("/bin/bash")
                .args(["-n", "-c", SCRIPT])
                .status()
                .unwrap();
            assert!(status.success());
        }
    }
}
