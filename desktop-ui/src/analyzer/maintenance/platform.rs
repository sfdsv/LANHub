//! Default cache locations are allowlists. A tool can decline a location,
//! but its configuration must never widen a cleanup action.
use super::tools::Kind::{self, *};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn regular_user() -> bool {
    #[cfg(target_os = "linux")]
    return !rustix::process::geteuid().is_root();
    #[cfg(target_os = "macos")]
    // SAFETY: geteuid takes no arguments and has no preconditions.
    return unsafe { libc::geteuid() } != 0;
    #[cfg(windows)]
    true
}

pub(super) fn identity(path: &Path, meta: &fs::Metadata, system: bool) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        #[cfg(target_os = "linux")]
        let uid = rustix::process::geteuid().as_raw();
        #[cfg(target_os = "macos")]
        // SAFETY: geteuid takes no arguments and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let _ = path;
        (meta.uid() == if system { 0 } else { uid }).then_some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        if system {
            return None;
        }
        crate::usage::directory_identity(path).ok()
    }
}

pub(super) fn same_volume(home: &Path, path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    return crate::cleanup::same_mount(home, path);
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((home.metadata(),path.metadata()), (Ok(a),Ok(b)) if a.dev()==b.dev())
    }
    #[cfg(windows)]
    // check_local has already rejected reparse points along the path.
    path.starts_with(home)
}

pub(super) fn cache_roots(kind: Kind) -> &'static [&'static str] {
    match kind {
        Http if cfg!(windows) => &[
            "AppData/Local/NuGet/v3-cache",
            "AppData/Local/NuGet/http-cache",
        ],
        Http => &[
            ".local/share/NuGet/http-cache",
            ".local/share/NuGet/v3-cache",
            "Library/Application Support/NuGet/http-cache",
            "Library/Application Support/NuGet/v3-cache",
        ],
        Packages => &[".nuget/packages"],
        Npm if cfg!(windows) => &["AppData/Local/npm-cache"],
        Npm => &[".npm"],
        Pip if cfg!(windows) => &["AppData/Local/pip/Cache"],
        Pip if cfg!(target_os = "macos") => &["Library/Caches/pip"],
        Pip => &[".cache/pip"],
        Go if cfg!(windows) => &["AppData/Local/go-build"],
        Go if cfg!(target_os = "macos") => &["Library/Caches/go-build"],
        Go => &[".cache/go-build"],
        _ => &[],
    }
}

pub(super) fn matches_root(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut a = a.components();
        let mut b = b.components();
        loop {
            match (a.next(), b.next()) {
                (Some(x), Some(y)) if x.as_os_str().eq_ignore_ascii_case(y.as_os_str()) => (),
                (None, None) => return true,
                _ => return false,
            }
        }
    }
    #[cfg(unix)]
    {
        a == b
    }
}

#[cfg(unix)]
pub(super) fn tool(kind: Kind, home: &Path) -> Option<PathBuf> {
    let paths: &[&str] = match kind {
        #[cfg(target_os = "linux")]
        Journal => &["/usr/bin/journalctl"],
        #[cfg(target_os = "linux")]
        Apt => &["/usr/bin/apt-get"],
        Http | Packages => &[
            "/usr/bin/dotnet",
            "/usr/local/bin/dotnet",
            "/usr/local/share/dotnet/dotnet",
            "/opt/homebrew/bin/dotnet",
            ".dotnet/dotnet",
        ],
        Npm => &[
            "/usr/bin/npm",
            "/opt/homebrew/bin/npm",
            "/usr/local/bin/npm",
            ".nvs/default/bin/npm",
        ],
        // Avoid /usr/bin/pip3 on macOS: Apple developer shims can prompt to install Xcode.
        Pip if cfg!(target_os = "macos") => &["/opt/homebrew/bin/pip3", "/usr/local/bin/pip3"],
        Pip => &["/usr/bin/pip3", "/usr/local/bin/pip3"],
        Go => &[
            "/usr/local/go/bin/go",
            "/opt/homebrew/bin/go",
            "/usr/local/bin/go",
            "/usr/bin/go",
        ],
        _ => return None,
    };
    paths
        .iter()
        .map(|name| home.join(name))
        .find(|p| p.is_file())
}

