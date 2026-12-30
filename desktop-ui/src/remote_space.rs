//! A stale FUSE mount can stall a filesystem syscall. Keep each capacity
//! query in a disposable process, separate from both GPUI and the tray.
//! A home scan only runs on an explicit request, through the saved SSH alias.
use crate::usage::{self, Volume};
use async_channel::Receiver;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

pub type Reply<T> = Result<T, String>;

/// Dropping the page's current request cancels its workers, including any
/// remaining probes. Late results cannot overwrite a newer mount inventory.
#[derive(Default)]
pub struct Job(Arc<AtomicBool>);

impl Drop for Job {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

impl Job {
    pub fn matches(&self, id: &AtomicBool) -> bool {
        std::ptr::eq(self.0.as_ref(), id)
    }

    pub fn token(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

const HELPER: &str = "--mounted-space";

pub fn capacity_helper() -> anyhow::Result<bool> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(HELPER) {
        return Ok(false);
    }
    let target = args.next().ok_or_else(|| anyhow::anyhow!("缺少挂载点"))?;
    #[cfg(target_os = "linux")]
    let key = mount_id(&target)?;
    let volume = usage::mounted_volume(Path::new(&target))?;
    #[cfg(target_os = "linux")]
    anyhow::ensure!(key == mount_id(&target)?, "挂载点已变化");
    println!("{} {}", volume.total, volume.available);
    Ok(true)
}

#[cfg(target_os = "linux")]
fn mount_id(target: &str) -> anyhow::Result<String> {
    // If a mount has disappeared, never report its local parent as remote space.
    let encoded = target
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
        .replace('\n', "\\012");
    std::fs::read_to_string("/proc/self/mountinfo")?
        .lines()
        .filter(|line| line.split(' ').nth(4) == Some(&encoded))
        .filter_map(|line| line.split(' ').next())
        .next_back()
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("挂载点已变化"))
}

fn run(cmd: &mut Command, seconds: u64, stop: &AtomicBool) -> Reply<(i32, Vec<u8>)> {
    if stop.load(Relaxed) {
        return Err("已取消".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_remove("LANHUB_TOKEN")
        .env_remove("LANHUB_PORT")
        .spawn()
        .map_err(|_| "启动查询失败，请检查系统命令。")?;
    let input = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let result = input
            .take(LIMIT + 1)
            .read_to_end(&mut buffer)
            .map(|_| buffer);
        let _ = tx.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut output = None;
    let error = loop {
        if stop.load(Relaxed) {
            break "已取消";
        }
        if Instant::now() >= deadline {
            break "查询超时，请检查连接后重试。";
        }
        if output.is_none()
            && let Ok(message) = rx.try_recv()
        {
            match message {
                Ok(bytes) if bytes.len() <= LIMIT as usize => output = Some(bytes),
                Ok(_) => break "远端返回的数据过多。",
                Err(_) => break "读取结果失败。",
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some(bytes) = output {
                    return Ok((status.code().unwrap_or(-1), bytes));
                }
            }
            Ok(None) => (),
            Err(_) => break "查询进程异常退出。",
        }
        thread::sleep(Duration::from_millis(40));
    };
    let _ = child.kill();
    let _ = child.wait();
    Err(error.into())
}

#[cfg(target_os = "linux")]
fn smb_capacity(target: &str, stop: &AtomicBool) -> Reply<Volume> {
    let (host, share) = target
        .trim_start_matches("smb://")
        .split_once('/')
        .ok_or("共享地址无效")?;
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
        || share.is_empty()
        || share.contains('/')
        || matches!(share, "." | "..")
    {
        return Err("共享地址无效".into());
    }
    let encoded: String = share.bytes().map(|b| format!("%{b:02x}")).collect();
    let (code, out) = run(
        Command::new("/usr/bin/gio").env("LC_ALL", "C").args([
            "info",
            "-f",
            "-a",
            "filesystem::size,filesystem::free",
            &format!("smb://{host}/{encoded}"),
        ]),
        6,
        stop,
    )?;
    let data = String::from_utf8_lossy(&out);
    let field = |key: &str| {
        data.lines()
            .find_map(|s| s.trim().strip_prefix(key)?.trim().parse::<u64>().ok())
    };
    match (code, field("filesystem::size:"), field("filesystem::free:")) {
        (0, Some(total), Some(available)) if total > 0 && available <= total => {
            Ok(Volume { total, available })
        }
        _ => Err("共享未提供容量信息".into()),
    }
}

fn capacity(target: &str, stop: &AtomicBool) -> Reply<Volume> {
    if target.is_empty() {
        let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let home = std::env::var_os(key).ok_or("无法确定用户主目录")?;
        return usage::volume(Path::new(&home)).map_err(|_| "本机容量不可用".into());
    }
    #[cfg(target_os = "linux")]
    if target.starts_with("smb://") {
        return smb_capacity(target, stop);
    }
    #[cfg(windows)]
    let target = if matches!(target.as_bytes(), [b'A'..=b'Z', b':']) {
        format!("{target}\\")
    } else {
        return Err("盘符不可用".into());
    };
    let exe = std::env::current_exe().map_err(|_| "无法找到容量查询程序")?;
    let (code, out) = run(Command::new(exe).arg(HELPER).arg(target), 6, stop)?;
    let data = String::from_utf8_lossy(&out);
    let mut values = data.split_ascii_whitespace().map(str::parse::<u64>);
    match (code, values.next(), values.next()) {
        (0, Some(Ok(total)), Some(Ok(available))) if total > 0 && available <= total => {
            Ok(Volume { total, available })
        }
        _ => Err("容量不可用，请检查挂载或连接".into()),
    }
}

pub fn capacities(targets: Vec<String>, job: &Job) -> Receiver<(String, Reply<Volume>)> {
    let (tx, rx) = async_channel::bounded(8);
    let count = targets.len().min(4);
    let queue = Arc::new(std::sync::Mutex::new(targets.into_iter()));
    for _ in 0..count {
        let (tx, queue, stop) = (tx.clone(), queue.clone(), job.token());
        thread::spawn(move || {
            while !stop.load(Relaxed) {
                let Some(target) = queue.lock().unwrap().next() else {
                    break;
                };
                let result = capacity(&target, &stop);
                if tx.send_blocking((target, result)).is_err() {
                    break;
                }
            }
        });
    }
    rx
}

#[derive(Debug)]
pub struct Home {
    pub path: String,
    pub total: u64,
    pub dirs: Vec<(u64, String)>,
    pub partial: bool,
    pub windows: bool,
}

pub fn safe_alias(alias: &str) -> bool {
    (1..=255).contains(&alias.len())
        && !matches!(alias, "." | "..")
        && !alias.starts_with('-')
        && alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

#[derive(serde::Deserialize)]
pub struct Endpoint {
    alias: String,
    host: String,
    user: String,
    port: u16,
}

impl Endpoint {
    pub fn checked(value: serde_json::Value) -> Reply<Self> {
        crate::sftp::validate_target(&value).map_err(|e| e.to_string())?;
        let endpoint: Self = serde_json::from_value(value).map_err(|_| "无法核对挂载信息")?;
        if !safe_alias(&endpoint.alias) || endpoint.port == 0 || endpoint.user.is_empty() {
            return Err("SSH 挂载参数无效".into());
        }
        Ok(endpoint)
    }
}

fn ssh(
    endpoint: &Endpoint,
    script: &str,
    seconds: u64,
    stop: &AtomicBool,
) -> Reply<(i32, Vec<u8>)> {
    #[cfg(windows)]
    let exe = std::path::PathBuf::from(std::env::var_os("SystemRoot").ok_or("系统路径不可用")?)
        .join(r"System32\OpenSSH\ssh.exe");
    #[cfg(not(windows))]
    let exe = "/usr/bin/ssh";
    let (code, out) = run(
        Command::new(exe).args([
            "-T",
            // Retain the alias for key/proxy settings, but do not allow an
            // edit between the OS probe and the scan to change the endpoint.
            &format!("-oHostName={}", endpoint.host.replace('%', "%%")),
            "-l",
            &endpoint.user,
            "-p",
            &endpoint.port.to_string(),
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=6",
            "-oClearAllForwardings=yes",
            "-oForwardAgent=no",
            "-oControlPath=none",
            "-oServerAliveInterval=10",
            "-oServerAliveCountMax=2",
            "--",
            &endpoint.alias,
            script,
        ]),
        seconds,
        stop,
    )?;
    if code == 255 {
        return Err("SSH 连接失败，请检查主机指纹和免密登录。".into());
    }
    Ok((code, out))
}

// No file names or paths from the mount record are interpolated into a remote command.
// du and DriveInfo report different quantities, so the UI labels them separately.
const UNIX_HOME: &str = r#"LC_ALL=C timeout 180 nice -n 10 du -x -B1 --max-depth=1 -0 -- "$HOME""#;
const WIN_HOME: &str = r#"
$ErrorActionPreference='Stop'
[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false)
[Diagnostics.Process]::GetCurrentProcess().PriorityClass='BelowNormal'
$clock=[Diagnostics.Stopwatch]::StartNew()
$script:partial=$false
function SizeOfDir([IO.DirectoryInfo]$dir){
    $q=[Collections.Generic.Stack[IO.DirectoryInfo]]::new()
    $q.Push($dir)
    [long]$bytes=0
    while($q.Count){
        if ($clock.Elapsed.TotalSeconds -gt 180){exit 124}
        $next=$q.Pop()
        try {
            foreach($f in $next.EnumerateFileSystemInfos()){
                if($f.Attributes -band [IO.FileAttributes]::ReparsePoint){continue}
                if($f -is [IO.DirectoryInfo]){$q.Push($f)}
                else{$bytes+=$f.Length}
            }
        }catch{$script:partial=$true}
    }
    return $bytes
}
$homeDir=[IO.DirectoryInfo]::new($env:USERPROFILE)
[long]$total=0
foreach($f in $homeDir.EnumerateFileSystemInfos()){
    if($f.Attributes -band [IO.FileAttributes]::ReparsePoint){continue}
    if($f -is [IO.DirectoryInfo]){
        $size=SizeOfDir $f
        [Console]::WriteLine([string]$size+[char]9+$f.FullName)
        $total+=$size
    }else{$total+=$f.Length}
}
[Console]::WriteLine([string]$total+[char]9+$homeDir.FullName)
if($script:partial){exit 1}
"#;

fn parse(bytes: &[u8], windows: bool, partial: bool) -> Reply<Home> {
    let sep = if windows { b'\n' } else { 0 };
    let mut rows = bytes.split(|&v| v == sep).filter_map(|line| {
        let index = line.iter().position(|v| *v == b'\t')?;
        let bytes = std::str::from_utf8(&line[..index])
            .ok()?
            .parse::<u64>()
            .ok()?;
        let mut path = &line[index + 1..];
        if windows {
            path = path.strip_suffix(b"\r").unwrap_or(path);
        }
        Some((bytes, String::from_utf8_lossy(path)))
    });
    let (total, path) = rows
        .next_back()
        .filter(|(_, path)| {
            path.len() <= 4096
                && !path.chars().any(char::is_control)
                && if windows {
                    matches!(
                        path.as_bytes(),
                        [b'A'..=b'Z' | b'a'..=b'z', b':', b'\\', ..]
                    )
                } else {
                    path.starts_with('/')
                }
        })
        .ok_or("无法统计主目录。请检查远端命令执行权限及系统工具。")?;
    let prefix = format!(
        "{}{}",
        path.trim_end_matches(['\\', '/']),
        if windows { '\\' } else { '/' }
    );
    // Keep only the highest totals. A home can have tens of thousands of
    // children, but we need neither a row nor a string allocation per child.
    let mut dirs = std::collections::BinaryHeap::<std::cmp::Reverse<(u64, String)>>::new();
    let mut insert = |size: u64, name: &str| {
        if dirs.len() == 12 {
            if dirs
                .peek()
                .is_some_and(|std::cmp::Reverse((n, _))| *n >= size)
            {
                return;
            }
            dirs.pop();
        }
        let label = name
            .chars()
            .take(120)
            .map(|c| if c.is_control() { '�' } else { c })
            .collect();
        dirs.push(std::cmp::Reverse((size, label)));
    };
    let mut subtotal = 0u64;
    for (size, name) in rows {
        let Some(short) = name.strip_prefix(&prefix) else {
            continue;
        };
        insert(size, short);
        subtotal = subtotal.saturating_add(size)
    }
    if total > subtotal {
        insert(total - subtotal, "主目录直属文件及目录项");
    }
    let dirs = dirs.into_sorted_vec().into_iter().map(|v| v.0).collect();
    Ok(Home {
        path: path.into_owned(),
        total,
        dirs,
        partial,
        windows,
    })
}

fn home(alias: &Endpoint, stop: &AtomicBool) -> Reply<Home> {
    let (code, out) = ssh(alias, "uname -s", 10, stop)?;
    if String::from_utf8_lossy(&out)
        .to_ascii_lowercase()
        .contains("sftp connections only")
    {
        return Err("该账号仅允许 SFTP，主目录分析需要 SSH 命令权限。".into());
    }
    if code == 0
        && String::from_utf8_lossy(&out)
            .lines()
            .any(|line| line.trim() == "Darwin")
    {
        let (code, raw) = ssh(
            alias,
            r#"LC_ALL=C /usr/bin/nice -n 10 /usr/bin/du --libxo json -x -k -d 1 "$HOME""#,
            190,
            stop,
        )?;
        if !matches!(code, 0 | 1) {
            return Err("无法统计 macOS 主目录".into());
        }
        return parse_macos(&raw, code == 1);
    }
    let windows = code != 0
        || !String::from_utf8_lossy(&out)
            .lines()
            .any(|s| s.trim() == "Linux");
    let (code, out) = if windows {
        let encoded = STANDARD.encode(
            WIN_HOME
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<u8>>(),
        );
        ssh(
            alias,
            &format!("powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {encoded}"),
            190,
            stop,
        )?
    } else {
        ssh(alias, UNIX_HOME, 190, stop)?
    };
    match code {
        0 | 1 => parse(&out, windows, code == 1),
        124 => Err("统计超过 3 分钟，已超时。".into()),
        _ => Err("无法执行远端统计。需要 Linux 的 GNU du 或 Windows PowerShell。".into()),
    }
}

pub fn analyze(alias: Endpoint, job: &Job) -> Receiver<Reply<Home>> {
    let (tx, rx) = async_channel::bounded(1);
    let stop = job.token();
    thread::spawn(move || {
        let _ = tx.send_blocking(home(&alias, &stop));
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_sorted_scoped_and_capped() {
        let report = parse(
            b"10\t/home/a/docs\0\0bad\0\x35\t/home/a/cache\nitem\0\x32\x30\t/home/a\0",
            false,
            true,
        )
        .unwrap();
        assert_eq!(report.total, 20);
        assert_eq!(report.dirs[0], (10, "docs".into()));
        assert_eq!(report.dirs.len(), 3);
        assert!(report.partial);
        let report = parse(
            "250\tC:\\Users\\name\\中文\r\n251\tC:\\Users\\name\r\n".as_bytes(),
            true,
            false,
        )
        .unwrap();
        assert_eq!(report.dirs[0], (250, "中文".into()));
        assert!(parse(b"", false, false).is_err());
        let mut data = (1..=100)
            .map(|i| format!("{i}\t/home/a/{i}\0"))
            .collect::<String>();
        data.push_str("5050\t/home/a\0");
        let report = parse(data.as_bytes(), false, false).unwrap();
        assert_eq!(report.dirs.len(), 12);
        assert_eq!(report.dirs[0].0, 100);
        assert_eq!(report.dirs[11].0, 89);
    }

    #[test]
    fn only_named_aliases() {
        assert!(safe_alias("remote-1.test"));
        for alias in ["-oFoo=bar", "u@h", "x:22", "..", "host && cmd", ""] {
            assert!(!safe_alias(alias));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bounded_probe_and_abort() {
        let stop = AtomicBool::new(false);
        assert!(run(Command::new("/usr/bin/sleep").arg("2"), 0, &stop).is_err());
        stop.store(true, Relaxed);
        assert!(run(Command::new("/usr/bin/true").arg(""), 2, &stop).is_err());
    }
}

fn parse_macos(bytes: &[u8], partial: bool) -> Reply<Home> {
    let doc: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| "macOS du 输出无效")?;
    let mut raw = Vec::new();
    for item in doc["disk-usage-information"]["paths"]
        .as_array()
        .ok_or("缺少路径")?
    {
        let n = item["blocks"]
            .as_u64()
            .and_then(|n| n.checked_mul(1024))
            .ok_or("无效的容量")?;
        let path = item["path"]
            .as_str()
            .filter(|p| !p.contains('\0'))
            .ok_or("无效的目录")?;
        raw.extend_from_slice(format!("{n}\t{path}\0").as_bytes());
    }
    parse(&raw, false, partial)
}
#[test]
fn mac_du_uses_kibibytes() {
    let h=parse_macos(br#"{"disk-usage-information":{"paths":[{"blocks":2,"path":"/Users/test/a"},{"blocks":3,"path":"/Users/test"}]}}"#,true).unwrap();
    assert_eq!(h.total, 3072);
    assert_eq!(h.dirs[0].0, 2048);
    assert!(h.partial);
}
