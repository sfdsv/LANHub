//! Read-only suggestions intentionally have no conversion to a cleanup Target.
use crate::usage;
use std::{
    io,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    time::{Duration, Instant},
};

use std::path::Path;
#[cfg(windows)]
#[path = "windows.rs"]
mod windows;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum Action {
    WebStorage,
    Reveal,
    #[cfg(windows)]
    Cleanmgr,
    #[cfg(any(windows, target_os = "macos"))]
    Storage,
    Info,
}

pub(super) struct Rule {
    pub name: String,
    pub hint: String,
    pub path: PathBuf,
    pub action: Action,
}

#[cfg(unix)]
fn unix_rules(home: &Path) -> Vec<Rule> {
    use Action::*;
    #[cfg(target_os = "linux")]
    let items = [
        (
            "应用崩溃报告",
            "/var/crash",
            "先提交或保留需要排查的报告",
            Reveal,
        ),
        (
            "缩略图",
            ".cache/thumbnails",
            "重建预览会再次占用空间",
            Reveal,
        ),
        (
            "Mesa 着色器",
            ".cache/mesa_shader_cache",
            "下次运行图形应用时可能需要重新编译",
            Reveal,
        ),
        (
            "Mesa 着色器数据库",
            ".cache/mesa_shader_cache_db",
            "关闭图形应用后再检查",
            Reveal,
        ),
        (
            "回收站",
            ".local/share/Trash/files",
            "在文件管理器中还原或清空",
            Info,
        ),
        (
            "Snap 快照",
            "/var/lib/snapd/snapshots",
            "用 snap saved 核对恢复点，保留需要的快照",
            Info,
        ),
        (
            "编译缓存",
            ".cache/ccache",
            "用 ccache -s 查看用量，按需设置上限",
            Reveal,
        ),
    ];
    #[cfg(target_os = "macos")]
    let items = [
        (
            "Xcode 构建数据",
            "Library/Developer/Xcode/DerivedData",
            "关闭项目后按需移除，重新构建需要时间",
            Reveal,
        ),
        (
            "Xcode 归档",
            "Library/Developer/Xcode/Archives",
            "含分发版本和调试符号，请在 Organizer 核对",
            Info,
        ),
        (
            "模拟器",
            "Library/Developer/CoreSimulator",
            "在 Xcode 中管理设备和运行时，保留测试数据",
            Info,
        ),
        (
            "Homebrew 缓存",
            "Library/Caches/Homebrew",
            "先用 brew cleanup --dry-run 预览",
            Reveal,
        ),
        ("应用日志", "Library/Logs", "排查故障时请保留日志", Reveal),
        (
            "安装包缓存",
            "Library/Caches/com.apple.appstore",
            "查看系统储存空间中的应用程序",
            Storage,
        ),
    ];
    items
        .into_iter()
        .map(|(name, path, hint, action)| Rule {
            name: name.into(),
            hint: hint.into(),
            path: home.join(path),
            action,
        })
        .collect()
}

pub(super) fn rules(home: &Path) -> Vec<Rule> {
    use Action::*;
    #[cfg(windows)]
    let mut rules = windows::rules(home);
    #[cfg(unix)]
    let mut rules = unix_rules(home);
    // Inspect only the default profile's disk cache. No history, cookies,
    // passwords, profile preferences or website data are read.
    #[cfg(windows)]
    let profiles = [
        "AppData/Local/Google/Chrome/User Data/Default",
        "AppData/Local/Microsoft/Edge/User Data/Default",
    ];
    #[cfg(target_os = "linux")]
    let profiles = [
        ".cache/google-chrome/Default",
        ".cache/microsoft-edge/Default",
    ];
    #[cfg(target_os = "macos")]
    let profiles = [
        "Library/Caches/Google/Chrome/Default",
        "Library/Caches/Microsoft Edge/Default",
    ];
    for (name, profile) in ["Chrome 磁盘缓存", "Edge 磁盘缓存"]
        .into_iter()
        .zip(profiles)
    {
        rules.push(Rule {
            name: name.into(),
            hint: "默认配置 · 在浏览器中仅选择缓存的图片和文件".into(),
            path: home.join(profile).join("Cache"),
            action: Info,
        });
    }
    rules.extend(
        [
            (
                "Gradle 缓存",
                ".gradle/caches",
                "由 Gradle 自动回收，保留离线构建所需的依赖",
                Info,
            ),
            #[cfg(unix)]
            (
                "uv 缓存",
                ".cache/uv",
                "运行 uv cache prune 前确认无需离线安装",
                Reveal,
            ),
            (
                "Cargo 下载归档",
                ".cargo/registry/cache",
                "保留离线依赖，优先使用 Cargo 的自动回收",
                Reveal,
            ),
            (
                "Cargo 依赖源码",
                ".cargo/registry/src",
                "由 Cargo 管理，手动删除可能影响离线构建",
                Info,
            ),
        ]
        .into_iter()
        .map(|(name, path, hint, action)| Rule {
            name: name.into(),
            hint: hint.into(),
            path: home.join(path),
            action,
        }),
    );
    rules
}

