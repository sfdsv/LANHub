//! Per-user shortcuts. A saved destination grants no rights by itself: the
//! worker also rechecks the device ID and send/menu permissions at dispatch.
use crate::{config, records};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

const MANIFEST: &str = ".lanhub-integration.json";
#[cfg(unix)]
const SECTION: &str = "nautilus";
#[cfg(windows)]
const SECTION: &str = "sendto";

fn location(variable: &str, suffix: &str) -> Result<PathBuf> {
    if let Some(value) = env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(value);
    }
    Ok(config::home()?.join(suffix))
}

fn plain_file(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| records::plain(&meta) && meta.is_file())
}

fn ensure_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let meta = path.symlink_metadata()?;
    ensure!(records::plain(&meta) && meta.is_dir(), "快捷方式目录无效");
    Ok(())
}

fn key(name: &str) -> String {
    if cfg!(windows) {
        name.to_lowercase()
    } else {
        name.to_owned()
    }
}

fn safe_name(input: &str, id: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|ch| {
            if matches!(ch, '/' | '\\') || (cfg!(windows) && "<>:\"|?*".contains(ch)) {
                '_'
            } else if ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let text = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.trim_matches(['.', ' ']);
    let text = if text.is_empty() { id } else { text };
    if cfg!(windows) {
        format!("LANHub - {text}")
    } else {
        text.to_owned()
    }
}

/// Reserve a deterministic name without splitting UTF-8 or reusing an unrelated file.
fn unique_name(used: &mut HashSet<String>, base: &str, id: &str) -> String {
    let (limit, ext) = if cfg!(windows) {
        (120, ".lnk")
    } else {
        (180, "")
    };
    for n in 0u64.. {
        let suffix = match n {
            0 => String::new(),
            1 => format!(" ({})", &id[..8]),
            2 => format!(" ({id})"),
            _ => format!(" ({}-{})", &id[..8], n - 1),
        };
        let stem = base[..base.floor_char_boundary(limit - suffix.len().min(limit))]
            .trim_end_matches(['.', ' ']);
        let name = format!("{stem}{suffix}{ext}");
        if used.insert(key(&name)) {
            return name;
        }
    }
    unreachable!()
}

fn digest(path: &Path) -> Result<String> {
    let meta = path.symlink_metadata()?;
    ensure!(
        records::plain(&meta) && meta.is_file() && meta.len() <= 1024 * 1024,
        "快捷方式文件无效"
    );
    Ok(format!("{:x}", Sha256::digest(fs::read(path)?)))
}

/// Keep the old mapping format. Linux stores a device ID, Windows stores a
/// lowercase shortcut name and SHA-256 digest. Changed files become user-owned.
fn owned(path: &Path, manifest: &Value, name: &str) -> bool {
    let Some(saved) = manifest[SECTION][name].as_str() else {
        return false;
    };
    let Ok(hash) = digest(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        name.ends_with(".lnk") && saved == hash
    }
    #[cfg(unix)]
    {
        if let Some(expected) = manifest["nautilus_hash"][name].as_str() {
            return expected == hash;
        }
        records::identifier(saved)
            && fs::read_to_string(path).is_ok_and(|script| {
                script.starts_with("#!/bin/sh\n# LANHub managed script\n")
                    && script.ends_with(&format!(" send-id {saved} \"$@\"\n"))
            })
    }
}

struct Item {
    #[cfg(windows)]
    old_hash: Option<String>,
    path: PathBuf,
    name: String,
    id: String,
}

/// Only entries found in the real directory can be removed. Manifest keys are
/// never interpreted as paths, so even a stale or corrupt mapping stays local.
fn sync(root: &Path, directory: &Path, cfg: &Value) -> Result<()> {
    let manifest_path = root.join(MANIFEST);
    let mut manifest = records::document(&manifest_path, 8 * 1024 * 1024)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({"sendto":{},"nautilus":{}}));
    ensure_directory(directory)?;
    let mut used = HashSet::new();
    let mut previous = HashMap::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let name = key(&entry.file_name().to_string_lossy());
        if owned(&path, &manifest, &name) {
            previous.insert(name, path);
        } else {
            used.insert(name);
        }
    }
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for d in cfg["devices"].as_array().context("缺少设备列表")? {
        let Some(id) = d["id"].as_str().filter(|id| records::identifier(id)) else {
            continue;
        };
        if d["send"] != true || d["menu"] != true || !seen.insert(id) {
            continue;
        }
        let base = safe_name(d["name"].as_str().unwrap_or(id), id);
        let filename = unique_name(&mut used, &base, id);
        let name = key(&filename);
        let path = directory.join(filename);
        if path.symlink_metadata().is_ok() {
            ensure!(
                previous.contains_key(&name) && owned(&path, &manifest, &name),
                "同名快捷方式已变更"
            );
        }
        previous.remove(&name);
        items.push(Item {
            #[cfg(windows)]
            old_hash: manifest[SECTION][&name].as_str().map(str::to_owned),
            path,
            name,
            id: id.into(),
        });
    }
    platform::write_menus(root, &items)?;
    let mut next = json!({});
    #[cfg(unix)]
    let mut hashes = json!({});
    for item in items {
        #[cfg(windows)]
        {
            next[&item.name] = json!(digest(&item.path)?);
        }
        #[cfg(unix)]
        {
            next[&item.name] = json!(item.id);
            hashes[&item.name] = json!(digest(&item.path)?);
        }
    }
    for (name, path) in previous {
        if owned(&path, &manifest, &name) {
            fs::remove_file(path)?;
        }
    }
    manifest[SECTION] = next;
    #[cfg(unix)]
    {
        manifest["nautilus_hash"] = hashes;
    }
    config::put(manifest_path, serde_json::to_vec_pretty(&manifest)?)
}

