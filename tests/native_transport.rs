//! Exercise the real pipe-based agent on loopback. The Windows executable uses
//! the interactive desktop clipboard instead of pipes, so never launch it here.
#![cfg(unix)]

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_lanhub");
const TIMEOUT: Duration = Duration::from_secs(8);
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

struct Sandbox(PathBuf);

impl Sandbox {
    fn new() -> Result<Self> {
        let mut id = [0; 16];
        getrandom::getrandom(&mut id).map_err(|error| anyhow::anyhow!("{error}"))?;
        let dir =
            std::env::temp_dir().join(format!("lanhub-transport-{:032x}", u128::from_le_bytes(id)));
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Self(dir))
    }

    fn identity(&self, name: &str) -> Result<PathBuf> {
        let dir = self.0.join(name);
        fs::create_dir(&dir)?;
        let init = || Command::new(BIN).current_dir(&dir).arg("init").output();
        ensure!(init()?.status.success(), "initializing {name} failed");
        let key = fs::read(dir.join("device.key"))?;
        let cert = fs::read(dir.join("device.der"))?;
        ensure!(
            !init()?.status.success(),
            "init accepted an existing identity"
        );
        ensure!(
            fs::read(dir.join("device.key"))? == key && fs::read(dir.join("device.der"))? == cert,
            "duplicate init changed an existing identity"
        );
        Ok(dir)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Agent {
    child: Child,
    events: Receiver<String>,
    output: Receiver<Vec<u8>>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Agent {
    /// Drain both pipes independently so a missing event or partial frame
    /// fails the test on a deadline without leaving an orphaned agent.
    fn spawn(dir: &Path, mode: &str, addr: SocketAddr) -> Result<Self> {
        let mut child = Command::new(BIN)
            .current_dir(dir)
            // An inherited tray flag must never steal the shell's framed stdin.
            .env("LANHUB_TRAY_CLIPBOARD", "1")
            .env_remove("LANHUB_MAC_CLIPBOARD")
            .arg(mode)
            .arg(addr.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = child.stderr.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (logs, events) = mpsc::channel();
        let (bytes, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr)
                .lines()
                .map_while(std::io::Result::ok)
            {
                if logs.send(line).is_err() {
                    break;
                }
            }
        });
        thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(count) = stdout.read(&mut buf) {
                if count == 0 || bytes.send(buf[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            events,
            output,
        })
    }

    fn event(&self, expected: &str) -> Result<()> {
        let line = self
            .events
            .recv_timeout(TIMEOUT)
            .with_context(|| format!("waiting for {expected}"))?;
        ensure!(line.contains(expected), "expected {expected}, got {line}");
        Ok(())
    }

    fn silent(&self, millis: u64) {
        assert!(
            matches!(
                self.output.recv_timeout(Duration::from_millis(millis)),
                Err(RecvTimeoutError::Timeout)
            ),
            "unexpected output or closed agent pipe"
        );
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.child.stdin.as_mut().unwrap().write_all(data)?;
        Ok(())
    }

    fn exchange(&mut self, receiver: &Self, data: &[u8]) -> Result<()> {
        self.write(&data[..2])?;
        receiver.silent(10);
        self.write(&data[2..])?;
        let deadline = Instant::now() + TIMEOUT;
        let mut received = Vec::new();
        while received.len() < data.len() {
            let left = deadline.saturating_duration_since(Instant::now());
            received.extend(
                receiver
                    .output
                    .recv_timeout(left)
                    .context("receiving clipboard frame")?,
            );
        }
        assert_eq!(received, data);
        self.silent(100);
        Ok(())
    }
}

fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![kind];
    bytes.extend((payload.len() as u32).to_be_bytes());
    bytes.extend(payload);
    bytes
}

#[test]
fn paired_agents_reject_strangers_and_never_replay_offline_copies() -> Result<()> {
    let sandbox = Sandbox::new()?;
    let a = sandbox.identity("server")?;
    let b = sandbox.identity("client")?;
    let outsider = sandbox.identity("outsider")?;
    for (src, dst) in [(&a, &b), (&b, &a), (&a, &outsider)] {
        fs::copy(src.join("device.der"), dst.join("peer.der"))?;
    }

    let addr = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
    let mut server = Agent::spawn(&a, "listen", addr)?;
    // Wait for the listener to bind before making the first TLS attempt.
    let ready = format!("{} waiting", server.child.id());
    let deadline = Instant::now() + TIMEOUT;
    while fs::read_to_string(a.join("connection")).ok().as_ref() != Some(&ready) {
        ensure!(
            Instant::now() < deadline && server.child.try_wait()?.is_none(),
            "listener did not start"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let stranger = Agent::spawn(&outsider, "connect", addr)?;
    server.event("connection failed")?;
    drop(stranger);
    let mut client = Agent::spawn(&b, "connect", addr)?;
    server.event("paired connection established")?;
    client.event("paired connection established")?;

    let text = frame(1, "中英文\r\n\tif x:\n    print(\"你好\")".as_bytes());
    let image = frame(2, &STANDARD.decode(PNG)?);
    for data in [&text, &text, &image] {
        server.exchange(&client, data)?;
    }
    for data in [&text, &text, &image] {
        client.exchange(&server, data)?;
    }

    drop(client);
    server.event("disconnected")?;
    server.write(&frame(1, b"offline"))?;
    // This time the client can send only images and receive only text.
    fs::write(b.join("profile"), format!("connect {addr} 2 1 true"))?;
    let mut client = Agent::spawn(&b, "connect", addr)?;
    server.event("paired connection established")?;
    client.event("paired connection established")?;
    client.silent(200);
    server.exchange(&client, &frame(1, b"after reconnect"))?;
    server.write(&image)?;
    client.silent(100);
    client.write(&text)?;
    server.silent(100);
    client.exchange(&server, &image)?;

    // Reject 16 MiB + 1 from just its header, without waiting for a payload.
    client.write(&[1, 1, 0, 0, 1])?;
    client.event("invalid frame length")?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = client.child.try_wait()? {
            ensure!(!status.success(), "oversized clipboard frame was accepted");
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "invalid input did not stop the agent"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn offline_retries_leave_the_same_disconnected_record_in_place() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let sandbox = Sandbox::new()?;
    let root = sandbox.identity("client")?;
    let peer = sandbox.identity("peer")?;
    fs::copy(peer.join("device.der"), root.join("peer.der"))?;
    let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    socket.set_nonblocking(true)?;
    let client = Agent::spawn(&root, "connect", socket.local_addr()?)?;
    let reject = || -> Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match socket.accept() {
                Ok((stream, _)) => {
                    drop(stream);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    ensure!(Instant::now() < deadline, "missing connection attempt");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(e.into()),
            }
        }
        client.event("connection failed")?;
        // stderr is written just before the atomic status publication.
        client.silent(100);
        Ok(())
    };
    reject()?;
    let record = root.join("connection");
    let first = fs::File::open(&record)?;
    assert!(fs::read_to_string(&record)?.ends_with(" disconnected"));
    reject()?;
    assert_eq!(first.metadata()?.ino(), fs::metadata(record)?.ino());
    Ok(())
}
