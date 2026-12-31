//! Only tool-owned caches. A directory suggested by a config file is not
//! permission to clean it. Resolve and validate the scope again after consent.
#[cfg(target_os = "linux")]
use super::conda;
use super::platform;
use crate::{probe, usage};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};
#[cfg(target_os = "linux")]
use std::{
    os::unix::fs::MetadataExt,
    time::{Duration, SystemTime},
};

type Check<T> = Result<T, &'static str>;
const UNREADABLE: &str = "无法完整读取，请检查权限";
const REDIRECTED: &str = "非默认缓存位置，已跳过";
const CHANGED: &str = "目标或占用已变化，请刷新后重试";
const PKEXEC: &str = "/usr/bin/pkexec";
#[cfg(target_os = "linux")]
const APT: &str = "/var/cache/apt/archives";
pub(super) const DAYS: [u64; 3] = [7, 30, 90];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Journal,
    Apt,
    Http,
    Npm,
    Pip,
    Go,
    Packages,
    #[cfg(target_os = "linux")]
    Conda,
}

use Kind::*;

pub(super) const KINDS: &[Kind] = &[
    #[cfg(target_os = "linux")]
    Journal,
    #[cfg(target_os = "linux")]
    Apt,
    Http,
    Npm,
    Pip,
    Go,
    Packages,
    #[cfg(target_os = "linux")]
    Conda,
];

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            #[cfg(target_os = "linux")]
            Conda => "Conda 下载归档",
            Journal => "系统日志",
            Apt => "APT 安装包",
            Http => ".NET · NuGet 下载缓存",
            Npm => "npm 缓存",
            Pip => "pip 缓存",
            Go => "Go 构建缓存",
            Packages => ".NET · NuGet 全局包",
        }
    }

    pub fn impact(self) -> &'static str {
        match self {
            Journal => "仅清理过期归档，按修改时间估算 · 需授权",
            Apt => "含未完成的下载，保留已安装软件 · 需授权",
            #[cfg(target_os = "linux")]
            Conda => "仅清理压缩包，先停止安装和更新任务",
            Http => "保留已还原的包，下次可能重新下载",
            Npm => "保留项目的 node_modules",
            Pip => "清理 HTTP 和 wheel 缓存，保留已安装的包",
            Go => "下次需要重新构建，保留模块下载缓存",
            Packages => "所有项目可能需要重新还原，离线构建可能失败",
        }
    }

    fn system(self) -> bool {
        [Journal, Apt].contains(&self)
    }

    fn query(self) -> &'static [&'static str] {
        match self {
            Http => &[
                "nuget",
                "locals",
                "http-cache",
                "--list",
                "--force-english-output",
            ],
            Packages => &[
                "nuget",
                "locals",
                "global-packages",
                "--list",
                "--force-english-output",
            ],
            Npm => &["config", "get", "cache"],
            Pip => &["cache", "dir"],
            Go => &["env", "GOCACHE"],
            _ => unreachable!(),
        }
    }

    fn configured_root(self, home: &Path, output: &str) -> Check<PathBuf> {
        let path = match self {
            Http => output.strip_prefix("http-cache: "),
            Packages => output.strip_prefix("global-packages: "),
            _ => Some(output),
        }
        .ok_or(REDIRECTED)?;
        let expected = platform::cache_roots(self)
            .iter()
            .map(|p| home.join(p))
            .find(|p| platform::matches_root(Path::new(path), p))
            .ok_or(REDIRECTED)?;
        Ok(if self == Npm {
            expected.join("_cacache")
        } else {
            expected
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub kind: Kind,
    pub path: PathBuf,
    tool: PathBuf,
    identity: (u64, u64),
    // Journal buckets correspond to DAYS. Other tools have a single scope.
    pub sizes: [u64; 3],
    pub authorized_tool: bool,
    #[cfg(target_os = "linux")]
    conda: Option<std::sync::Arc<conda::Plan>>,
}

fn local_dir(path: &Path) -> Check<Option<fs::Metadata>> {
    match usage::check_local(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNREADABLE),
        Ok(()) => (),
    }
    let meta = fs::symlink_metadata(path).map_err(|_| UNREADABLE)?;
    if !meta.is_dir() {
        return Err(REDIRECTED);
    }
    Ok(Some(meta))
}

fn query(cmd: &mut Command, stop: &AtomicBool) -> Check<String> {
    let (code, out) = probe::run(cmd, 6, stop).map_err(|_| "查询超时或启动失败")?;
    let text = std::str::from_utf8(&out).map_err(|_| UNREADABLE)?.trim();
    if code != 0 || text.is_empty() || text.lines().count() != 1 {
        return Err("工具未能返回缓存位置");
    }
    Ok(text.to_owned())
}

// Start outside any project and never pass the tray connection or an
// inherited loader, interpreter or npm script override to a cache tool.
fn user_command(kind: Kind, tool: &Path, home: &Path) -> Command {
    let mut cmd = platform::command(kind, tool, home);
    cmd.env("LC_ALL", "C.UTF-8")
        .env("DOTNET_NOLOGO", "1")
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_GENERATE_ASPNET_CERTIFICATE", "false")
        .env("DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE", "true")
        .env("npm_config_update_notifier", "false")
        .env("npm_config_logs_max", "0")
        .env("GOTOOLCHAIN", "local");
    for key in [
        "NUGET_PACKAGES",
        "NUGET_HTTP_CACHE_PATH",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "PIP_CACHE_DIR",
        "GOCACHE",
        "npm_config_cache",
        "NPM_CONFIG_CACHE",
    ] {
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd
}

#[cfg(target_os = "linux")]
fn journal_path() -> Check<PathBuf> {
    let id = fs::read_to_string("/etc/machine-id").map_err(|_| UNREADABLE)?;
    let id = id.trim();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UNREADABLE);
    }
    Ok(Path::new("/var/log/journal").join(id))
}

