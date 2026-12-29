use anyhow::{Result, bail, ensure};
use std::{env, fs, net::SocketAddr, path::Path, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    time::{sleep, timeout},
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector, TlsStream,
    rustls::{
        self,
        pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    },
};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

// Keep the certificate SAN and TLS server name stable for paired LANClip clients.
const CLIPBOARD_DNS: &str = "lanclip.local";
const LIMIT: usize = 16 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(15);

/// One immutable clipboard revision. Only the newest pending copy is useful.
#[derive(Clone)]
struct Clip {
    kind: u8,
    data: Arc<[u8]>,
}

type Changes = watch::Receiver<Option<Clip>>;
type Publisher = watch::Sender<Option<Clip>>;

impl Clip {
    /// Validate before forwarding untrusted bytes to the desktop.
    fn new(kind: u8, data: Vec<u8>) -> Result<Self> {
        ensure!((1..=LIMIT).contains(&data.len()), "invalid size");
        match kind {
            1 => ensure!(
                !data.contains(&0) && std::str::from_utf8(&data).is_ok(),
                "invalid text"
            ),
            2 => ensure!(
                data.starts_with(b"\x89PNG\r\n\x1a\n"),
                "invalid PNG signature"
            ),
            _ => bail!("unknown format"),
        }
        Ok(Self {
            kind,
            data: data.into(),
        })
    }

    /// Framing is identical over the private shell pipes and inside TLS.
    async fn write(&self, out: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        out.write_u8(self.kind).await?;
        out.write_u32(self.data.len() as u32).await?;
        out.write_all(&self.data).await?;
        out.flush().await?;
        Ok(())
    }

    /// Bound allocations before reading payloads; idle sessions may wait indefinitely.
    async fn read(input: &mut (impl AsyncRead + Unpin)) -> Result<Self> {
        let kind = input.read_u8().await?;
        timeout(DEADLINE, async {
            let len = input.read_u32().await? as usize;
            ensure!((1..=LIMIT).contains(&len), "invalid frame length");
            let mut data = vec![0; len];
            input.read_exact(&mut data).await?;
            Self::new(kind, data)
        })
        .await?
    }
}

/// Generate a device identity without ever replacing an existing private key.
fn init(dir: &Path) -> Result<()> {
    use std::io::Write;
    let id = rcgen::generate_simple_self_signed(vec![CLIPBOARD_DNS.into()])?;
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(dir.join("device.key"))?
        .write_all(&id.signing_key.serialize_der())?;
    options
        .open(dir.join("device.der"))?
        .write_all(id.cert.der())?;
    fingerprint(dir.join("device.der").as_path())
}

/// Display the public certificate digest for out-of-band pairing.
fn fingerprint(path: &Path) -> Result<()> {
    use sha2::{Digest, Sha256};
    println!("{:x}", Sha256::digest(fs::read(path)?));
    Ok(())
}

/// Role and credentials are fixed for the lifetime of the process.
enum Role {
    Listen(TcpListener, TlsAcceptor),
    Connect(SocketAddr, TlsConnector),
}

impl Role {
    /// Restrict trust to the manually exchanged certificate and TLS 1.3.
    async fn load(
        dir: &Path,
        mode: &str,
        addr: SocketAddr,
    ) -> Result<(Self, CertificateDer<'static>)> {
        let peer = CertificateDer::from(fs::read(dir.join("peer.der"))?);
        let mut roots = rustls::RootCertStore::empty();
        roots.add(peer.clone())?;
        let chain = vec![CertificateDer::from(fs::read(dir.join("device.der"))?)];
        let key = PrivatePkcs8KeyDer::from(fs::read(dir.join("device.key"))?).into();
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let role = match mode {
            "listen" => {
                let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                    Arc::new(roots),
                    provider.clone(),
                )
                .build()?;
                let config = rustls::ServerConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])?
                    .with_client_cert_verifier(verifier)
                    .with_single_cert(chain, key)?;
                Self::Listen(TcpListener::bind(addr).await?, Arc::new(config).into())
            }
            "connect" => {
                let config = rustls::ClientConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])?
                    .with_root_certificates(roots)
                    .with_client_auth_cert(chain, key)?;
                Self::Connect(addr, Arc::new(config).into())
            }
            _ => bail!("expected listen or connect"),
        };
        Ok((role, peer))
    }

    /// Verify exact leaf identity as well as the chain before any clipboard I/O.
    async fn open(&self, peer: &CertificateDer<'_>) -> Result<TlsStream<TcpStream>> {
        let stream: TlsStream<_> = match self {
            Self::Listen(listener, acceptor) => {
                let (tcp, _) = listener.accept().await?;
                timeout(DEADLINE, acceptor.accept(tcp)).await??.into()
            }
            Self::Connect(addr, connector) => {
                let tcp = timeout(DEADLINE, TcpStream::connect(addr)).await??;
                timeout(DEADLINE, connector.connect(CLIPBOARD_DNS.try_into()?, tcp))
                    .await??
                    .into()
            }
        };
        let (socket, session) = stream.get_ref();
        ensure!(
            session.peer_certificates().and_then(|c| c.first()) == Some(peer),
            "unpaired device"
        );
        socket.set_nodelay(true)?;
        // Detect silent disconnects even when no clipboard traffic is flowing.
        socket2::SockRef::from(socket).set_tcp_keepalive(
            &socket2::TcpKeepalive::new()
                .with_time(DEADLINE)
                .with_interval(Duration::from_secs(3)),
        )?;
        Ok(stream)
    }
}

