//! Exercise the public FTP paths with the system curl. Both sockets are
//! restricted to loopback. Server replies come solely from in-memory fixtures.
use super::*;
use std::{
    io::{BufRead, BufReader},
    net::{Ipv4Addr, TcpListener, TcpStream},
};

const FILE: &str = "报告 100% +#.bin";
const DATA: &[u8] = b"LANHub\r\n\0\x1a\xff\n";
const WAIT: Duration = Duration::from_secs(6);

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn nonce() -> String {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).unwrap();
    format!("{:032x}", u128::from_be_bytes(bytes))
}

fn listener() -> Result<TcpListener> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

fn accept(listener: &TcpListener) -> Result<TcpStream> {
    let deadline = Instant::now() + WAIT;
    loop {
        match listener.accept() {
            Ok((socket, addr)) => {
                ensure!(addr.ip() == Ipv4Addr::LOCALHOST);
                socket.set_nonblocking(false)?;
                socket.set_read_timeout(Some(WAIT))?;
                socket.set_write_timeout(Some(WAIT))?;
                return Ok(socket);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                ensure!(Instant::now() < deadline, "FTP fixture accept timed out");
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[derive(Clone, Copy)]
enum Session {
    Modern,
    RejectMlsd,
    Legacy,
    Download,
    Short,
}

fn serve(mut socket: TcpStream, site: &Site<'_>, expected: Session) -> Result<()> {
    let mut input = BufReader::new(socket.try_clone()?);
    let mut passive = None;
    let mut user = false;
    let mut logged_in = false;
    let mut in_directory = false;
    let size = DATA.len();
    socket.write_all(b"220 Local fixture\r\n")?;
    for _ in 0..24 {
        let mut line = String::new();
        input.by_ref().take(1024).read_line(&mut line)?;
        let line = line.strip_suffix("\r\n").context("invalid FTP command")?;
        let (verb, arg) = line.split_once(' ').unwrap_or((line, ""));
        match verb {
            "USER" if arg == site.user => {
                user = true;
                socket.write_all(b"331 Password required\r\n")?;
            }
            "PASS" if user && arg == site.password => {
                logged_in = true;
                socket.write_all(b"230 Welcome\r\n")?;
            }
            _ if !logged_in => bail!("local FTP authentication failed"),
            "PWD" => socket.write_all(b"257 \"/\"\r\n")?,
            "CWD" if arg == "sample files" => {
                in_directory = true;
                socket.write_all(b"250 Directory changed\r\n")?;
            }
            "TYPE" | "OPTS" => socket.write_all(b"200 OK\r\n")?,
            "EPSV" if matches!(expected, Session::Legacy) => {
                socket.write_all(b"500 Use PASV instead\r\n")?;
            }
            "EPSV" | "PASV" => {
                let data = listener()?;
                let port = data.local_addr()?.port();
                passive = Some(data);
                if verb == "EPSV" {
                    write!(
                        socket,
                        "229 Entering Extended Passive Mode (|||{port}|)\r\n"
                    )?;
                } else {
                    write!(
                        socket,
                        "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                        port / 256,
                        port % 256
                    )?;
                }
            }
            "SIZE" if arg == FILE => write!(socket, "213 {size}\r\n")?,
            "MLSD" | "LIST" | "RETR" if in_directory => {
                let data = passive.take().context("passive connection required")?;
                let mut output = accept(&data)?;
                let body = match (expected, verb, arg) {
                    (Session::RejectMlsd, "MLSD", "") => {
                        socket.write_all(b"500 Unsupported command\r\n")?;
                        return Ok(());
                    }
                    (Session::Modern, "MLSD", "") => format!(
                        "type=cdir; .\r\ntype=file;size={size}; {FILE}\r\ntype=dir; 子目录\r\n"
                    ).into_bytes(),
                    (Session::Legacy, "LIST", "") => format!(
                        "-rw-r--r-- 1 u g {size} Jan 02 10:00 {FILE}\r\ndrwxr-xr-x 2 u g 0 Jan 02 10:00 子目录\r\n"
                    ).into_bytes(),
                    (Session::Download, "RETR", FILE) => DATA.to_vec(),
                    (Session::Short, "RETR", FILE) => DATA[..3].to_vec(),
                    _ => bail!("unexpected read operation or path"),
                };
                socket.write_all(b"150 Opening data connection\r\n")?;
                output.write_all(&body)?;
                drop(output);
                socket.write_all(b"226 Transfer complete\r\n")?;
                return Ok(());
            }
            _ => bail!("unsupported command on read-only FTP fixture"),
        }
    }
    bail!("too many FTP commands")
}

fn exercise(sessions: &[Session], client: impl FnOnce(&Site<'_>) -> Result<()>) -> Result<()> {
    let control = listener()?;
    let site = Site {
        host: "127.0.0.1",
        port: control.local_addr()?.port(),
        user: &nonce(),
        password: &nonce(),
        tls: false,
    };
    thread::scope(|scope| {
        let login = &site;
        let server = scope.spawn(move || -> Result<()> {
            for &session in sessions {
                serve(accept(&control)?, login, session)?;
            }
            Ok(())
        });
        let result = client(&site);
        let srv = server.join().unwrap();
        result?;
        srv
    })
}

#[test]
fn passive_directory_and_binary_download() -> Result<()> {
    let path = std::env::temp_dir().join(format!("lanhub-ftp-{}", nonce()));
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        let mut builder = builder;
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
        builder
    };
    builder.create(&path)?;
    let scratch = Scratch(path);
    let cancel = AtomicBool::new(false);
    let file = scratch.0.join("real curl.bin");
    let remote = format!("/sample files/{FILE}");
    exercise(
        &[Session::Modern, Session::Download, Session::Short],
        |site| {
            assert_eq!(list(site, "/sample files", &cancel)?, entries());
            download(site, &remote, &file, &cancel)?;
            assert_eq!(fs::read(&file)?, DATA);
            assert!(download(site, &remote, &file, &cancel).is_err());
            assert_eq!(fs::read(&file)?, DATA);
            let partial = scratch.0.join("partial.bin");
            assert!(download(site, &remote, &partial, &cancel).is_err());
            assert!(!partial.try_exists()?);
            Ok(())
        },
    )
}

fn entries() -> Vec<Entry> {
    vec![
        ("子目录".into(), true, 0),
        (FILE.into(), false, DATA.len() as u64),
    ]
}

#[test]
fn passive_legacy_listing_after_mlsd_rejection() -> Result<()> {
    exercise(&[Session::RejectMlsd, Session::Legacy], |site| {
        assert_eq!(
            list(site, "/sample files", &AtomicBool::new(false))?,
            entries()
        );
        Ok(())
    })
}