#[cfg(target_os = "linux")]
fn system_sizes(kind: Kind, path: &Path, now: SystemTime, stop: &AtomicBool) -> Check<[u64; 3]> {
    let mut sizes = [0u64; 3];
    for entry in fs::read_dir(path).map_err(|_| UNREADABLE)? {
        if stop.load(Relaxed) {
            return Err("已取消");
        }
        let entry = entry.map_err(|_| UNREADABLE)?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if kind == Apt && (name == "lock" || name == "partial") {
            continue;
        }
        if kind == Journal
            && !(name.ends_with(".journal~") || name.contains('@') && name.ends_with(".journal"))
        {
            continue;
        }
        let meta = entry.metadata().map_err(|_| UNREADABLE)?;
        if !meta.is_file() || (kind == Apt && !name.ends_with(".deb")) {
            return Err(REDIRECTED);
        }
        let bytes = meta.blocks().saturating_mul(512);
        let age = now
            .duration_since(meta.modified().map_err(|_| UNREADABLE)?)
            .unwrap_or_default();
        for (sum, days) in sizes.iter_mut().zip(DAYS) {
            if kind == Apt || age > Duration::from_secs(days * 86400) {
                *sum = sum.saturating_add(bytes);
            }
        }
    }
    Ok(sizes)
}

fn cache_bytes(kind: Kind, home: &Path, path: &Path, stop: &AtomicBool) -> Check<u64> {
    if !platform::same_volume(home, path) {
        return Err(REDIRECTED);
    }
    // pip leaves wheel metadata and Go leaves bookkeeping files behind.
    // Count only their payloads without walking the tree a second time.
    let payload = AtomicU64::new(0);
    let summary = if matches!(kind, Pip | Go) {
        usage::scan_checked(path, stop, &|parent, name, dir, bytes| {
            if !dir && let Ok(rel) = parent.strip_prefix(path) {
                let first = rel.iter().next().and_then(|s| s.to_str());
                let name = name.to_str().unwrap_or("");
                let matches = match (kind, first) {
                    (Pip, Some("http" | "http-v2")) => true,
                    (Pip, Some("wheels")) => name.contains('-') && name.ends_with(".whl"),
                    (Go, Some(bucket)) => {
                        bucket.len() == 2
                            && bucket
                                .bytes()
                                .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
                    }
                    (Go, None) => name == "log.txt",
                    _ => false,
                };
                if matches {
                    payload.fetch_add(bytes, Relaxed);
                }
            }
            Ok(())
        })
    } else {
        usage::scan(path, stop, |_| {})
    }
    .map_err(|_| UNREADABLE)?;
    let p = summary.progress;
    if p.skipped != 0 || p.errors != 0 || p.untracked != 0 {
        return Err("含链接、挂载点或不可读项，已跳过");
    }
    if p.files == 0 {
        return Ok(0);
    }
    if matches!(kind, Pip | Go) {
        return Ok(payload.load(Relaxed));
    }
    Ok(p.bytes)
}

