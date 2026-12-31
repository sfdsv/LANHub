//! Linux Conda download archives. Package trees may be shared with environments.
use crate::{cleanup, probe, usage};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

type Check<T> = Result<T, &'static str>;
const INVALID: &str = "Conda 缓存位置或内容异常，已跳过";
const FAILED: &str = "无法确认 Conda 归档范围";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Plan {
    pub path: PathBuf,
    pub bytes: u64,
    pub tool: PathBuf,
    // Pin both the directory and each reported archive across confirmation.
    directory: (u64, u64),
    files: BTreeMap<String, (u64, u64, i64, i64)>,
}

#[derive(Deserialize)]
struct Config {
    pkgs_dirs: Vec<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    success: bool,
    tarballs: Tarballs,
}

#[derive(Deserialize)]
struct Tarballs {
    warnings: Vec<String>,
    total_size: u64,
    pkg_sizes: BTreeMap<PathBuf, BTreeMap<String, u64>>,
}

fn archive(name: &str) -> bool {
    !name.contains(['/', '\\'])
        && !name.starts_with('.')
        && !name.chars().any(char::is_control)
        && (name.ends_with(".conda") || name.ends_with(".tar.bz2"))
}

fn command(tool: &Path, home: &Path, path: &Path) -> Command {
    let mut cmd = Command::new(tool);
    cmd.current_dir("/")
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("PYTHONNOUSERSITE", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("CONDA_NO_PLUGINS", "true")
        .env("CONDA_OFFLINE", "true")
        .env("CONDA_PKGS_DIRS", path);
    cmd
}

fn query<T: serde::de::DeserializeOwned>(cmd: &mut Command, stop: &AtomicBool) -> Check<T> {
    let (status, bytes) = probe::run(cmd, 6, stop).map_err(|_| FAILED)?;
    if status != 0 {
        return Err(FAILED);
    }
    serde_json::from_slice(&bytes).map_err(|_| FAILED)
}

impl Plan {
    fn clean(&self, home: &Path, preview: bool) -> Command {
        let mut cmd = command(&self.tool, home, &self.path);
        cmd.args(["clean", "--tarballs", "--json"]).arg(if preview {
            "--dry-run"
        } else {
            "--yes"
        });
        cmd
    }

    fn measure(&mut self, preview: Preview, stop: &AtomicBool) -> Check<()> {
        let t = preview.tarballs;
        if !preview.success || !t.warnings.is_empty() {
            return Err(FAILED);
        }
        let mut total = 0u64;
        for (dir, entries) in t.pkg_sizes {
            if dir != self.path {
                return Err(INVALID);
            }
            for (name, size) in entries {
                if stop.load(Relaxed) {
                    return Err("已取消");
                }
                // Conda includes *.part downloads in --tarballs: skip the
                // entire operation if a download appears to be in progress.
                if !archive(&name) {
                    return Err("存在未完成下载或异常归档，已跳过");
                }
                let meta = fs::symlink_metadata(dir.join(&name)).map_err(|_| INVALID)?;
                if !meta.is_file()
                    || meta.nlink() != 1
                    || meta.len() != size
                    || meta.uid() != rustix::process::geteuid().as_raw()
                    || meta.dev() != self.directory.0
                {
                    return Err(INVALID);
                }
                total = total.checked_add(size).ok_or(INVALID)?;
                self.bytes = self.bytes.saturating_add(meta.blocks().saturating_mul(512));
                self.files
                    .insert(name, (meta.ino(), size, meta.ctime(), meta.ctime_nsec()));
            }
        }
        if total != t.total_size {
            return Err(INVALID);
        }
        Ok(())
    }

    pub fn execute(&self, home: &Path) -> Check<()> {
        if self.bytes == 0 || inspect(home, &AtomicBool::new(false))?.as_ref() != Some(self) {
            return Err("Conda 归档已变化，请刷新后重试");
        }
        let status = self
            .clean(home, false)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| "无法运行 Conda")?;
        // Some releases report success even when an individual removal failed.
        if !status.success()
            || self
                .files
                .keys()
                .any(|name| self.path.join(name).try_exists().unwrap_or(true))
        {
            return Err("部分归档未能清理，请检查 Conda 是否正在使用");
        }
        Ok(())
    }
}

pub(super) fn inspect(home: &Path, stop: &AtomicBool) -> Check<Option<Plan>> {
    let user = rustix::process::geteuid();
    if !home.is_absolute() || home == Path::new("/") || user.is_root() {
        return Err(INVALID);
    }
    'prefixes: for prefix in [
        "Apps/anaconda3",
        "anaconda3",
        "miniconda3",
        "miniforge3",
        "mambaforge",
    ] {
        let base = home.join(prefix);
        let tool = base.join("bin/conda");
        let path = base.join("pkgs");
        for p in [&tool, &path] {
            match usage::check_local(p) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue 'prefixes,
                Err(_) => return Err(INVALID),
                Ok(()) => {}
            }
        }
        let executable = fs::symlink_metadata(&tool).map_err(|_| INVALID)?;
        let dir = fs::symlink_metadata(&path).map_err(|_| INVALID)?;
        if !executable.is_file()
            || executable.uid() != user.as_raw()
            || !dir.is_dir()
            || dir.uid() != user.as_raw()
            || !cleanup::same_mount(home, &path)
            || !cleanup::same_mount(home, &tool)
        {
            return Err(INVALID);
        }
        // Conda merges list settings from multiple .condarc sources. Verify
        // effective scope separately, even if other caches are currently empty.
        let cfg: Config = query(
            command(&tool, home, &path).args(["config", "--show", "pkgs_dirs", "--json"]),
            stop,
        )?;
        if cfg.pkgs_dirs.as_slice() != std::slice::from_ref(&path) {
            return Err(INVALID);
        }
        let mut plan = Plan {
            path,
            bytes: 0,
            tool,
            directory: (dir.dev(), dir.ino()),
            files: BTreeMap::new(),
        };
        let preview = query(&mut plan.clean(home, true), stop)?;
        plan.measure(preview, stop)?;
        return Ok(Some(plan));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_part_downloads_and_nested_names() {
        assert!(archive("sample-1.0-1.conda"));
        assert!(archive("sample-1.0-1.tar.bz2"));
        for name in [
            "../../other.conda",
            "/tmp/x.tar.bz2",
            "pkg.conda.part",
            "pkg.tar.bz2.part",
            "tree",
        ] {
            assert!(!archive(name));
        }
    }

    #[test]
    fn fails_closed_on_other_targets() {
        let json = br#"{"success":true,"packages":{},"tarballs":{"warnings":[],"pkg_sizes":{},"total_size":0}}"#;
        assert!(serde_json::from_slice::<Preview>(json).is_err());
    }
}
