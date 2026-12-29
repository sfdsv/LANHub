mod wire;

use crate::{input_grant::Grant, peer::Role};
use anyhow::{Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use input_capture::{CaptureEvent, InputCapture, Position};
use input_emulation::InputEmulation;
use input_event::{Event, scancode::Linux as Key};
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

const HANDLE: u64 = 1;
const PORT: u16 = 47524;
const DISPLAY: &str = "input-follow-lg";
const TARGET: &str = "input-target";
const MAC: u8 = 1;
const WINDOWS: u8 = 2;
const NATIVE: u8 = if cfg!(windows) { WINDOWS } else { MAC };
const DENIED: &str = if cfg!(target_os = "macos") {
    "请在「系统设置 → 隐私与安全性」中允许 LANHub 的辅助功能和输入监控，再点重试。"
} else {
    "无法访问 Windows 本地桌面，请在本机解锁后重试。"
};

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

fn escape(c: &InputCapture) -> bool {
    let down = |key| c.keys_pressed(&[key]);
    down(Key::KeyEsc)
        && (down(Key::KeyLeftCtrl) || down(Key::KeyRightCtrl))
        && (down(Key::KeyLeftAlt) || down(Key::KeyRightAlt))
}

// Keep both halves of the display shortcut local. Starting capture while the
// user is still holding Control+Option/Alt can swallow its local key-up.
#[cfg(target_os = "macos")]
fn display_keys_down() -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceKeyState(source: i32, key: u16) -> bool;
    }
    // HIDSystemState, ANSI 1/2 and both sides of Option and Control.
    [0x12, 0x13, 0x3a, 0x3b, 0x3d, 0x3e]
        .into_iter()
        .any(|key| unsafe { CGEventSourceKeyState(1, key) })
}

#[cfg(windows)]
fn display_keys_down() -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_1, VK_2, VK_CONTROL, VK_MENU,
    };
    [VK_1, VK_2, VK_CONTROL, VK_MENU]
        .into_iter()
        .any(|key| unsafe { GetAsyncKeyState(key.into()) < 0 })
}

async fn await_release(mut pressed: impl FnMut() -> bool, limit: Duration) -> Result<()> {
    timeout(limit, async {
        while pressed() {
            sleep(Duration::from_millis(12)).await;
        }
    })
    .await?;
    Ok(())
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

struct Desktop {
    capture: InputCapture,
    output: InputEmulation,
    registered: bool,
}
impl Desktop {
    async fn new() -> Result<Self> {
        #[cfg(windows)]
        let backends = (
            input_capture::Backend::Windows,
            input_emulation::Backend::Windows,
        );
        #[cfg(target_os = "macos")]
        let backends = (
            input_capture::Backend::MacOs,
            input_emulation::Backend::MacOs,
        );
        let capture = InputCapture::new(Some(backends.0), Default::default()).await?;
        let output = InputEmulation::new(Some(backends.1), Default::default()).await?;
        Ok(Self {
            capture,
            output,
            registered: false,
        })
    }
    async fn release(&mut self) -> Result<()> {
        self.output.destroy(HANDLE).await;
        self.capture.release().await?;
        if self.registered {
            self.registered = false;
            self.capture.destroy(HANDLE).await?;
        }
        Ok(())
    }
    async fn stop(&mut self) {
        let _ = self.release().await;
        self.output.terminate().await;
        let _ = self.capture.terminate().await;
    }
}
impl Endpoint for Desktop {
    async fn next(&mut self) -> Result<Action> {
        loop {
            if !self.registered {
                return std::future::pending().await;
            }
            let Some(Ok((HANDLE, ev))) = self.capture.next().await else {
                bail!("capture unavailable")
            };
            match ev {
                CaptureEvent::Begin => return Ok(Action::Edge),
                CaptureEvent::Input(_) if escape(&self.capture) => return Ok(Action::Select(0)),
                CaptureEvent::Input(e) if wire::supported(e) => return Ok(Action::Input(e)),
                _ => (),
            }
        }
    }
    async fn apply(&mut self, ev: Event) -> Result<()> {
        self.output.consume(ev, HANDLE).await?;
        Ok(())
    }
    async fn set_mode(&mut self, focus: &Focus) -> Result<()> {
        // Keep a screen-edge capture active from Begin until explicit release.
        if focus.mode == Mode::Sending && !focus.linked {
            ensure!(self.registered);
        } else {
            self.release().await?;
            match focus.mode {
                Mode::Ready if !focus.linked => {
                    self.capture.create(HANDLE, Position::Right).await?;
                    self.registered = true;
                }
                Mode::Sending => {
                    // A stuck chord must end the session instead of switching
                    // later when an unrelated user releases a key.
                    await_release(display_keys_down, Duration::from_millis(1500)).await?;
                    self.capture.select(HANDLE, Position::Right).await?;
                    self.registered = true;
                }
                Mode::Receiving => {
                    self.output.create(HANDLE).await;
                }
                _ => (),
            }
        }
        println!(
            "{}",
            match focus.mode {
                Mode::Ready => "ready",
                Mode::Sending => "sending",
                Mode::Receiving => "receiving",
            }
        );
        Ok(())
    }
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

// Check only. The user controls both privacy switches from the dashboard.
#[cfg(target_os = "macos")]
fn permission_check() -> Result<(), &'static str> {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn CGPreflightListenEventAccess() -> bool;
        fn CGPreflightPostEventAccess() -> bool;
    }
    // SAFETY: these parameterless system preflights neither prompt nor read events.
    match unsafe {
        (
            AXIsProcessTrusted() && CGPreflightPostEventAccess(),
            CGPreflightListenEventAccess(),
        )
    } {
        (true, true) => Ok(()),
        (false, true) => Err("请为 LANHub 开启「辅助功能」，然后点重试。"),
        (true, false) => Err("请为 LANHub 开启「输入监控」，然后点重试。"),
        (false, false) => Err(DENIED),
    }
}