pub(super) fn inventory(home: &Path, stop: &AtomicBool, emit: impl Fn(Kind, Check<Target>) + Sync) {
    // Keep both NuGet probes in one lane. On Windows a cold process launch
    // can take seconds, so overlap it with the other independent tools.
    let probe = |nuget_only: Option<bool>| {
        for &kind in KINDS {
            if stop.load(Relaxed) {
                break;
            }
            if nuget_only.is_some_and(|v| v != matches!(kind, Http | Packages)) {
                continue;
            }
            if let Some(row) = inspect(kind, home, stop).transpose() {
                emit(kind, row);
            }
        }
    };
    #[cfg(windows)]
    std::thread::scope(|s| {
        let second = std::thread::Builder::new()
            .spawn_scoped(s, || probe(Some(true)))
            .is_ok();
        probe(second.then_some(false));
    });
    #[cfg(not(windows))]
    probe(None);
}

pub(super) fn inspect(kind: Kind, home: &Path, stop: &AtomicBool) -> Check<Option<Target>> {
    if !home.is_absolute() || home.parent().is_none() || !platform::regular_user() {
        return Err("请使用普通用户运行");
    }
    #[cfg(target_os = "linux")]
    if kind == Conda {
        return Ok(conda::inspect(home, stop)?.map(|plan| Target {
            kind,
            path: plan.path.clone(),
            tool: plan.tool.clone(),
            identity: (0, 0),
            sizes: [plan.bytes; 3],
            authorized_tool: true,
            conda: Some(std::sync::Arc::new(plan)),
        }));
    }
    let Some(tool) = platform::tool(kind, home) else {
        return Ok(None);
    };
    let path = match kind {
        #[cfg(target_os = "linux")]
        Journal => journal_path()?,
        #[cfg(target_os = "linux")]
        Apt => {
            let result = query(
                Command::new("/usr/bin/apt-config")
                    .env_clear()
                    .current_dir("/")
                    .args(["shell", "DIR", "Dir::Cache::archives/d"]),
                stop,
            )?;
            if result != "DIR='/var/cache/apt/archives/'" {
                return Err(REDIRECTED);
            }
            PathBuf::from(APT)
        }
        _ => {
            if kind == Packages
                && let Some(configured) = env::var_os("NUGET_PACKAGES")
                && !configured.is_empty()
                && !platform::matches_root(Path::new(&configured), &home.join(".nuget/packages"))
            {
                return Err(REDIRECTED);
            }
            let mut found = false;
            for root in platform::cache_roots(kind) {
                if local_dir(&home.join(root))?.is_some() {
                    found = true;
                    break;
                }
            }
            if !found {
                return Ok(None);
            }
            let result = query(user_command(kind, &tool, home).args(kind.query()), stop)?;
            kind.configured_root(home, &result)?
        }
    };
    let Some(meta) = local_dir(&path)? else {
        return Ok(None);
    };
    let identity = platform::identity(&path, &meta, kind.system()).ok_or(REDIRECTED)?;
    let sizes = match kind {
        #[cfg(target_os = "linux")]
        Journal | Apt => system_sizes(kind, &path, SystemTime::now(), stop)?,
        _ => [cache_bytes(kind, home, &path, stop)?; 3],
    };
    Ok(Some(Target {
        kind,
        path,
        tool,
        identity,
        #[cfg(target_os = "linux")]
        conda: None,
        sizes,
        authorized_tool: !kind.system() || Path::new(PKEXEC).is_file(),
    }))
}

