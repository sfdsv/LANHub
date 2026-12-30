//! Passive FTP and explicit FTPS via the system curl. All calls block and
//! belong on a worker. Never print the config, credentials or server replies.
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

pub struct Site<'a> {
    pub host: &'a str,
    pub port: u16,
    pub user: &'a str,
    pub password: &'a str,
    pub tls: bool,
}

const MAX_LIST: usize = 8 * 1024 * 1024;
type Entry = (String, bool, u64);
type ListedEntry = (String, bool, Option<u64>);

#[derive(Clone, Copy)]
enum Operation<'a> {
    List(&'static str),
    Upload(&'a Path),
    Download,
}

fn endpoint(site: &Site<'_>, path: &str, directory: bool) -> Result<String> {
    use std::fmt::Write;
    ensure!(site.port > 0, "端口号应为 1 至 65535");
    let host = site.host;
    let host = if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        format!("[{ip}]")
    } else {
        ensure!(
            host.len() <= 254
                && host
                    .strip_suffix('.')
                    .unwrap_or(host)
                    .split('.')
                    .all(|label| {
                        (1..=63).contains(&label.len())
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                    }),
            "FTP 主机名或 IP 地址无效"
        );
        host.to_owned()
    };
    ensure!(
        path.starts_with('/')
            && path.len() <= 8192
            && !path.contains("//")
            && !path.contains('\\')
            && !path.chars().any(char::is_control)
            && !path.split('/').any(|s| matches!(s, "." | ".."))
            && (directory || !path.ends_with('/')),
        "FTP 路径无效"
    );
    // One slash after the authority denotes the account's login directory.
    // Encode even % and ; so a name cannot inject /, CRLF, or ;type=A.
    let mut url = format!("ftp://{host}:{}", site.port);
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            url.push(b as char);
        } else {
            write!(&mut url, "%{b:02X}")?;
        }
    }
    if directory && !url.ends_with('/') {
        url.push('/');
    }
    Ok(url)
}

fn login(site: &Site<'_>) -> Result<String> {
    ensure!(
        !site.user.contains(':')
            && site.user.len() <= 512
            && site.password.len() <= 2048
            && !site
                .user
                .chars()
                .chain(site.password.chars())
                .any(char::is_control),
        "FTP 用户名或密码格式无效"
    );
    let quote = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let user = if site.user.is_empty() {
        "anonymous"
    } else {
        site.user
    };
    let password = if user.eq_ignore_ascii_case("anonymous") && site.password.is_empty() {
        "lanhub@"
    } else {
        site.password
    };
    Ok(format!("user = \"{}:{}\"\n", quote(user), quote(password)))
}

pub(super) fn curl_path() -> Result<PathBuf> {
    #[cfg(windows)]
    let path = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("找不到 Windows 系统目录")?
        .join("System32/curl.exe");
    #[cfg(not(windows))]
    let path = PathBuf::from("/usr/bin/curl");
    ensure!(path.is_file(), "找不到系统 curl，请先安装 curl");
    Ok(path)
}

fn curl() -> Result<Command> {
    let mut c = Command::new(curl_path()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
    }
    // --disable must be the first argument. Never honour an FTP server's
    // alternate PASV address or a proxy inherited from the desktop session.
    c.args([
        "--disable",
        "--silent",
        "--config",
        "-",
        "--globoff",
        "--proto",
        "=ftp",
        "--noproxy",
        "*",
        "--proxy",
        "",
        // Passive mode is curl's default. Some macOS builds advertise
        // --ftp-pasv in their help but reject it during option parsing.
        "--ftp-skip-pasv-ip",
        "--connect-timeout",
        "12",
        "--speed-time",
        "35",
        "--speed-limit",
        "1",
    ])
    .stdin(Stdio::piped())
    .stderr(Stdio::null());
    for var in ["LANHUB_TOKEN", "LANHUB_PORT", "SSLKEYLOGFILE", "QLOGDIR"] {
        c.env_remove(var);
    }
    Ok(c)
}

fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "已取消");
    Ok(())
}

