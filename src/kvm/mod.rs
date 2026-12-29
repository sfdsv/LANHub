mod desktop;
mod link;
mod wire;

use crate::{input_grant::Grant, peer::Role};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
#[cfg(test)]
use desktop::await_release;
#[cfg(target_os = "macos")]
use desktop::permission_check;
use desktop::{Desktop, desktop_error};
use input_event::Event;
use std::{
    fs,
    net::{IpAddr, SocketAddr},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::{Instant, interval, sleep, timeout},
};
use tokio_rustls::rustls::pki_types::CertificateDer;
use wire::{ALPN, Frame, Reader};

const PORT: u16 = 47524;
const DISPLAY: &str = "input-follow-lg";
const TARGET: &str = "input-target";
const MAC: u8 = 1;
const WINDOWS: u8 = 2;
const NATIVE: u8 = if cfg!(windows) { WINDOWS } else { MAC };
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Mode {
    Ready,
    Sending,
    Receiving,
}

/// The low bit breaks ties if both keyboards ask to switch at the same time.
/// Never resume remote focus after reconnect, even with the same certificate.
struct Focus {
    seat: u8,
    generation: u32,
    mode: Mode,
    linked: bool,
}
impl Focus {
    fn new(seat: u8, linked: bool) -> Self {
        Self {
            seat,
            generation: 0,
            mode: Mode::Ready,
            linked,
        }
    }
    fn next(&self) -> Result<u32> {
        let next = (self.generation & !1)
            .checked_add(2)
            .ok_or_else(|| anyhow::anyhow!("expired"))?;
        Ok(next | u32::from(self.seat == WINDOWS))
    }
    fn apply(&mut self, id: u32, target: u8, local: bool) -> Result<bool> {
        if id <= self.generation {
            return Ok(false);
        }
        // A same-round tie can only be won by the second seat.
        let round = id >> 1;
        let tie = !local && self.generation >= 2 && round == self.generation >> 1;
        ensure!((tie || round == (self.next()? >> 1)) && target <= 2);
        ensure!((id & 1 == 1) == ((self.seat == WINDOWS) == local));
        // In edge mode, the peer cannot initiate capture of this machine.
        ensure!(self.linked || target == 0 || (target == self.seat) != local);
        self.generation = id;
        self.mode = match target {
            0 => Mode::Ready,
            v if v == self.seat => Mode::Receiving,
            _ => Mode::Sending,
        };
        Ok(true)
    }
    fn accepts(&self, id: u32) -> bool {
        self.mode == Mode::Receiving && id == self.generation
    }
}

fn take_target() -> Option<u8> {
    // Claim the record first. A second hotkey can publish a new file while we
    // read this one. No previously consumed or offline record is replayed.
    let claimed = "input-target.read";
    if !Path::new(TARGET).is_file() {
        return None;
    }
    fs::rename(TARGET, claimed).ok()?;
    let value = screen(claimed);
    let _ = fs::remove_file(claimed);
    value
}

fn screen(name: &str) -> Option<u8> {
    let meta = fs::symlink_metadata(name).ok()?;
    if !meta.is_file() || meta.len() > 16 || !crate::records::plain(&meta) {
        return None;
    }
    match fs::read_to_string(name).ok()?.trim() {
        "mac" => Some(MAC),
        "windows" => Some(WINDOWS),
        _ => None,
    }
}

// Test endpoints use synthetic data and never access the logged-in desktop.
trait Endpoint {
    async fn set_mode(&mut self, focus: &Focus) -> Result<()>;
    async fn next(&mut self) -> Result<Action>;
    async fn apply(&mut self, ev: Event) -> Result<()>;
}

enum Action {
    Select(u8),
    Input(Event),
    Edge,
}

async fn hello(
    s: &mut (impl AsyncRead + AsyncWrite + Unpin),
    seat: u8,
    linked: bool,
) -> Result<()> {
    let mode = if linked { seat } else { 0 };
    s.write_u8(mode).await?;
    s.flush().await?;
    let peer = s.read_u8().await?;
    ensure!(peer == if linked { 3 - seat } else { 0 });
    Ok(())
}