pub(super) enum Outcome {
    NotRun(&'static str),
    Ran(Check<()>),
}

impl Target {
    pub fn args(&self, period: usize) -> Vec<String> {
        match self.kind {
            Journal => vec![
                format!("--directory={}", self.path.display()),
                format!("--vacuum-time={}d", DAYS[period]),
            ],
            Apt => vec!["clean".into()],
            #[cfg(target_os = "linux")]
            Conda => vec![
                "clean".into(),
                "--tarballs".into(),
                "--json".into(),
                "--yes".into(),
            ],
            Http => vec!["nuget", "locals", "http-cache", "--clear"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            Packages => vec!["nuget", "locals", "global-packages", "--clear"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            Npm => vec!["cache".into(), "clean".into(), "--force".into()],
            Pip => vec!["cache".into(), "purge".into()],
            Go => vec!["clean".into(), "-cache".into()],
        }
    }

    pub fn description(&self, period: usize) -> String {
        let mut args = self.args(period);
        if self.kind == Journal {
            args[0] = "--directory=<本机日志目录>".into();
        }
        if cfg!(windows) && self.kind == Npm {
            return format!("npm {}", args.join(" "));
        }
        format!("{} {}", self.tool.display(), args.join(" "))
    }

    fn command(&self, home: &Path, period: usize) -> Command {
        let mut cmd = if self.kind.system() {
            let mut cmd = Command::new(PKEXEC);
            cmd.current_dir("/")
                .env_remove("LANHUB_TOKEN")
                .env_remove("LANHUB_PORT")
                .arg("--disable-internal-agent")
                .arg(&self.tool);
            cmd
        } else {
            let mut cmd = user_command(self.kind, &self.tool, home);
            // Bind the mutation to the cache reported in the confirmation.
            match self.kind {
                Http => cmd.env("NUGET_HTTP_CACHE_PATH", &self.path),
                Packages => cmd.env("NUGET_PACKAGES", &self.path),
                Npm => cmd.env("npm_config_cache", self.path.parent().unwrap()),
                Pip => cmd.env("PIP_CACHE_DIR", &self.path),
                // Persistent GOFLAGS must not extend -cache to -modcache.
                Go => cmd.env("GOENV", "off").env("GOCACHE", &self.path),
                _ => unreachable!(),
            };
            cmd
        };
        cmd.args(self.args(period));
        cmd
    }

    fn prepare(&self, home: &Path, period: usize) -> Check<Command> {
        let current = inspect(self.kind, home, &AtomicBool::new(false))?;
        if current.as_ref() != Some(self) || !self.authorized_tool || self.sizes[period] == 0 {
            return Err(CHANGED);
        }
        Ok(self.command(home, period))
    }

    pub fn execute(&self, home: &Path, period: usize) -> Outcome {
        use Outcome::*;
        #[cfg(target_os = "linux")]
        if let Some(plan) = &self.conda {
            return Ran(plan.execute(home));
        }
        let mut cmd = match self.prepare(home, period) {
            Ok(cmd) => cmd,
            Err(reason) => return NotRun(reason),
        };
        let Ok(mut child) = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return NotRun("启动清理工具失败");
        };
        match child.wait().ok().and_then(|s| s.code()) {
            Some(0) => Ran(Ok(())),
            Some(126) if self.kind.system() => NotRun("已取消系统授权"),
            Some(127) if self.kind.system() => NotRun("未获得管理员授权"),
            _ => Ran(Err("工具未完成清理，请检查文件是否正在使用")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "manual inventory of installed tools, read only"]
    fn local_inventory() {
        let home = super::super::home();
        let start = std::time::Instant::now();
        inventory(&home, &AtomicBool::new(false), |kind, result| {
            println!(
                "{kind:?} {:?} {:?}",
                result.map(|x| x.sizes),
                start.elapsed()
            );
        });
    }

    #[test]
    fn cache_discovery_rejects_redirection_and_multiline_output() {
        let home = Path::new("/home/example");
        assert_eq!(
            Packages.configured_root(home, "global-packages: /home/example/.nuget/packages/"),
            Ok(home.join(".nuget/packages"))
        );
        assert_eq!(
            Npm.configured_root(
                home,
                home.join(platform::cache_roots(Npm)[0]).to_str().unwrap()
            ),
            Ok(home.join(platform::cache_roots(Npm)[0]).join("_cacache"))
        );
        for kind in [Http, Packages, Pip, Go, Npm] {
            for value in [
                "/",
                "/home/example",
                "/home/example/Workspace",
                "/tmp/../home/example",
                "/home/example/.npm\n/tmp",
            ] {
                assert!(kind.configured_root(home, value).is_err());
            }
        }
    }

    #[test]
    fn only_fixed_system_commands_elevate_and_nuget_scopes_are_separate() {
        let home = Path::new("/home/user");
        for &kind in KINDS {
            #[cfg(target_os = "linux")]
            if kind == Conda {
                continue;
            }
            let path = if kind.system() {
                PathBuf::from("/var/log/journal/abcd")
            } else {
                home.join(platform::cache_roots(kind)[0])
            };
            let target = Target {
                kind,
                path,
                tool: PathBuf::from("/usr/bin/tool"),
                sizes: [12; 3],
                identity: (1, 2),
                authorized_tool: true,
                #[cfg(target_os = "linux")]
                conda: None,
            };
            let cmd = target.command(home, 1);
            let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
            assert_eq!(cmd.get_program() == PKEXEC, matches!(kind, Journal | Apt));
            match kind {
                Journal => {
                    assert_eq!(args.last(), Some(&"--vacuum-time=30d"));
                    assert!(!args.contains(&"--rotate"));
                }
                Apt => assert_eq!(args.last(), Some(&"clean")),
                Http => assert_eq!(args, ["nuget", "locals", "http-cache", "--clear"]),
                Packages => assert_eq!(args, ["nuget", "locals", "global-packages", "--clear"]),
                Npm => assert!(args.ends_with(&["cache", "clean", "--force"])),
                #[cfg(target_os = "linux")]
                Conda => unreachable!(),
                Pip => assert_eq!(args, ["cache", "purge"]),
                Go => {
                    assert_eq!(args, ["clean", "-cache"]);
                    assert!(
                        cmd.get_envs()
                            .any(|(key, value)| key == "GOENV" && value == Some("off".as_ref()))
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn cache_estimates_skip_metadata_and_reject_links() {
        #[cfg(target_os = "macos")]
        use std::os::unix::fs::MetadataExt;
        let mut id = [0; 8];
        getrandom::getrandom(&mut id).unwrap();
        let home = env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("lanhub-tools-{:x}", u64::from_le_bytes(id)));
        let stop = AtomicBool::new(false);
        for (kind, root, keep, payload) in [
            (Pip, "wheels", "origin.json", "sample-1.whl"),
            (Go, "af", "trim.txt", "object"),
        ] {
            let path = home.join(platform::cache_roots(kind)[0]);
            fs::create_dir_all(path.join(root)).unwrap();
            let metadata = if kind == Pip {
                path.join(root).join(keep)
            } else {
                path.join(keep)
            };
            fs::write(metadata, [2; 8192]).unwrap();
            assert_eq!(cache_bytes(kind, &home, &path, &stop), Ok(0));
            let item = path.join(root).join(payload);
            fs::write(&item, [3; 4096]).unwrap();
            let expected = item.metadata().unwrap().blocks() * 512;
            assert_eq!(cache_bytes(kind, &home, &path, &stop), Ok(expected));
            std::os::unix::fs::symlink(&item, path.join("link")).unwrap();
            assert!(cache_bytes(kind, &home, &path, &stop).is_err());
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn estimate_excludes_active_and_recent_journals() {
        let mut id = [0; 8];
        getrandom::getrandom(&mut id).unwrap();
        let root = env::temp_dir().join(format!("lanhub-logs-{:x}", u64::from_le_bytes(id)));
        fs::create_dir(&root).unwrap();
        let now = SystemTime::now();
        let mut block = 0;
        for (name, age) in [
            ("system.journal", 120),
            ("system@a.journal", 95),
            ("user@b.journal", 15),
            ("system@c.journal", 1),
            ("notes", 92),
        ] {
            let file = root.join(name);
            fs::write(&file, [1; 1024]).unwrap();
            let f = fs::File::open(file).unwrap();
            f.set_modified(now - Duration::from_secs(age * 86400))
                .unwrap();
            block = f.metadata().unwrap().blocks() * 512;
        }
        assert_eq!(
            system_sizes(Journal, &root, now, &AtomicBool::new(false)),
            Ok([2 * block, block, block])
        );
        assert!(system_sizes(Apt, &root, now, &AtomicBool::new(false)).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