#[cfg(target_os = "macos")]
fn desktop_error(error: anyhow::Error) -> &'static str {
    // The peer may have been offline since startup. Recheck the current
    // grants before offering the dashboard's privacy shortcuts.
    if let Err(message) = permission_check() {
        return message;
    }
    if error.is::<input_capture::CaptureCreationError>() {
        "无法启动 Mac 的键鼠事件监听，请解锁本机并重试。"
    } else {
        "无法初始化 Mac 的键鼠输入，请解锁本机并重试。"
    }
}

#[cfg(windows)]
fn desktop_error(_: anyhow::Error) -> &'static str {
    DENIED
}

async fn connect(
    role: Role,
    peer: CertificateDer<'static>,
    seat: u8,
    linked: bool,
    owner: &mut (impl AsyncRead + Unpin),
) -> Result<(), &'static str> {
    println!("waiting");
    loop {
        let opened = tokio::select! {
            biased;
            _=owner.read_u8()=>return Ok(()),
            r=role.open(&peer)=>r,
        };
        if let Ok(mut socket) = opened {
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
            // No desktop hooks before both the pinned TLS handshake and mode check.
            let addr = socket.get_ref().0.peer_addr().map_err(|_| "对端已断开")?;
            let mut desk = Desktop::new().await.map_err(desktop_error)?;
            let finished = tokio::select! {
                biased;
                _=owner.read_u8()=>true,
                _=session(socket, addr.ip(), Focus::new(seat, linked), &mut desk, linked)=>false,
            };
            desk.stop().await;
            if finished {
                return Ok(());
            }
            println!("waiting");
            #[cfg(target_os = "macos")]
            permission_check()?;
        }
        sleep(Duration::from_secs(1)).await;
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
    #[cfg(target_os = "macos")]
    permission_check()?;
    let role = Role::load(root, &grant.role, addr, &cert, Some(ALPN))
        .await
        .map_err(|_| "无法初始化键鼠连接，请检查配对地址和端口 47524。")?;
    connect(role, cert, seat, linked, &mut tokio::io::stdin()).await
}

#[cfg(test)]
mod tests;