async fn session(
    socket: impl AsyncRead + AsyncWrite + Unpin,
    ip: IpAddr,
    mut focus: Focus,
    desk: &mut impl Endpoint,
    monitor: bool,
) -> Result<()> {
    let (mut rx, mut tx) = tokio::io::split(socket);
    let mut reader = Reader::default();
    let mut pulse = interval(Duration::from_secs(1));
    let mut display = interval(Duration::from_millis(80));
    let mut counter = 0u32;
    let mut pending = None;
    let mut last_pong = Instant::now();
    // An old hotkey pressed while offline must never redirect new typing.
    if monitor {
        let _ = fs::remove_file(TARGET);
    }
    desk.set_mode(&focus).await?;
    loop {
        let target = tokio::select! {
            _=pulse.tick()=>{
                ensure!(last_pong.elapsed()<Duration::from_secs(4),"peer timeout");
                if pending.is_none(){
                    counter=counter.wrapping_add(1);
                    pending=Some(Instant::now());
                    Frame::Ping(counter).send(&mut tx).await?;
                }
                continue;
            }
            _ = display.tick(), if monitor => {
                let Some(target)=take_target() else { continue };
                target
            }
            action = desk.next() => {
                match action? {
                    Action::Edge if focus.mode==Mode::Ready && !focus.linked=>3-focus.seat,
                    Action::Select(target) if target == 0 || focus.linked =>target,
                    Action::Input(e) if focus.mode==Mode::Sending=>{
                        Frame::Input(focus.generation,e).send(&mut tx).await?;
                        continue;
                    }
                    _=>continue
                }
            }
            frame=reader.next(&mut rx)=>{
                match frame?{
                    Frame::Ping(id)=>Frame::Pong(id).send(&mut tx).await?,
                    Frame::Pong(id) if id==counter=>{
                        if let Some(then)=pending.take(){
                            let ms=then.elapsed().as_millis().min(65535);
                            if counter%2==1{println!("ping {ms} {ip}");}
                            last_pong=Instant::now();
                        }
                    }
                    Frame::Pong(_)=>(),
                    Frame::Focus(id,target)=>{
                        if focus.apply(id,target,false)?{desk.set_mode(&focus).await?;}
                    }
                    Frame::Input(id,ev)=>{
                        if focus.accepts(id){desk.apply(ev).await?;}
                    }
                }
                continue;
            }
        };
        let id = focus.next()?;
        focus.apply(id, target, true)?;
        desk.set_mode(&focus).await?;
        Frame::Focus(id, target).send(&mut tx).await?;
    }
}