fn run(
    site: &Site<'_>,
    path: &str,
    operation: Operation<'_>,
    output: Stdio,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    check(cancel)?;
    let directory = matches!(operation, Operation::List(_));
    let url = endpoint(site, path, directory)?;
    let credentials = login(site)?;
    let mut cmd = curl()?;
    if site.tls {
        cmd.args(["--ssl-reqd", "--tlsv1.2"]);
    }
    let limit = if directory { 45 } else { 86400 };
    cmd.args(["--max-time", &limit.to_string()]);
    match operation {
        Operation::List(method) => {
            cmd.args(["--request", method]);
        }
        Operation::Upload(file) => {
            ensure!(file.is_absolute() && file.is_file(), "请选择本机文件");
            cmd.arg("--upload-file").arg(file);
        }
        Operation::Download => {}
    }
    let mut child = cmd
        .stdout(output)
        .arg("--url")
        .arg(url)
        .spawn()
        .context("无法启动 curl")?;
    let result = (|| -> Result<_> {
        child
            .stdin
            .take()
            .context("无法打开 FTP 登录管道")?
            .write_all(credentials.as_bytes())
            .context("无法发送 FTP 登录参数")?;
        let reader = if let Some(stdout) = child.stdout.take() {
            Some(
                thread::Builder::new()
                    .name("ftp-list".into())
                    .spawn(move || {
                        let mut bytes = Vec::new();
                        stdout.take(MAX_LIST as u64 + 1).read_to_end(&mut bytes)?;
                        Ok::<_, std::io::Error>(bytes)
                    })?,
            )
        } else {
            None
        };
        let deadline = Instant::now() + Duration::from_secs(limit + 3);
        let status = loop {
            check(cancel)?;
            if let Some(status) = child.try_wait()? {
                break status;
            }
            ensure!(Instant::now() < deadline, "FTP 操作超时");
            thread::sleep(Duration::from_millis(35));
        };
        let bytes = if let Some(handle) = reader {
            let data = handle
                .join()
                .map_err(|_| anyhow::anyhow!("读取 FTP 列表失败"))??;
            ensure!(data.len() <= MAX_LIST, "目录列表超过 8 MiB，请指定子目录");
            data
        } else {
            Vec::new()
        };
        match status.code() {
            Some(0) => Ok(Some(bytes)),
            Some(8 | 9 | 19 | 78) if matches!(operation, Operation::List("MLSD")) => Ok(None),
            Some(6 | 7) => bail!("无法连接 FTP 服务器，请检查地址和端口"),
            Some(28) => bail!("FTP 操作超时"),
            Some(35 | 60 | 64 | 77) => {
                bail!("FTPS 握手或证书验证失败，请检查服务器证书和 TLS 支持")
            }
            Some(67) => bail!("FTP 登录失败，请核对用户名和密码"),
            Some(9 | 19 | 25 | 78) => bail!("FTP 服务器拒绝访问，请检查路径和读写权限"),
            Some(18 | 23 | 26) => bail!("FTP 文件读写不完整，请检查磁盘空间和文件状态"),
            _ => bail!("FTP 操作失败 · {status}"),
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn mlsd(line: &str) -> Option<ListedEntry> {
    let (facts, name) = line.split_once(' ')?;
    let mut directory = None;
    let mut size = None;
    for fact in facts.split(';').filter(|s| !s.is_empty()) {
        let (key, value) = fact.split_once('=')?;
        if key.eq_ignore_ascii_case("type") {
            directory = Some(match value.to_ascii_lowercase().as_str() {
                "dir" => true,
                "file" => false,
                _ => return None,
            });
        } else if key.eq_ignore_ascii_case("size") {
            size = Some(value.parse().ok()?);
        }
    }
    Some((name.into(), directory?, size))
}

fn token<'a>(line: &mut &'a str) -> Option<&'a str> {
    let (token, rest) = line
        .trim_start_matches([' ', '\t'])
        .split_once([' ', '\t'])?;
    *line = rest;
    Some(token)
}

fn legacy(mut line: &str) -> Option<ListedEntry> {
    let first = token(&mut line)?;
    if first.starts_with(['d', '-']) && first.len() >= 10 {
        // Skip the link count, owner and group.
        for _ in 0..3 {
            token(&mut line)?;
        }
        let size = token(&mut line)?.parse().ok()?;
        // Month, day and year (or time) precede the unescaped name.
        for _ in 0..3 {
            token(&mut line)?;
        }
        return Some((line.into(), first.starts_with('d'), Some(size)));
    }
    if first.bytes().next()?.is_ascii_digit() && first.contains(['-', '/']) {
        let time = token(&mut line)?;
        if !time.contains(':') {
            return None;
        }
        let mut field = token(&mut line)?;
        if matches!(field, "AM" | "PM") {
            field = token(&mut line)?;
        }
        let directory = field.eq_ignore_ascii_case("<dir>");
        let size = if directory { 0 } else { field.parse().ok()? };
        return Some((
            line.trim_start_matches([' ', '\t']).into(),
            directory,
            Some(size),
        ));
    }
    None
}

/// A browser can ignore entries it cannot render. An incremental preview must
/// distinguish an incomplete listing from evidence that a name is absent.
pub(super) struct Listing {
    pub rows: Vec<ListedEntry>,
    pub complete: bool,
}

impl Listing {
    fn browser_rows(self) -> Vec<Entry> {
        self.rows
            .into_iter()
            .map(|(name, dir, size)| (name, dir, size.unwrap_or_default()))
            .collect()
    }
}

fn parse_listing(bytes: &[u8], modern: bool, cancel: &AtomicBool) -> Result<Listing> {
    let raw = std::str::from_utf8(bytes).context("FTP 目录编码无效，请在服务器启用 UTF-8")?;
    let mut result = Vec::new();
    let mut complete = true;
    for line in raw.lines() {
        check(cancel)?;
        let Some(entry) = (if modern { mlsd(line) } else { legacy(line) }) else {
            if !line.is_empty()
                && !(modern && empty_directory(line.as_bytes()))
                && !(!modern
                    && line
                        .strip_prefix("total ")
                        .is_some_and(|n| n.parse::<u64>().is_ok()))
            {
                complete = false;
            }
            continue;
        };
        let name = &entry.0;
        if matches!(name.as_str(), "." | "..") {
            continue;
        }
        if name.is_empty()
            || name.len() > 4096
            || name.contains(['/', '\\'])
            || name.chars().any(char::is_control)
        {
            complete = false;
            continue;
        }
        ensure!(result.len() < 50000, "目录超过 50000 项，请指定子目录");
        result.push(entry);
    }
    result.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Ok(Listing {
        rows: result,
        complete,
    })
}

fn empty_directory(bytes: &[u8]) -> bool {
    // An empty MLSD response often includes the current and parent folders.
    // Do not reauthenticate with LIST just to discard these entries again.
    std::str::from_utf8(bytes).is_ok_and(|raw| {
        raw.lines().all(|line| {
            line.is_empty()
                || line.split_once(' ').is_some_and(|(facts, _)| {
                    facts.split(';').any(|fact| {
                        fact.eq_ignore_ascii_case("type=cdir")
                            || fact.eq_ignore_ascii_case("type=pdir")
                    })
                })
        })
    })
}

pub(super) fn listing(site: &Site<'_>, path: &str, cancel: &AtomicBool) -> Result<Listing> {
    if let Some(bytes) = run(site, path, Operation::List("MLSD"), Stdio::piped(), cancel)? {
        let entries = parse_listing(&bytes, true, cancel)?;
        if !entries.rows.is_empty() || empty_directory(&bytes) {
            return Ok(entries);
        }
    }
    let data = run(site, path, Operation::List("LIST"), Stdio::piped(), cancel)?
        .context("无法读取目录")?;
    parse_listing(&data, false, cancel)
}

pub fn list(site: &Site<'_>, path: &str, cancel: &AtomicBool) -> Result<Vec<Entry>> {
    Ok(listing(site, path, cancel)?.browser_rows())
}

pub fn upload(site: &Site<'_>, remote: &str, local: &Path, cancel: &AtomicBool) -> Result<()> {
    run(
        site,
        remote,
        Operation::Upload(local),
        Stdio::null(),
        cancel,
    )?;
    Ok(())
}

pub fn download(site: &Site<'_>, remote: &str, local: &Path, cancel: &AtomicBool) -> Result<()> {
    check(cancel)?;
    let mut file = OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file.mode(0o600);
    }
    let output = file.open(local).context("无法新建本机临时文件")?;
    if let Err(e) = run(site, remote, Operation::Download, output.into(), cancel) {
        let _ = fs::remove_file(local);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_list(bytes: &[u8], modern: bool, cancel: &AtomicBool) -> Result<Vec<Entry>> {
        Ok(parse_listing(bytes, modern, cancel)?.browser_rows())
    }

    #[test]
    fn unknown_types_do_not_imply_remote_absence() -> Result<()> {
        let flag = AtomicBool::new(false);
        assert!(!parse_listing(b"type=OS.unix=slink; alias\r\n", true, &flag)?.complete);
        assert_eq!(
            parse_listing(b"type=file; unknown\r\n", true, &flag)?.rows[0].2,
            None
        );
        assert!(parse_listing(b"type=cdir; .\r\ntype=file;size=3; ok\r\n", true, &flag)?.complete);
        Ok(())
    }

    fn site() -> Site<'static> {
        Site {
            host: "example.invalid",
            port: 21,
            user: "",
            password: "",
            tls: false,
        }
    }

    #[test]
    fn encode_components_without_changing_ftp_root() {
        assert_eq!(
            endpoint(&site(), "/", true).unwrap(),
            "ftp://example.invalid:21/"
        );
        assert_eq!(
            endpoint(
                &Site {
                    host: "::1",
                    ..site()
                },
                "/中文 x/#%2F;type=a",
                false
            )
            .unwrap(),
            "ftp://[::1]:21/%E4%B8%AD%E6%96%87%20x/%23%252F%3Btype%3Da"
        );
        for invalid in [
            "",
            "../a",
            "/.",
            "/x/../a",
            "//x",
            "/x\r\nPWD",
            "/foo\\bar",
            "/dir/",
        ] {
            assert!(endpoint(&site(), invalid, false).is_err(), "{invalid:?}");
        }
        for host in [
            "-o",
            "u@host",
            "host:2121",
            "host/dir",
            "host?arg",
            "[::1]:2",
        ] {
            assert!(endpoint(&Site { host, ..site() }, "/", true).is_err());
        }
    }

    #[test]
    fn bound_and_quote_config_values() {
        assert_eq!(login(&site()).unwrap(), "user = \"anonymous:lanhub@\"\n");
        assert_eq!(
            login(&Site {
                user: "user",
                password: "a\"b\\c:d",
                ..site()
            })
            .unwrap(),
            "user = \"user:a\\\"b\\\\c:d\"\n"
        );
        for password in ["x\ny", "\0", "a\rb"] {
            assert!(login(&Site { password, ..site() }).is_err());
        }
        assert!(
            login(&Site {
                user: "u:password",
                ..site()
            })
            .is_err()
        );
    }

    #[test]
    fn modern_preserves_utf8_spaces_and_large_sizes() {
        assert!(empty_directory(b"Type=cdir; .\r\nsize=0;type=pdir; ..\r\n"));
        assert!(!empty_directory(b"Type=file; file.txt\r\n"));
        let raw = "type=cdir; .\r\ntype=pdir; ..\r\nType=file;Size=9000000000;  data file\r\ntype=dir; 发布 包\r\ntype=file; ../escape\r\ntype=file; C:\\win\r\n";
        assert_eq!(
            parse_list(raw.as_bytes(), true, &AtomicBool::new(false)).unwrap(),
            vec![
                ("发布 包".into(), true, 0),
                (" data file".into(), false, 9000000000)
            ]
        );
        assert!(parse_list(&[0xff], false, &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn legacy_unix_and_windows_directory_formats() {
        let raw = "total 2\ndrwxrwxr-x 2 u g 4096 Jan  2 13:32 Folder\n-rw-r--r-- 1 u g 17 Sep 11  2020 file  name\nlrwxrwxrwx 1 u g 3 Oct  3 2020 link -> dir\n04-16-24   09:21AM  <DIR>    Other\n05-11-2024  08:21 PM   309    a b.zip\n";
        assert_eq!(
            parse_list(raw.as_bytes(), false, &AtomicBool::new(false)).unwrap(),
            vec![
                ("Folder".into(), true, 4096),
                ("Other".into(), true, 0),
                ("a b.zip".into(), false, 309),
                ("file  name".into(), false, 17)
            ]
        );
    }

    #[test]
    fn pre_cancel_never_launches_a_connection() {
        let cancel = AtomicBool::new(true);
        assert_eq!(
            list(&site(), "/", &cancel).unwrap_err().to_string(),
            "已取消"
        );
        assert_eq!(
            download(&site(), "/x", Path::new("ignored"), &cancel)
                .unwrap_err()
                .to_string(),
            "已取消"
        );
    }
}

#[cfg(test)]
#[path = "ftp_loopback.rs"]
mod loopback;
