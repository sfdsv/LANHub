//! Shared certificate-pinned transport. Each service selects its own application protocol.
use anyhow::{Result, bail, ensure};
use std::{fs, net::SocketAddr, path::Path, sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector, TlsStream,
    rustls::{
        self,
        pki_types::{CertificateDer, PrivatePkcs8KeyDer},
    },
};

pub(crate) const CLIPBOARD_DNS: &str = "lanclip.local";
const DEADLINE: Duration = Duration::from_secs(15);
/// Role and credentials are fixed for the lifetime of the process.
pub(crate) enum Role {
    Listen(TcpListener, TlsAcceptor),
    Connect(SocketAddr, TlsConnector),
}

impl Role {
    /// Restrict trust to the manually exchanged certificate and TLS 1.3.
    pub(crate) async fn load(
        dir: &Path,
        mode: &str,
        addr: SocketAddr,
        peer: &CertificateDer<'static>,
        protocol: Option<&[u8]>,
    ) -> Result<Self> {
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
                let mut config = rustls::ServerConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])?
                    .with_client_cert_verifier(verifier)
                    .with_single_cert(chain, key)?;
                if let Some(protocol) = protocol {
                    config.alpn_protocols.push(protocol.to_vec());
                }
                Self::Listen(TcpListener::bind(addr).await?, Arc::new(config).into())
            }
            "connect" => {
                let mut config = rustls::ClientConfig::builder_with_provider(provider)
                    .with_protocol_versions(&[&rustls::version::TLS13])?
                    .with_root_certificates(roots)
                    .with_client_auth_cert(chain, key)?;
                if let Some(protocol) = protocol {
                    config.alpn_protocols.push(protocol.to_vec());
                }
                Self::Connect(addr, Arc::new(config).into())
            }
            _ => bail!("expected listen or connect"),
        };
        Ok(role)
    }

    /// Verify exact leaf identity as well as the chain before any clipboard I/O.
    pub(crate) async fn open(&self, peer: &CertificateDer<'_>) -> Result<TlsStream<TcpStream>> {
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