pub fn menus(cfg: &Value) -> Result<()> {
    let root = env::current_dir()?;
    let directory = platform::menu_dir()?;
    #[cfg(target_os = "linux")]
    if root == location("XDG_CONFIG_HOME", ".config")?.join("lanhub")
        && platform::native_menu_installed()
    {
        return platform::retire_scripts(&root, &directory);
    }
    sync(&root, &directory, cfg)
}

pub fn auto() -> bool {
    platform::startup().is_ok_and(|p| plain_file(&p) && p.metadata().is_ok_and(|m| m.len() > 0))
}

pub fn set_auto(enabled: bool) -> Result<()> {
    platform::set_auto(&env::current_dir()?, enabled)
}

pub fn launcher() -> Result<()> {
    platform::launcher(&env::current_dir()?)
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    const APP_ID: &str = "io.github.sfdsv.lanhub";

    pub(super) fn menu_dir() -> Result<PathBuf> {
        Ok(location("XDG_DATA_HOME", ".local/share")?.join("nautilus/scripts/LANHub 发送到"))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn native_menu_installed() -> bool {
        let arch = env::consts::ARCH;
        let module = "nautilus/extensions-4/liblanhub-nautilus.so";
        [
            format!("/usr/lib/{arch}-linux-gnu"),
            "/usr/lib".into(),
            "/usr/lib64".into(),
        ]
        .iter()
        .map(|base| Path::new(base).join(module))
        .any(|path| plain_file(&path) && path.metadata().is_ok_and(|m| m.len() > 0))
    }

    // The extension reads devices.json directly. Only retire unmodified
    // shortcuts from our manifest, never scripts supplied by the user.
    #[cfg(target_os = "linux")]
    pub(super) fn retire_scripts(root: &Path, directory: &Path) -> Result<()> {
        if !directory
            .ancestors()
            .take(3)
            .all(|p| p.symlink_metadata().is_ok_and(|m| m.is_dir()))
        {
            return Ok(());
        }
        let path = root.join(MANIFEST);
        let Ok(mut manifest) = records::document(&path, 8 * 1024 * 1024) else {
            return Ok(());
        };
        let mut changed = false;
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if manifest["nautilus_hash"][&name].is_string()
                && owned(&entry.path(), &manifest, &name)
            {
                fs::remove_file(entry.path())?;
                for section in [SECTION, "nautilus_hash"] {
                    if let Some(map) = manifest[section].as_object_mut() {
                        map.remove(&name);
                    }
                }
                changed = true;
            }
        }
        if changed {
            config::put(path, serde_json::to_vec_pretty(&manifest)?)?;
            match fs::remove_dir(directory) {
                Err(e) if e.kind() != std::io::ErrorKind::DirectoryNotEmpty => return Err(e.into()),
                _ => (),
            }
        }
        Ok(())
    }

    pub(super) fn startup() -> Result<PathBuf> {
        Ok(location("XDG_CONFIG_HOME", ".config")?.join("autostart/lanhub.desktop"))
    }

    fn command(root: &Path) -> Result<String> {
        let executable = root.join("lanhub-tray");
        let text = executable.to_str().context("安装路径不是 UTF-8")?;
        ensure!(!text.chars().any(char::is_control), "安装路径无效");
        Ok(text.to_owned())
    }

    /// The selected names stay separate arguments. In the legacy environment
    /// fallback, split only on line breaks and disable shell filename expansion.
    pub(super) fn write_menus(root: &Path, items: &[Item]) -> Result<()> {
        let exe = command(root)?.replace('\'', "'\\''");
        for item in items {
            let script = format!(
                r#"#!/bin/sh
# LANHub managed script
if [ "$#" -eq 0 ] && [ -n "${{NAUTILUS_SCRIPT_SELECTED_FILE_PATHS:-}}" ]; then
    set -f
    IFS='
'
    set -- $NAUTILUS_SCRIPT_SELECTED_FILE_PATHS
fi
exec '{exe}' send-id {} "$@"
"#,
                item.id
            );
            config::put(&item.path, script)?;
            fs::set_permissions(&item.path, fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    /// Desktop entries have separate GKeyFile and command-line escaping stages.
    fn quote(value: &str) -> String {
        let mut output = String::new();
        for ch in value.chars() {
            if matches!(ch, '"' | '$' | '\\' | '`') {
                output.push('\\');
            }
            if ch == '%' {
                output.push('%');
            }
            output.push(ch);
        }
        format!("\"{}\"", output.replace('\\', "\\\\"))
    }

    fn old_exec(root: &Path, startup: bool) -> String {
        format!(
            "Exec={} {} {}",
            quote(&root.join("venv/bin/python").to_string_lossy()),
            quote(&root.join("lanhub.py").to_string_lossy()),
            quote(if startup { "tray" } else { "settings" })
        )
    }

    pub(super) fn desktop(root: &Path, path: &Path, startup: bool, enabled: bool) -> Result<()> {
        let tray = command(root)?;
        let arg = if startup { "" } else { " settings" };
        let exec = format!("Exec={}{}", quote(&tray), arg);
        if path.symlink_metadata().is_ok() {
            ensure!(plain_file(path), "桌面入口不是普通文件");
            let previous = fs::read_to_string(path)?;
            let old = old_exec(root, startup);
            ensure!(
                previous.lines().any(|s| s == "Name=LANHub")
                    && previous.lines().any(|s| s == exec || s == old),
                "同名桌面入口已由用户更改"
            );
            if !enabled {
                fs::remove_file(path)?;
                return Ok(());
            }
        }
        if !enabled {
            return Ok(());
        }
        ensure_directory(path.parent().context("缺少桌面入口目录")?)?;
        let extra = if startup {
            "Comment=LANHub clipboard tray\nStartupNotify=false\nX-GNOME-Autostart-enabled=true\n"
                .into()
        } else {
            format!("StartupWMClass={APP_ID}\nCategories=Network;\n")
        };
        config::put(
            path,
            format!(
                "[Desktop Entry]\nType=Application\nName=LANHub\nIcon={APP_ID}\n{extra}{exec}\nTerminal=false\n"
            ),
        )
    }

    pub(super) fn set_auto(root: &Path, enabled: bool) -> Result<()> {
        desktop(root, &startup()?, true, enabled)
    }

    pub(super) fn launcher(root: &Path) -> Result<()> {
        let data = location("XDG_DATA_HOME", ".local/share")?;
        let icons = data.join("icons/hicolor/256x256/apps");
        ensure_directory(&icons)?;
        let path = icons.join(format!("{APP_ID}.png"));
        ensure!(
            path.symlink_metadata().is_err() || plain_file(&path),
            "图标路径无效"
        );
        config::put(path, fs::read(root.join("desktop/lanhub.png"))?)?;
        desktop(
            root,
            &data.join(format!("applications/{APP_ID}.desktop")),
            false,
            true,
        )?;
        let legacy = data.join("applications/lanhub.desktop");
        let expected = format!(
            "[Desktop Entry]\nType=Application\nName=LANHub\nIcon=network-workgroup\nCategories=Network;\n{}\nTerminal=false\n",
            old_exec(root, false)
        );
        if plain_file(&legacy) && fs::read_to_string(&legacy).is_ok_and(|v| v == expected) {
            fs::remove_file(legacy)?;
        }
        Ok(())
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::{
        io::Write,
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    fn windows_dir() -> Result<PathBuf> {
        Ok(location("APPDATA", r"AppData\Roaming")?.join(r"Microsoft\Windows"))
    }
    pub(super) fn menu_dir() -> Result<PathBuf> {
        Ok(windows_dir()?.join("SendTo"))
    }
    fn programs() -> Result<PathBuf> {
        Ok(windows_dir()?.join(r"Start Menu\Programs"))
    }
    pub(super) fn startup() -> Result<PathBuf> {
        Ok(programs()?.join(r"Startup\LANHub.lnk"))
    }

    // This script is constant. Paths and arguments arrive only via a UTF-8 JSON
    // stdin stream, not through shell interpolation or command-line arguments.
    const SHORTCUTS: &str = r#"
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$reader = [IO.StreamReader]::new([Console]::OpenStandardInput(), [Text.Encoding]::UTF8)
$data = ConvertFrom-Json -InputObject ($reader.ReadToEnd())
$shell = New-Object -ComObject WScript.Shell
foreach ($item in $data.links) {
    $path = $item.path
    $exists = [IO.File]::Exists($path)
    if ($exists) {
        if ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint) { throw 'Invalid link' }
        if ($item.menu) {
            $sha = [Security.Cryptography.SHA256]::Create()
            try {
                $actual = [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($path))).Replace('-', '')
            } finally { $sha.Dispose() }
            if (!$item.digest -or $actual -ne $item.digest) { throw 'Shortcut changed' }
        } else {
            $old = $shell.CreateShortcut($path)
            $current = $old.TargetPath -eq $data.target -and $old.Arguments -eq $item.args
            $legacy = $old.TargetPath -eq $data.legacy -and $old.Arguments -in $item.oldArgs
            if (!$current -and !$legacy) { throw 'Unmanaged shortcut' }
        }
    }
    if ($item.remove) {
        if ($exists) { [IO.File]::Delete($path) }
        continue
    }
    $link = $shell.CreateShortcut($path)
    $link.TargetPath = $data.target
    $link.Arguments = $item.args
    $link.WorkingDirectory = $data.root
    $link.Description = $item.description
    $link.IconLocation = $data.icon
    $link.Save()
}
"#;

    fn shortcuts(root: &Path, links: Vec<Value>) -> Result<()> {
        if links.is_empty() {
            return Ok(());
        }
        let icon = [
            root.join("lanhub.ico"),
            root.join(r"ui\lanhub.exe"),
            root.join("lanhub-tray.exe"),
        ]
        .into_iter()
        .find(|p| plain_file(p))
        .context("缺少 LANHub 图标")?;
        let bytes = serde_json::to_vec(&json!({
            "root":root,"target":root.join("lanhub-tray.exe"),
            "legacy":root.join(r"venv\Scripts\pythonw.exe"),
            "icon":format!("{},0",icon.display()),"links":links
        }))?;
        let script = STANDARD.encode(
            SHORTCUTS
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let exe = PathBuf::from(env::var_os("SystemRoot").context("缺少 Windows 系统目录")?)
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let mut child = Command::new(exe)
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &script,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .creation_flags(0x08000000)
            .spawn()
            .context("无法启动 Windows 快捷方式助手")?;
        let mut input = child.stdin.take().context("无法写入快捷方式数据")?;
        let writer = thread::spawn(move || input.write_all(&bytes));
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                ensure!(
                    status.success(),
                    "Windows 快捷方式更新失败，请检查是否有同名文件或文件已被修改"
                );
                writer
                    .join()
                    .map_err(|_| anyhow::anyhow!("无法写入快捷方式数据"))??;
                return Ok(());
            }
            if start.elapsed() > Duration::from_secs(60) {
                let _ = child.kill();
                let _ = child.wait();
                anyhow::bail!("Windows 快捷方式更新超时");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub(super) fn write_menus(root: &Path, items: &[Item]) -> Result<()> {
        let mut links = Vec::with_capacity(items.len());
        for item in items {
            links.push(json!({"path":item.path,"menu":true,"digest":item.old_hash,
                "args":format!("send-id {}",item.id),
                "description":item.path.file_stem().unwrap_or_default().to_string_lossy()}));
        }
        shortcuts(root, links)
    }

    fn entry(root: &Path, path: PathBuf, login: bool, enabled: bool) -> Result<()> {
        if path.symlink_metadata().is_ok() {
            ensure!(plain_file(&path), "同名快捷方式无效");
        } else if !enabled {
            return Ok(());
        }
        ensure_directory(path.parent().context("缺少快捷方式目录")?)?;
        let mode = if login { "tray" } else { "settings" };
        let legacy = root.join("lanhub.py");
        shortcuts(
            root,
            vec![
                json!({"path":path,"remove":!enabled,"args":if login{""}else{"settings"},
            "oldArgs":[format!("{} {mode}",legacy.display()),format!("\"{}\" {mode}",legacy.display())],
            "description":if login{"LANHub tray autostart"}else{"LANHub"}}),
            ],
        )
    }
    pub(super) fn set_auto(root: &Path, enabled: bool) -> Result<()> {
        entry(root, startup()?, true, enabled)
    }
    pub(super) fn launcher(root: &Path) -> Result<()> {
        entry(root, programs()?.join("LANHub.lnk"), false, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::{os::unix::fs::PermissionsExt, process::Command};

    #[cfg(unix)]
    struct Sandbox(PathBuf);
    #[cfg(unix)]
    impl Sandbox {
        fn new() -> Result<Self> {
            let root = env::temp_dir().join(format!(
                "lanhub 目录 [1] & $ ' 50% {}",
                config::random_id()?
            ));
            fs::create_dir(&root)?;
            Ok(Self(root))
        }
    }
    #[cfg(unix)]
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn name_collision_and_long_utf8() {
        let mut used = HashSet::new();
        let base = safe_name(&"目录/".repeat(100), "");
        for i in 0..6 {
            let n = unique_name(&mut used, &base, &format!("{i:032x}"));
            assert!(n.len() <= 180 && !n.contains('/') && !n.contains('\\'));
        }
        assert_eq!(used.len(), 6);
    }

    #[cfg(unix)]
    #[test]
    fn nautilus_migrates_and_forwards_separate_paths() -> Result<()> {
        let fixture = Sandbox::new()?;
        let root = &fixture.0;
        let menu = root.join("LANHub 发送到");
        fs::create_dir(&menu)?;
        let tray = root.join("lanhub-tray");
        fs::write(&tray, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n")?;
        fs::set_permissions(&tray, fs::Permissions::from_mode(0o755))?;
        let id = "1".repeat(32);
        let script = menu.join("目标");
        fs::write(
            &script,
            format!("#!/bin/sh\n# LANHub managed script\nexec legacy send-id {id} \"$@\"\n"),
        )?;
        config::put(
            root.join(MANIFEST),
            serde_json::to_vec(&json!({"nautilus":{"目标":id},"sendto":{}}))?,
        )?;
        let cfg = json!({"devices":[
            {"id":id,"name":"目标","send":true,"menu":true},
            {"id":"2".repeat(32),"name":"目标","send":true,"menu":true},
            {"id":"3".repeat(32),"name":"隐藏","send":true,"menu":false},
            {"id":"4".repeat(32),"name":"禁用","send":false,"menu":true},
            {"id":"0; echo command","name":"无效","send":true,"menu":true}
        ]});
        sync(root, &menu, &cfg)?;
        sync(root, &menu, &cfg)?;
        assert_eq!(fs::read_dir(&menu)?.count(), 2);
        let paths = ["/home/测试 $ & ' 文件", "/tmp/*.txt", "/home/路径 abc"];
        let selected = format!("{}\n", paths.join("\n"));
        for out in [
            Command::new(&script).args(paths).output()?,
            Command::new(&script)
                .env("NAUTILUS_SCRIPT_SELECTED_FILE_PATHS", &selected)
                .output()?,
        ] {
            assert!(out.status.success());
            assert_eq!(out.stdout, format!("send-id\n{id}\n{selected}").as_bytes());
        }
        fs::write(&script, "unrelated application")?;
        sync(root, &menu, &cfg)?;
        assert_eq!(fs::read_dir(&menu)?.count(), 3);
        sync(root, &menu, &json!({"devices":[]}))?;
        assert_eq!(fs::read_dir(&menu)?.count(), 1);
        assert_eq!(fs::read_to_string(script)?, "unrelated application");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_menu_retires_only_unchanged_scripts_and_fallback_can_return() -> Result<()> {
        let fixture = Sandbox::new()?;
        let root = &fixture.0;
        let menu = root.join("nautilus/scripts/LANHub 发送到");
        let cfg = json!({"devices":[
            {"id":"1".repeat(32),"name":"one","send":true,"menu":true},
            {"id":"2".repeat(32),"name":"two","send":true,"menu":true}
        ]});
        platform::retire_scripts(root, &menu)?;
        assert!(!menu.exists());
        sync(root, &menu, &cfg)?;
        platform::retire_scripts(root, &menu)?;
        assert!(!menu.exists() && menu.parent().unwrap().is_dir());
        sync(root, &menu, &cfg)?;
        assert!(menu.join("one").is_file());
        fs::write(menu.join("two"), "user edit")?;
        fs::write(menu.join("extra"), "other script")?;
        let link = root.join("alias");
        std::os::unix::fs::symlink(&menu, &link)?;
        platform::retire_scripts(root, &link)?;
        assert!(menu.join("one").is_file());
        platform::retire_scripts(root, &menu)?;
        platform::retire_scripts(root, &menu)?;
        assert!(!menu.join("one").exists());
        assert_eq!(fs::read_to_string(menu.join("two"))?, "user edit");
        assert_eq!(fs::read_to_string(menu.join("extra"))?, "other script");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn desktop_startup_and_launcher_are_independent() -> Result<()> {
        let fixture = Sandbox::new()?;
        let root = &fixture.0;
        let auto = root.join("autostart/lanhub.desktop");
        let launcher = root.join("applications/lanhub.desktop");
        platform::desktop(root, &auto, true, true)?;
        platform::desktop(root, &launcher, false, true)?;
        assert!(fs::read_to_string(&auto)?.contains("50%%"));
        assert!(fs::read_to_string(&launcher)?.contains("lanhub-tray\" settings\n"));
        platform::desktop(root, &auto, true, false)?;
        assert!(!auto.exists() && launcher.exists());
        fs::write(&auto, "user owned")?;
        assert!(platform::desktop(root, &auto, true, false).is_err());
        assert_eq!(fs::read_to_string(&auto)?, "user owned");
        Ok(())
    }
}