/// Two format bitsets enforced at the network boundary, independent of the desktop.
struct Policy {
    send: u8,
    receive: u8,
    reconnect: bool,
}

impl Policy {
    /// Read the desktop's atomic profile, preserving standalone CLI behavior when absent.
    fn load(dir: &Path, mode: &str, addr: SocketAddr) -> Result<(String, SocketAddr, Self)> {
        let path = dir.join("profile");
        if !path.try_exists()? {
            return Ok((
                mode.into(),
                addr,
                Self {
                    send: 3,
                    receive: 3,
                    reconnect: true,
                },
            ));
        }
        let raw = fs::read_to_string(path)?;
        let fields: Vec<_> = raw.split_whitespace().collect();
        let [role, endpoint, send, receive, reconnect] = fields.as_slice() else {
            bail!("invalid clipboard profile");
        };
        let policy = Self {
            send: send.parse()?,
            receive: receive.parse()?,
            reconnect: reconnect.parse()?,
        };
        ensure!(
            policy.send <= 3 && policy.receive <= 3,
            "invalid format mask"
        );
        Ok((role.to_string(), endpoint.parse()?, policy))
    }
}

/// Publish only lifecycle state, never clipboard content or connection errors.
fn status(state: &str) -> Result<()> {
    fs::write("connection.tmp", format!("{} {state}", std::process::id()))?;
    fs::rename("connection.tmp", "connection")?;
    Ok(())
}

/// Drain revisions serially without holding the watch lock during I/O.
async fn send(mut changes: Changes, mut out: impl AsyncWrite + Unpin, formats: u8) -> Result<()> {
    while changes.changed().await.is_ok() {
        let latest = changes.borrow_and_update().clone();
        if let Some(clip) = latest.filter(|clip| formats & clip.kind != 0) {
            timeout(DEADLINE, clip.write(&mut out)).await??;
        }
    }
    bail!("clipboard closed")
}

/// Read continuously so a simultaneous outbound write cannot cancel a partial frame.
async fn receive(tx: &Publisher, mut input: impl AsyncRead + Unpin, formats: u8) -> Result<()> {
    loop {
        let clip = Clip::read(&mut input).await?;
        if formats & clip.kind != 0 {
            tx.send_replace(Some(clip));
        }
    }
}

/// Never replay clipboard contents accumulated before authentication or while offline.
async fn network(
    role: Role,
    peer: CertificateDer<'static>,
    mut local: Changes,
    remote: Publisher,
    policy: Policy,
) -> Result<()> {
    status("waiting")?;
    loop {
        match role.open(&peer).await {
            Ok(socket) => {
                local.mark_unchanged();
                status("connected")?;
                eprintln!("paired connection established");
                let (reader, writer) = tokio::io::split(socket);
                let result = tokio::select! {
                    result = receive(&remote, reader, policy.receive) => result,
                    result = send(local.clone(), writer, policy.send) => result,
                };
                if let Err(err) = result {
                    eprintln!("disconnected: {err}");
                }
            }
            Err(err) => eprintln!("connection failed: {err}"),
        }
        status("disconnected")?;
        if !policy.reconnect {
            return Ok(());
        }
        sleep(Duration::from_secs(2)).await;
    }
}

/// The shell owns the child process and is the only reader of its binary stdout.
#[cfg(not(windows))]
async fn desktop(local: Publisher, remote: Changes) -> Result<()> {
    tokio::select! {
        result = receive(&local, tokio::io::stdin(), 3) => result,
        result = send(remote, tokio::io::stdout(), 3) => result,
    }
}

/// Allow native clipboard cleanup but never wait indefinitely for a blocking
/// stdin read when GNOME keeps the pipe open until the agent exits.
fn main() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run());
    runtime.shutdown_timeout(Duration::from_millis(250));
    result
}

/// Use the current, user-private directory for keys and prevent duplicate agents.
async fn run() -> Result<()> {
    let dir = env::current_dir()?;
    let args: Vec<_> = env::args().skip(1).collect();
    let (mode, addr) = match args.as_slice() {
        [cmd] if cmd == "init" => return init(&dir),
        [cmd] if cmd == "peer" => return fingerprint(&dir.join("peer.der")),
        [mode, addr] => (mode, addr.parse()?),
        _ => bail!("lanhub init | peer | listen IP:PORT | connect IP:PORT"),
    };
    let lock = fs::File::create(dir.join("agent.lock"))?;
    lock.try_lock()?;
    let (mode, addr, policy) = Policy::load(&dir, mode, addr)?;
    let (role, peer) = Role::load(&dir, &mode, addr).await?;
    let (local, outgoing) = watch::channel(None);
    let (incoming, remote) = watch::channel(None);
    #[cfg(windows)]
    use windows::desktop;
    #[cfg(target_os = "macos")]
    if env::var("LANHUB_MAC_CLIPBOARD").as_deref() == Ok("1") {
        let send = policy.send;
        return tokio::select! {
            result=network(role,peer,outgoing,incoming,policy)=>result,
            result=macos::desktop(local,remote,send)=>result,
        };
    }
    tokio::select! {
        result = network(role, peer, outgoing, incoming, policy) => result,
        result = desktop(local, remote) => result,
    }
}