async fn connect(
    role: Role,
    peer: CertificateDer<'static>,
    seat: u8,
    linked: bool,
    owner: &mut (impl AsyncRead + Unpin),
) -> Result<(), &'static str> {
    let mut backoff = 1;
    #[cfg(target_os = "macos")]
    let mut permission = permission_check().err();
    #[cfg(windows)]
    let permission: Option<&str> = None;
    loop {
        if let Some(message) = permission {
            println!("permissions {message}");
        } else {
            println!("waiting");
        }
        let opened = tokio::select! {
            biased;
            _=owner.read_u8()=>return Ok(()),
            r=role.open(&peer)=>r,
        };
        if let Ok(mut socket) = opened {
            backoff = 1;
            #[cfg(target_os = "macos")]
            if permission.is_none() {
                permission = permission_check().err();
                if let Some(message) = permission {
                    println!("permissions {message}");
                }
            }
            if socket.get_ref().1.alpn_protocol() != Some(ALPN) {
                return Err("两端键鼠共享版本不一致，请更新后重试。");
            }
            let greeting = tokio::select! {
                biased;
                _=owner.read_u8()=>return Ok(()),
                r=timeout(Duration::from_secs(4),hello(&mut socket,seat,linked))=>r
            };
            match greeting {
                Ok(Ok(())) => {}
                Ok(Err(e)) if e.downcast_ref::<std::io::Error>().is_none() => {
                    return Err("请检查两端的显示器联动设置是否一致，再重试。");
                }
                _ => {
                    sleep(Duration::from_millis(500)).await;
                    continue;
                }
            }
            let root = Path::new(".");
            let panel = linked.then(|| crate::display::Panel::local(root));
            let negotiated = tokio::select! {
                biased;
                _=owner.read_u8()=>return Ok(()),
                r=timeout(Duration::from_secs(4),link::negotiate(&mut socket,root,panel.as_ref(),permission.is_none()))=>r
            };
            let gate = match negotiated {
                Ok(Ok(gate)) => gate,
                Ok(Err(e))
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) =>
                {
                    return Err("无法保存显示器接线，请检查 LANHub 数据目录的写入权限。");
                }
                _ => {
                    sleep(Duration::from_millis(500)).await;
                    continue;
                }
            };
            if gate != link::Gate::Ready {
                match gate {
                    link::Gate::Peer => println!("peer-permissions"),
                    link::Gate::Display => println!("display-check"),
                    _ => (),
                }
                tokio::select! {
                    biased;
                    _=owner.read_u8()=>return Ok(()),
                    _=link::changed(panel.as_ref())=>(),
                    _=link::standby(socket)=>(),
                }
                continue;
            }
            // No desktop hooks before both the pinned TLS handshake and mode check.
            let addr = socket.get_ref().0.peer_addr().map_err(|_| "对端已断开")?;
            let mut desk = Desktop::new().await.map_err(desktop_error)?;
            let finished = tokio::select! {
                biased;
                _=owner.read_u8()=>true,
                _=link::changed(panel.as_ref())=>false,
                _=session(socket, addr.ip(), Focus::new(seat, linked), &mut desk, linked)=>false,
            };
            desk.stop().await;
            if finished {
                return Ok(());
            }
            continue;
        }
        tokio::select! {
            _=owner.read_u8()=>return Ok(()),
            _=sleep(Duration::from_secs(backoff))=>(),
        }
        if matches!(role, Role::Connect(..)) {
            backoff = (backoff * 2).min(5);
        }
    }
}

pub(super) async fn run() -> Result<(), &'static str> {
    let root = Path::new(".");
    let grant = Grant::load(root).map_err(|_| "键鼠授权已失效，请重新确认设备。")?;
    if std::env::args().nth(1).as_deref() != Some(grant.device_id.as_str()) {
        return Err("未选择已授权设备。");
    }
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open("input.lock")
        .map_err(|_| "无法锁定键鼠会话。")?;
    lock.try_lock().map_err(|_| "已有键鼠共享会话。")?;
    let cert = CertificateDer::from(
        STANDARD
            .decode(grant.cert)
            .map_err(|_| "请重新配对设备。")?,
    );
    let mut addr: SocketAddr = grant
        .endpoint
        .parse()
        .map_err(|_| "地址无效，请重新配对。")?;
    if addr.ip().is_unspecified() || addr.ip().is_multicast() {
        return Err("请选择有效的配对地址。");
    }
    addr.set_port(PORT);
    let linked = screen(DISPLAY) == Some(NATIVE);
    if !linked && Path::new(DISPLAY).symlink_metadata().is_ok() {
        return Err("显示器联动配置无效，请检查 input-follow-lg。");
    }
    let seat = if linked {
        NATIVE
    } else if grant.role == "listen" {
        1
    } else {
        2
    };
    let role = Role::load(root, &grant.role, addr, &cert, Some(ALPN))
        .await
        .map_err(|_| "无法初始化键鼠连接，请检查配对地址和端口 47524。")?;
    connect(role, cert, seat, linked, &mut tokio::io::stdin()).await
}

#[cfg(test)]
mod tests;
