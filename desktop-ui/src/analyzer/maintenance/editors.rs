//! Cache names are deliberately narrow. An editor's profile, local history,
//! installed extensions and web databases are never cleanup targets.
use super::review::{Action, Review, Rule, Size};
use crate::usage;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    time::{Duration, Instant},
};

#[cfg(windows)]
const ROOTS: (&str, &str, &str) = (
    "AppData/Roaming",
    "AppData/Local/JetBrains",
    "AppData/Local/Microsoft/vscode-cpptools",
);
#[cfg(target_os = "macos")]
const ROOTS: (&str, &str, &str) = (
    "Library/Application Support",
    "Library/Caches/JetBrains",
    "Library/Caches/vscode-cpptools",
);
#[cfg(target_os = "linux")]
const ROOTS: (&str, &str, &str) = (".config", ".cache/JetBrains", ".cache/vscode-cpptools");

fn ide_name(folder: &str) -> Option<String> {
    let (product, version) = folder.split_at(folder.find(|c: char| c.is_ascii_digit())?);
    if !matches!(
        product,
        "CLion"
            | "Rider"
            | "WebStorm"
            | "PhpStorm"
            | "IntelliJIdea"
            | "IdeaIC"
            | "PyCharm"
            | "PyCharmCE"
            | "GoLand"
            | "DataGrip"
            | "RustRover"
            | "RubyMine"
            | "DataSpell"
            | "Aqua"
            | "Writerside"
            | "AppCode"
            | "DataLore"
    ) {
        return None;
    }
    let (year, release) = version.split_once('.')?;
    if year.len() != 4
        || !year.starts_with("20")
        || !year.bytes().all(|b| b.is_ascii_digit())
        || release.len() > 8
        || !release
            .split('.')
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some(format!("{product} {version}"))
}

fn folders(path: &Path, stop: &AtomicBool) -> (Vec<String>, bool) {
    if usage::check_local(path).is_err() {
        return (vec![], false);
    }
    let Ok(entries) = fs::read_dir(path) else {
        return (vec![], false);
    };
    let mut names = Vec::new();
    let mut partial = false;
    for (i, entry) in entries.enumerate() {
        if i == 512 || stop.load(Relaxed) {
            partial = true;
            break;
        }
        let Ok(entry) = entry else {
            partial = true;
            continue;
        };
        if let Ok(name) = entry.file_name().into_string() {
            names.push(name);
        }
    }
    names.sort_unstable();
    (names, partial)
}

// Keep the largest measured leaf as the reveal destination, never the
// surrounding user profile. Aggregate only disjoint, named subtrees.
fn group(
    name: String,
    hint: &str,
    parts: impl IntoIterator<Item = PathBuf>,
    mut partial: bool,
    action: Action,
    stop: &AtomicBool,
) -> Option<Review> {
    let mut total = 0u64;
    let mut largest = 0;
    let mut path = None;
    let mut count = 0;
    let start = Instant::now();
    for part in parts {
        if stop.load(Relaxed) {
            return None;
        }
        if start.elapsed() > Duration::from_secs(3) {
            partial = true;
            break;
        }
        let n = match Rule::measure(&part, stop) {
            Ok(Some(Size::Measured(n))) => n,
            Ok(Some(Size::Partial(n))) => {
                partial = true;
                n
            }
            Ok(None) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            _ => {
                partial = true;
                continue;
            }
        };
        if n > largest {
            path = Some(part);
            largest = n;
        }
        total = total.saturating_add(n);
        count += 1;
    }
    let path = path?;
    let hint = if action == Action::WebStorage {
        let id = path.parent()?.file_name()?.to_str()?;
        format!("{count} 个 CacheStorage · 定位最大分区 #{id}")
    } else {
        hint.to_owned()
    };
    Some(Review {
        rule: Rule {
            name,
            hint,
            path,
            action,
        },
        size: if partial {
            Size::Partial(total)
        } else {
            Size::Measured(total)
        },
    })
}

