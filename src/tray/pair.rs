//! One short-lived pairing session per view. Only the operation owner can persist a pin.
#[path = "pair/discovery.rs"]
mod discovery;
#[path = "pair/protocol.rs"]
mod protocol;

use anyhow::{Context, Result, bail, ensure};
pub use discovery::preferred_address;
use serde_json::{Value, json};
use socket2::{Domain, Socket, Type};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddrV4, TcpListener},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, sync::oneshot};

const PORT: u16 = 47522;
const LIFETIME: Duration = Duration::from_secs(120);

pub struct Paired {
    pub selected: Option<Value>,
    pub name: String,
    pub cert: String,
    pub ip: String,
    pub hosting: bool,
    pub address: String,
}

#[derive(Default)]
pub struct Pairing(Option<Session>);

enum Event {
    NoDiscovery,
    Verify {
        name: String,
        code: String,
        fingerprint: String,
    },
    Finished(Result<(protocol::Peer, String)>),
}

/// Suppress control, format and directional characters in untrusted labels.
fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.chars().count())
        && name.trim() == name
        && name
            .chars()
            .all(|c| matches!(c, '\'' | '"' | '\\') || c.escape_debug().count() == 1)
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::getrandom(&mut bytes)
        .ok()
        .context("无法生成配对码")?;
    Ok(bytes)
}

fn new_pin() -> Result<String> {
    // Rejection sampling gives all one million PINs equal probability.
    loop {
        let n = u32::from_be_bytes(random()?);
        if n < 4_294_000_000 {
            return Ok(format!("{:06}", n % 1_000_000));
        }
    }
}

/// Binding first lets the UI report "waiting" only after the chosen port is ready.
fn listen(address: SocketAddrV4) -> Result<TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    #[cfg(windows)]
    socket.set_exclusive_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&address.into())?;
    socket.listen(1)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

struct Attempt {
    listener: Option<TcpListener>,
    address: SocketAddrV4,
    pin: String,
    name: String,
    certificate: Vec<u8>,
}

impl Attempt {
    async fn run(
        self,
        events: &Sender<Event>,
        permit: oneshot::Receiver<()>,
    ) -> Result<(protocol::Peer, String)> {
        let hosting = self.listener.is_some();
        let mut socket = if let Some(listener) = self.listener {
            let incoming = tokio::net::TcpListener::from_std(listener)?;
            let announce = async {
                match discovery::Beacon::bind(*self.address.ip(), &self.name) {
                    Ok(beacon) => beacon.announce(events).await,
                    Err(_) => {
                        let _ = events.send(Event::NoDiscovery);
                    }
                }
                std::future::pending::<()>().await
            };
            let (socket, _) = tokio::select! {
                connection = incoming.accept() => connection?,
                _ = announce => unreachable!(),
            };
            socket
        } else {
            TcpStream::connect(self.address)
                .await
                .context("连接对方失败，请检查 IP 和配对端口")?
        };
        let ip = socket.peer_addr()?.ip().to_string();
        socket.set_nodelay(true)?;
        let peer = protocol::exchange(
            &mut socket,
            hosting,
            &self.pin,
            &self.name,
            &self.certificate,
            events,
            permit,
        )
        .await?;
        Ok((peer, ip))
    }
}

/// Single cancellation path for accept, connect, partial input and approval waits.
struct Running {
    events: Receiver<Event>,
    permit: Option<oneshot::Sender<()>>,
    cancel: Option<oneshot::Sender<()>>,
    handle: Option<thread::JoinHandle<()>>,
    deadline: Instant,
}