#[cfg(windows)]
fn npm_cli(node: &Path) -> PathBuf {
    node.with_file_name("node_modules/npm/bin/npm-cli.js")
}

#[cfg(windows)]
pub(super) fn tool(kind: Kind, home: &Path) -> Option<PathBuf> {
    let mut bins = Vec::new();
    let programs = env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    let exe = match kind {
        Http | Packages => {
            bins.extend([programs.join("dotnet"), home.join(".dotnet")]);
            "dotnet.exe"
        }
        Npm => {
            bins.push(programs.join("nodejs"));
            "node.exe"
        }
        Go => {
            bins.push(programs.join("Go/bin"));
            "go.exe"
        }
        Pip => "pip.exe",
        _ => return None,
    };
    // Also support installations on other fixed drives, with no cmd.exe,
    // PATHEXT search, PATH scripts, shares, or relative working directories.
    for bin in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        use std::path::{Component, Prefix};
        let Some(Component::Prefix(prefix)) = bin.components().next() else {
            continue;
        };
        if !bin.is_absolute() || !matches!(prefix.kind(), Prefix::Disk(_)) {
            continue;
        }
        let drive: PathBuf = bin.components().take(2).collect();
        let programs = drive.join("Program Files");
        let valid = match kind {
            Http | Packages => matches_root(&bin, &programs.join("dotnet")),
            Npm => matches_root(&bin, &programs.join("nodejs")),
            Go => matches_root(&bin, &programs.join("Go/bin")),
            Pip => {
                let Some(root) = bin.parent() else { continue };
                let Some(name) = root.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some(install) = root.parent() else {
                    continue;
                };
                bin.ends_with("Scripts")
                    && name.strip_prefix("Python3").is_some_and(|ver| {
                        ver.len() <= 2 && ver.bytes().all(|b| b.is_ascii_digit())
                    })
                    && (install.parent().is_none()
                        || matches_root(install, &programs)
                        || matches_root(install, &home.join("AppData/Local/Programs/Python")))
            }
            _ => false,
        };
        if valid {
            bins.push(bin);
        }
    }
    bins.into_iter().map(|dir| dir.join(exe)).find(|tool| {
        crate::usage::check_local(tool).is_ok()
            && tool.is_file()
            && (kind != Npm
                || crate::usage::check_local(&npm_cli(tool)).is_ok() && npm_cli(tool).is_file())
    })
}

pub(super) fn command(kind: Kind, tool: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(tool);
    cmd.env_clear().env("HOME", home);
    let bin = tool.parent().unwrap_or(home);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let system =
            PathBuf::from(env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()));
        let local = home.join("AppData/Local");
        cmd.current_dir(system.join("System32"))
            .creation_flags(0x08000000)
            .env("SystemRoot", &system)
            .env("WINDIR", &system)
            .env("USERPROFILE", home)
            .env("LOCALAPPDATA", &local)
            .env("APPDATA", home.join("AppData/Roaming"))
            .env("TEMP", local.join("Temp"))
            .env("TMP", local.join("Temp"))
            .env(
                "PATH",
                env::join_paths([bin, &system.join("System32")]).unwrap_or_default(),
            );
        for key in [
            "ProgramFiles",
            "ProgramData",
            "PROCESSOR_ARCHITECTURE",
            "SystemDrive",
            "USERNAME",
        ] {
            if let Some(val) = env::var_os(key) {
                cmd.env(key, val);
            }
        }
        if kind == Npm {
            cmd.arg(npm_cli(tool));
        }
    }
    #[cfg(unix)]
    {
        let _ = kind;
        cmd.current_dir("/").env(
            "PATH",
            env::join_paths([bin, Path::new("/usr/bin"), Path::new("/bin")]).unwrap_or_default(),
        );
    }
    cmd
}