#[derive(Debug)]
pub(super) enum Size {
    Measured(u64),
    Partial(u64),
    Restricted,
    Large,
}
pub(super) struct Review {
    pub rule: Rule,
    pub size: Size,
}

impl Rule {
    pub(super) fn measure(path: &Path, stop: &AtomicBool) -> io::Result<Option<Size>> {
        usage::check_local(path)?;
        let meta = path.symlink_metadata()?;
        if meta.is_file() {
            return Ok((meta.len() > 0).then_some(Size::Measured(meta.len())));
        }
        if !meta.is_dir() {
            return Ok(None);
        }
        // Bound exploratory work on e.g. Windows.old. The full analyzer
        // remains available for an explicit deep scan.
        let start = Instant::now();
        let entries = AtomicUsize::new(0);
        let summary = usage::scan_checked(path, stop, &|_, _, _, _| {
            let n = entries.fetch_add(1, Relaxed);
            if n >= 180_000 || (n.is_multiple_of(256) && start.elapsed() >= Duration::from_secs(2))
            {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(())
        })?;
        let p = summary.progress;
        Ok(if p.errors > 0 || p.skipped > 0 || p.untracked > 0 {
            Some(Size::Partial(p.bytes))
        } else if p.files == 0 || p.bytes == 0 {
            None
        } else {
            Some(Size::Measured(p.bytes))
        })
    }
    pub(super) fn inspect(self, stop: &AtomicBool) -> Option<Review> {
        if stop.load(Relaxed) {
            return None;
        }
        let size = match Self::measure(&self.path, stop) {
            Ok(size) => size?,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => Size::Large,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Size::Restricted,
            Err(_) => return None,
        };
        (!stop.load(Relaxed)).then_some(Review { rule: self, size })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "manual inventory, read only"]
    fn local_review() {
        let start = Instant::now();
        for rule in rules(&super::super::home()) {
            if let Some(v) = rule.inspect(&AtomicBool::new(false)) {
                println!("{} {:?} {:?}", v.rule.name, v.size, start.elapsed());
            }
        }
    }

    #[test]
    fn only_report_existing_local_content() {
        let root = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("lanhub-review-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let check = |name: &str, cancelled: bool| {
            Rule {
                name: "test".into(),
                hint: "".into(),
                path: root.join(name),
                action: Action::Reveal,
            }
            .inspect(&AtomicBool::new(cancelled))
        };
        assert!(check("absent", false).is_none());
        assert!(check("", false).is_none());
        std::fs::write(root.join("test"), b"disk").unwrap();
        assert!(matches!(
            check("test", false).unwrap().size,
            Size::Measured(4)
        ));
        assert!(check("", true).is_none());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("test"), root.join("link")).unwrap();
            assert!(check("link", false).is_none());
        }
        assert_eq!(std::fs::read(root.join("test")).unwrap(), b"disk");
        std::fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn system_memory_files_have_no_actions() {
        let rules = rules(Path::new(r"C:\Users\test"));
        for file in ["pagefile.sys", "hiberfil.sys"] {
            assert_eq!(
                rules
                    .iter()
                    .find(|r| r.path.ends_with(file))
                    .unwrap()
                    .action,
                Action::Info
            );
        }
    }
}