pub(super) fn inventory(home: &Path, stop: &AtomicBool, mut emit: impl FnMut(Review)) {
    if !home.is_absolute() || home.parent().is_none() || stop.load(Relaxed) {
        return;
    }
    let (profiles, ide, cpp) = ROOTS;
    for (app, folder) in [("VS Code", "Code"), ("VS Code Insiders", "Code - Insiders")] {
        if stop.load(Relaxed) {
            return;
        }
        let base = home.join(profiles).join(folder);
        if usage::check_local(&base).is_err() {
            continue;
        }
        let web = base.join("WebStorage");
        let (names, partial) = folders(&web, stop);
        let parts = names
            .into_iter()
            .filter(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
            .map(|id| web.join(id).join("CacheStorage"));
        if let Some(row) = group(
            format!("{app} · WebStorage"),
            "",
            parts,
            partial,
            Action::WebStorage,
            stop,
        ) {
            emit(row);
        }
        let paths = [
            "Cache",
            "Code Cache",
            "CachedData",
            "GPUCache",
            "DawnGraphiteCache",
            "DawnWebGPUCache",
        ]
        .map(|dir| base.join(dir));
        if let Some(row) = group(
            format!("{app} · 运行缓存"),
            "磁盘、代码和图形缓存 · 定位最大项",
            paths,
            false,
            Action::Reveal,
            stop,
        ) {
            emit(row);
        }
        let packages = Rule {
            name: format!("{app} · 扩展安装包"),
            hint: "下载的 VSIX 包 · 保留已安装扩展".into(),
            path: base.join("CachedExtensionVSIXs"),
            action: Action::Reveal,
        };
        if let Some(row) = packages.inspect(stop) {
            emit(row);
        }
    }
    let rule = Rule {
        name: "VS Code · C/C++".into(),
        hint: "IntelliSense 缓存 · 可在扩展设置中限制缓存大小".into(),
        path: home.join(cpp),
        action: Action::Reveal,
    };
    if let Some(row) = rule.inspect(stop) {
        emit(row);
    }
    let root = home.join(ide);
    let (names, _) = folders(&root, stop);
    for dir in names {
        if stop.load(Relaxed) {
            break;
        }
        let Some(name) = ide_name(&dir) else { continue };
        let base = root.join(&dir);
        if usage::check_local(&base).is_err() {
            continue;
        }
        let paths = ["index", "caches", "global-model-cache", "json-schema-cache"]
            .map(|dir| base.join(dir));
        if let Some(row) = group(
            name,
            "索引与缓存 · 在 IDE 中使缓存失效，保留本地历史",
            paths,
            false,
            Action::Reveal,
            stop,
        ) {
            emit(row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "manual inventory of local editor caches, read only"]
    fn local_editor_inventory() {
        let start = Instant::now();
        inventory(&super::super::home(), &AtomicBool::new(false), |row| {
            println!("{} {:?} {:?}", row.rule.name, row.size, start.elapsed());
        });
    }

    #[test]
    fn split_versions_and_exclude_profiles_backups_and_storage() {
        let home = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("lanhub-editors-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        let (profiles, ide, _) = ROOTS;
        let base = home.join(profiles).join("Code");
        let jb = home.join(ide);
        let write = |p: PathBuf, n| {
            fs::create_dir_all(&p).unwrap();
            fs::write(p.join("data"), vec![7; n]).unwrap();
        };
        for name in [
            "WebStorage/2/CacheStorage",
            "WebStorage/19/CacheStorage",
            "User/workspaceStorage",
            "WebStorage/2/IndexedDB",
            "WebStorage/abc/CacheStorage",
            "Backups",
            "User/History",
        ] {
            write(
                base.join(name),
                if name == "WebStorage/19/CacheStorage" {
                    65536
                } else {
                    8192
                },
            );
        }
        for name in [
            "WebStorm2026.2",
            "WebStorm2026.3",
            "WebStorm2025.1-backup",
            "Toolbox",
            "Unknown2023.1",
        ] {
            write(jb.join(name).join("index"), 8192);
            write(jb.join(name).join("LocalHistory"), 65536);
        }
        #[cfg(unix)]
        {
            fs::create_dir_all(base.join("WebStorage/7")).unwrap();
            std::os::unix::fs::symlink(
                base.join("Backups"),
                base.join("WebStorage/7/CacheStorage"),
            )
            .unwrap();
        }
        let mut rows = Vec::new();
        inventory(&home, &AtomicBool::new(false), |item| rows.push(item));
        assert_eq!(rows.len(), 3);
        let web = &rows[0];
        assert!(web.rule.path.ends_with("19/CacheStorage"));
        assert!(web.rule.hint.starts_with("2 个"));
        assert_eq!(rows[1].rule.name, "WebStorm 2026.2");
        assert_eq!(rows[2].rule.name, "WebStorm 2026.3");
        assert!(
            rows[1..]
                .iter()
                .all(|r| r.rule.path.ends_with("index")
                    && matches!(r.size, Size::Measured(1..=32768)))
        );
        inventory(&home, &AtomicBool::new(true), |_| panic!("cancelled"));
        fs::remove_dir_all(home).unwrap();
    }
}