impl Running {
    fn launch(attempt: Attempt, deadline: Instant) -> Result<Self> {
        let (events, receive) = mpsc::channel();
        let (permit, approval) = oneshot::channel();
        let (cancel, cancelled) = oneshot::channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let handle = thread::Builder::new().name("pair".into()).spawn(move || {
            runtime.block_on(async {
                let attempt =
                    tokio::time::timeout_at(deadline.into(), attempt.run(&events, approval));
                tokio::select! {
                    biased;
                    _ = cancelled => (),
                    result = attempt => {
                        let result = result.context("配对已超时，请重新发起").and_then(|r| r);
                        let _ = events.send(Event::Finished(result));
                    }
                }
            })
        })?;
        Ok(Self {
            events: receive,
            permit: Some(permit),
            cancel: Some(cancel),
            handle: Some(handle),
            deadline,
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(stop) = self.cancel.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.handle.take() {
            let _ = thread.join();
        }
    }
}

struct Session {
    key: String,
    selected: Option<Value>,
    hosting: bool,
    stage: &'static str,
    address: String,
    pin: String,
    listener: Option<discovery::Listener>,
    discoverable: bool,
    running: Option<Running>,
    name: String,
    code: String,
    fingerprint: String,
}

impl Session {
    fn begin(req: &Value, config: &Value) -> Result<Self> {
        let hosting = req["hosting"].as_bool().context("请选择发起或连接设备")?;
        let selected = match req["deviceId"].as_str().filter(|s| !s.is_empty()) {
            None => None,
            Some(id) => Some(
                config["devices"]
                    .as_array()
                    .and_then(|devices| devices.iter().find(|d| d["id"] == id))
                    .context("设备已删除")?
                    .clone(),
            ),
        };
        let listener = if hosting {
            None
        } else {
            discovery::Listener::bind().ok()
        };
        Ok(Self {
            key: format!("{:032x}", u128::from_be_bytes(random()?)),
            selected,
            hosting,
            stage: "ready",
            address: if hosting {
                preferred_address(config)
            } else {
                String::new()
            },
            pin: if hosting { new_pin()? } else { String::new() },
            discoverable: hosting || listener.is_some(),
            listener,
            running: None,
            name: String::new(),
            code: String::new(),
            fingerprint: String::new(),
        })
    }

    fn start(&mut self, req: &Value) -> Result<()> {
        ensure!(self.stage == "ready", "请重新发起配对");
        let ip: Ipv4Addr = req["address"]
            .as_str()
            .unwrap_or("")
            .trim()
            .parse()
            .context("请填写有效的局域网 IPv4 地址")?;
        ensure!(
            !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast(),
            "请填写有效的局域网 IPv4 地址"
        );
        let pin = req["pin"].as_str().unwrap_or("");
        ensure!(
            pin.len() == 6
                && pin.bytes().all(|b| b.is_ascii_digit())
                && (!self.hosting || pin == self.pin),
            "请核对六位数字配对码"
        );
        let address = SocketAddrV4::new(ip, PORT);
        let name = crate::transfer::hostname()?;
        ensure!(valid_name(&name), "本机名称无效");
        let certificate = fs::read("device.der").context("未找到本机设备证书")?;
        let listener = self
            .hosting
            .then(|| listen(address))
            .transpose()
            .context("无法监听所选地址，请检查网卡和端口")?;
        self.running = Some(Running::launch(
            Attempt {
                listener,
                address,
                pin: pin.into(),
                name,
                certificate,
            },
            Instant::now() + LIFETIME,
        )?);
        self.listener = None;
        self.address = ip.to_string();
        self.stage = "waiting";
        Ok(())
    }

    fn confirm(&mut self) -> Result<()> {
        ensure!(self.stage == "verify", "没有等待核对的配对请求");
        let running = self.running.as_mut().context("配对会话已结束")?;
        ensure!(Instant::now() < running.deadline, "配对已超时，请重新发起");
        running
            .permit
            .take()
            .context("请勿重复确认")?
            .send(())
            .ok()
            .context("对方已取消配对")?;
        self.stage = "confirmed";
        Ok(())
    }

    fn poll(&mut self) -> Result<Option<Paired>> {
        let Some(running) = &self.running else {
            return Ok(None);
        };
        ensure!(Instant::now() < running.deadline, "配对已超时，请重新发起");
        loop {
            match running.events.try_recv() {
                Ok(Event::NoDiscovery) => self.discoverable = false,
                Ok(Event::Verify {
                    name,
                    code,
                    fingerprint,
                }) => {
                    self.name = name;
                    self.code = code;
                    self.fingerprint = fingerprint;
                    self.pin.clear();
                    self.stage = "verify";
                }
                Ok(Event::Finished(result)) => {
                    let (peer, ip) = result?;
                    ensure!(self.stage == "confirmed", "尚未确认配对");
                    self.stage = "done";
                    return Ok(Some(Paired {
                        selected: self.selected.take(),
                        name: peer.name,
                        cert: peer.cert,
                        ip,
                        hosting: self.hosting,
                        address: self.address.clone(),
                    }));
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(None),
                Err(mpsc::TryRecvError::Disconnected) => bail!("配对会话已结束"),
            }
        }
    }

    fn status(&mut self) -> Value {
        let peers = self
            .listener
            .as_mut()
            .map(discovery::Listener::poll)
            .unwrap_or_default();
        let remaining = self.running.as_ref().map_or(120, |r| {
            r.deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64()
                .ceil() as u64
        });
        json!({
            "session":self.key,"stage":self.stage,"address":self.address,"pin":self.pin,
            "peers":peers,"discovery":self.discoverable,"name":self.name,"code":self.code,
            "remaining":remaining,"fingerprint":self.fingerprint,"error":"","deviceId":""
        })
    }
}

impl Pairing {
    /// Closing the view revokes any outstanding consent and frees the listening ports.
    pub fn close(&mut self) {
        self.0 = None;
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.0.as_ref()?.running.as_ref().map(|r| r.deadline)
    }

    pub fn busy(&self) -> bool {
        self.0.as_ref().is_some_and(|s| {
            s.running
                .as_ref()
                .is_none_or(|r| Instant::now() < r.deadline)
        })
    }

    /// Return an identity exactly once after both confirmations. This module never writes pins.
    pub fn request(&mut self, req: &Value, config: &Value) -> Result<(Value, Option<Paired>)> {
        let op = req["op"].as_str().context("无效操作")?;
        if op == "pairBegin" {
            self.close();
            self.0 = Some(Session::begin(req, config)?);
        }
        let session = self.0.as_mut().context("配对会话已结束")?;
        ensure!(
            op == "pairBegin" || req["session"] == session.key,
            "配对会话已结束"
        );
        match op {
            "pairBegin" | "pairStatus" => (),
            "pairStart" => session.start(req)?,
            "pairConfirm" => session.confirm()?,
            "pairCancel" => {
                self.close();
                return Ok((Value::Null, None));
            }
            _ => bail!("无效配对操作"),
        }
        let outcome = session.poll();
        let mut view = session.status();
        if !matches!(outcome, Ok(None)) {
            self.close();
        }
        match outcome {
            Ok(paired) => Ok((view, paired)),
            Err(error) => {
                view["stage"] = "error".into();
                view["pin"] = "".into();
                view["error"] = error.to_string().into();
                Ok((view, None))
            }
        }
    }
}

#[cfg(test)]
#[path = "pair/tests.rs"]
mod tests;
