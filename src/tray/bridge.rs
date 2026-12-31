//! GPUI is a direct child of the native tray. The local view can load and
//! refresh without an interpreter. Only business operations need a worker.
use crate::{kvm::InputMonitor, snapshot};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, SyncSender},
    thread,
    time::{Duration, Instant},
};

const LIMIT: usize = 2 * 1024 * 1024;
const HANDSHAKE: Duration = Duration::from_secs(15);

enum Event {
    Open(String),
    Menu(Value),
    Connected(u64, TcpStream),
    Request(u64, Value),
    Closed(u64),
    Worker(u64, Value),
    Ended(u64),
    Shutdown(SyncSender<()>),
}

pub struct Bridge(SyncSender<Event>);

fn merge_tasks(rows: &mut Vec<Value>, current: &[Value]) {
    // A live snapshot can briefly outlast its lock. A failed task must not
    // hide the recovery actions that become available when the lock drops.
    let live: HashSet<_> = current
        .iter()
        .filter(|t| {
            t["index"].is_u64()
                && matches!(t["state"].as_str(), Some("传输中" | "排队中" | "已暂停"))
        })
        .filter_map(|t| t["recoveryId"].as_str())
        .collect();
    rows.retain(|t| t["recoveryId"].as_str().is_none_or(|id| !live.contains(id)));
    rows.splice(..0, current.iter().cloned());
}

impl Bridge {
    pub fn start(root: PathBuf, home: PathBuf) -> Self {
        let (tx, rx) = mpsc::sync_channel(128);
        let sender = tx.clone();
        thread::spawn(move || {
            let mut service = Service::new(root, home, sender, false);
            service.input.restore(&service.root);
            while let Ok(event) = rx.recv() {
                if let Event::Shutdown(done) = event {
                    service.input.shutdown();
                    let _ = done.send(());
                    break;
                }
                if let Err(err) = service.handle(event) {
                    notify(&format!("LANHub · {err}"));
                }
            }
        });
        Self(tx)
    }

    pub fn dispatch(&self, action: &str) {
        if action == "quit" {
            if closing() {
                return;
            }
            // The tray thread consumes shell requests and initiates quit in
            // order. Seal the outbox before checking for unpublished work.
            if fs::write("tray.closing", b"").is_err() {
                let _ = refuse_quit("无法准备退出，请检查磁盘空间");
                return;
            }
            if fs::read_dir("shell-outbox").is_ok_and(|entries| {
                entries.flatten().any(|item| {
                    matches!(
                        item.path().extension().and_then(|s| s.to_str()),
                        Some("json" | "retry")
                    )
                })
            }) {
                let _ = refuse_quit("有待处理的右键发送请求，请在「传输任务」中查看");
                return;
            }
        }
        let event = match action {
            "open" | "settings" | "tasks" | "pick-files" | "pick-folder" => {
                Event::Open(action.into())
            }
            "bootstrap" | "toggle" | "toggle-auto" | "start" | "stop" | "reconnect"
            | "retry-sync" | "inbox" | "quit" | "refresh-meta" | "inputStop" => {
                Event::Menu(json!({"op":action}))
            }
            _ => return,
        };
        if self.0.try_send(event).is_err() {
            if action == "quit" {
                let _ = refuse_quit("后台繁忙，请稍后退出");
                return;
            }
            notify("后台繁忙，暂时无法执行操作，请稍后重试");
        }
    }

    pub fn send_files(&self, device: &str, paths: &[String]) -> bool {
        self.0
            .try_send(Event::Menu(
                json!({"op":"send-id","deviceId":device,"paths":paths}),
            ))
            .is_ok()
    }
}

/// Recover if the worker or window died before replying to the quit request.
pub fn closing() -> bool {
    fs::metadata("tray.closing")
        .and_then(|file| file.modified())
        .is_ok_and(|t| t.elapsed().unwrap_or_default() < Duration::from_secs(30))
}

/// Right-click transfers remain usable after the user explicitly quit the tray.
/// These sessions never bootstrap clipboard sync or publish tray-wide state.
pub fn standalone(root: PathBuf, home: PathBuf, device: &str, paths: &[String]) -> Result<()> {
    ensure!(!paths.is_empty(), "请选择发送内容");
    let (tx, rx) = mpsc::sync_channel(128);
    let mut service = Service::new(root, home, tx, true);
    service.show("tasks".into())?;
    service.operation(0, json!({"op":"send-id","deviceId":device,"paths":paths}))?;
    while service.worker.is_some() || service.view.is_some() {
        let event = rx.recv()?;
        service.handle(event)?;
    }
    Ok(())
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let (done, rx) = mpsc::sync_channel(1);
        if self.0.try_send(Event::Shutdown(done)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

fn notify(body: &str) {
    let _ = crate::records::put("tray.message", body);
}

fn refuse_quit(message: &str) -> Result<()> {
    let _ = fs::remove_file("tray.closing");
    notify(message);
    // A CLI caller may already be polling for the worker's acknowledgement.
    fs::write("tray.ack.tmp", message)?;
    fs::rename("tray.ack.tmp", "tray.ack")?;
    Ok(())
}

fn line(reader: &mut impl BufRead, limit: usize) -> Result<Value> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_until(b'\n', &mut bytes)?;
    ensure!(bytes.len() <= limit && bytes.last() == Some(&b'\n'));
    Ok(serde_json::from_slice(&bytes)?)
}

fn write(writer: &mut impl Write, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    ensure!(bytes.len() <= LIMIT, "数据过大");
    bytes.push(b'\n');
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

/// Only the spawned window receives the random per-launch capability. Accept
/// one authenticated connection and retire the listener immediately afterward.
fn receive(listener: TcpListener, token: String, id: u64, tx: &SyncSender<Event>) -> Result<()> {
    let deadline = Instant::now() + HANDSHAKE;
    listener.set_nonblocking(true)?;
    let (mut reader, first) = loop {
        ensure!(Instant::now() < deadline);
        let (socket, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(4));
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        socket.set_nonblocking(false)?;
        // Cold starts can take several seconds between TCP connect and the
        // first frame. Keep the same bounded launch budget for authentication.
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(!remaining.is_zero(), "等待窗口连接超时");
        socket.set_read_timeout(Some(remaining.min(Duration::from_secs(8))))?;
        socket.set_write_timeout(Some(Duration::from_secs(3)))?;
        socket.set_nodelay(true)?;
        let mut input = BufReader::new(socket);
        if let Ok(data) = line(&mut input, 65536)
            && data["token"].as_str() == Some(token.as_str())
            && data["op"] == "snapshot"
        {
            break (input, data);
        }
    };
    drop(listener);
    reader.get_ref().set_read_timeout(None)?;
    tx.send(Event::Connected(id, reader.get_ref().try_clone()?))?;
    let mut request = first;
    loop {
        ensure!(
            request["token"].as_str() == Some(token.as_str())
                && request["id"].is_i64()
                && request["op"].is_string()
        );
        request.as_object_mut().unwrap().remove("token");
        tx.send(Event::Request(id, request))?;
        request = line(&mut reader, LIMIT)?;
    }
}

struct View {
    id: u64,
    child: Child,
    socket: Option<TcpStream>,
    queued: Option<String>,
    quit_requested: Option<Instant>,
}

impl View {
    fn close(mut self) {
        if let Some(socket) = self.socket {
            // An authenticated window can still own a transfer if its IPC
            // failed. Let its normal close guard run without blocking the tray.
            let _ = socket.shutdown(std::net::Shutdown::Both);
            thread::spawn(move || {
                let _ = self.child.wait();
            });
        } else {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct Worker {
    id: u64,
    child: Child,
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}

struct Service {
    standalone: bool,
    root: PathBuf,
    home: PathBuf,
    sender: SyncSender<Event>,
    input: InputMonitor,
    view: Option<View>,
    worker: Option<Worker>,
    generation: u64,
    sequence: u64,
    tasks: Vec<Value>,
    pending: HashSet<(u64, i64)>,
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(view) = self.view.take() {
            view.close();
        }
    }
}

impl Service {
    fn new(root: PathBuf, home: PathBuf, sender: SyncSender<Event>, standalone: bool) -> Self {
        Self {
            root,
            home,
            sender,
            input: InputMonitor::default(),
            standalone,
            view: None,
            worker: None,
            generation: 0,
            sequence: 0,
            tasks: Vec::new(),
            pending: HashSet::new(),
        }
    }

    fn send_view(&mut self, message: Value) -> Result<()> {
        if let Some(socket) = self.view.as_mut().and_then(|v| v.socket.as_mut())
            && let Err(error) = write(socket, &message)
        {
            if !error.is::<std::io::Error>() {
                return Err(error);
            }
            // The window can close during a snapshot response. Wake the
            // reader to dispatch Closed, without dropping the worker's stdin.
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
        Ok(())
    }

    fn show(&mut self, action: String) -> Result<()> {
        let page = match action.as_str() {
            "tasks" => "tasks",
            "open" | "pick-files" | "pick-folder" | "inbox" => action.as_str(),
            _ => "devices",
        };
        if let Some(view) = &mut self.view {
            if view.child.try_wait()?.is_none() {
                if view.socket.is_some() {
                    self.send_view(json!({"event":"open","page":page}))?;
                } else if page != "open" {
                    view.queued = Some(page.to_owned());
                }
                return Ok(());
            }
            self.close_view()?;
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut secret = [0u8; 32];
        getrandom::getrandom(&mut secret).map_err(|_| anyhow::anyhow!("无法创建窗口会话"))?;
        let token: String = secret.iter().map(|b| format!("{b:02x}")).collect();
        #[cfg(target_os = "macos")]
        let ui = std::env::current_exe()?.with_file_name("ui");
        #[cfg(not(target_os = "macos"))]
        let ui = self.root.join("ui");
        let mut ui_cmd = Command::new(ui.join(if cfg!(windows) {
            "lanhub.exe"
        } else {
            "lanhub"
        }));
        #[cfg(target_os = "macos")]
        ui_cmd.env("LANHUB_HOME", &self.root);
        let child = ui_cmd
            .current_dir(ui)
            .env("LANHUB_TOKEN", &token)
            .env("LANHUB_PORT", listener.local_addr()?.port().to_string())
            .env("LANHUB_PAGE", page)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("启动 GPUI 窗口失败")?;
        self.generation += 1;
        let id = self.generation;
        self.view = Some(View {
            id,
            child,
            socket: None,
            queued: None,
            quit_requested: None,
        });
        let sender = self.sender.clone();
        thread::spawn(move || {
            let _ = receive(listener, token, id, &sender);
            let _ = sender.send(Event::Closed(id));
        });
        Ok(())
    }

    fn close_view(&mut self) -> Result<()> {
        snapshot::release();
        if let Some(view) = self.view.take() {
            view.close();
        }
        self.pending.clear();
        if self.worker.is_some() {
            self.operation(0, json!({"op":"closed"}))?;
        }
        Ok(())
    }

    /// Use private inherited pipes. No worker accepts connections or inherits
    /// the GPUI capability. The worker exits after acknowledging the last request.
    fn launch_worker(&mut self) -> Result<()> {
        #[cfg(target_os = "macos")]
        let exe = std::env::current_exe()?.with_file_name("lanhub-worker");
        #[cfg(not(target_os = "macos"))]
        let exe = self.root.join(if cfg!(windows) {
            "lanhub-worker.exe"
        } else {
            "lanhub-worker"
        });
        let mut command = Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .env("LANHUB_HOME", &self.root)
            .env("LANHUB_STANDALONE", if self.standalone { "1" } else { "0" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("启动后台操作失败")?;
        let mut stream = BufReader::new(child.stdout.take().unwrap());
        self.generation += 1;
        let id = self.generation;
        let tx = self.sender.clone();
        thread::spawn(move || {
            while let Ok(msg) = line(&mut stream, LIMIT) {
                if tx.send(Event::Worker(id, msg)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Event::Ended(id));
        });
        self.worker = Some(Worker { id, child });
        Ok(())
    }

    fn operation(&mut self, session: u64, mut request: Value) -> Result<()> {
        if self.worker.is_none() {
            self.launch_worker()?;
        }
        self.sequence += 1;
        request["_seq"] = json!(self.sequence);
        request["_session"] = json!(session);
        let worker = self.worker.as_mut().unwrap();
        write(worker.child.stdin.as_mut().unwrap(), &request)
    }

    fn request(&mut self, session: u64, request: Value) -> Result<()> {
        let id = request["id"].as_i64().context("无效请求")?;
        if !self.standalone
            && matches!(
                request["op"].as_str(),
                Some(
                    "send"
                        | "resume"
                        | "recoverTransfer"
                        | "forgetTransfer"
                        | "inputStart"
                        | "displaySet"
                )
            )
        {
            ensure!(!closing(), "托盘正在退出，请稍后重试");
        }
        if request["op"] == "snapshot" {
            let mut model = snapshot::read(&self.root, &self.home)?;
            model["standalone"] = self.standalone.into();
            model["inputShare"] = self.input.snapshot(&self.root, self.standalone);
            if model["inputShare"]["followDisplay"] == true {
                model["displayLink"] = crate::display::snapshot(&self.root);
            }
            if !self.tasks.is_empty() {
                let rows = model["tasks"].as_array_mut().context("任务列表无效")?;
                merge_tasks(rows, &self.tasks);
            }
            self.send_view(json!({"id":id,"result":model}))
        } else {
            ensure!(
                !self.standalone
                    || matches!(
                        request["op"].as_str(),
                        Some("pause" | "cancel" | "resume" | "openReceived" | "inbox")
                    ),
                "请从托盘管理设备"
            );
            if matches!(
                request["op"].as_str(),
                Some("inputStart" | "inputStop" | "displaySet")
            ) {
                ensure!(
                    self.view
                        .as_ref()
                        .is_some_and(|v| v.id == session && v.socket.is_some()),
                    "请从已连接的管理窗口操作"
                );
                if request["op"] == "displaySet" {
                    ensure!(
                        crate::kvm::follows_display(&self.root),
                        "请先启用显示器联动"
                    );
                    crate::display::calibrate(&self.root, &request)?;
                } else if request["op"] == "inputStart" {
                    self.input.start(
                        &self.root,
                        request["deviceId"].as_str().context("请选择已配对设备")?,
                        request["retry"] == true,
                    )?;
                } else {
                    self.input.disable(&self.root)?;
                }
                return self.send_view(json!({"id":id,"result":null}));
            }
            ensure!(
                matches!(
                    request["op"].as_str(),
                    Some(
                        "auto"
                            | "enable"
                            | "reconnect"
                            | "aliases"
                            | "sshList"
                            | "sshSave"
                            | "sshRemove"
                            | "sshCheck"
                            | "sshEnroll"
                            | "sshServerStatus"
                            | "sshServerInstall"
                            | "sshMountStatus"
                            | "sshMountInspect"
                            | "sshMount"
                            | "sshRemount"
                            | "sshMountForget"
                            | "sshUnmount"
                            | "sshMountOpen"
                            | "resolve"
                            | "probe"
                            | "inspectInbox"
                            | "browse"
                            | "remote"
                            | "save"
                            | "trust"
                            | "inbox"
                            | "openReceived"
                            | "cancel"
                            | "pause"
                            | "resume"
                            | "recoverTransfer"
                            | "forgetTransfer"
                            | "pairBegin"
                            | "pairStart"
                            | "pairStatus"
                            | "pairConfirm"
                            | "pairCancel"
                            | "remove"
                            | "unpair"
                            | "activate"
                            | "send"
                    )
                ),
                "未知操作"
            );
            ensure!(self.pending.len() < 32, "请等待当前操作完成");
            self.operation(session, request)?;
            self.pending.insert((session, id));
            Ok(())
        }
    }

    fn handle(&mut self, event: Event) -> Result<()> {
        let current = self.view.as_ref().map(|v| v.id);
        let worker = self.worker.as_ref().map(|w| w.id);
        match event {
            Event::Open(action) => self.show(action)?,
            Event::Menu(request) if request["op"] == "inputStop" && !self.standalone => {
                self.input.disable(&self.root)?;
            }
            Event::Menu(mut request) => {
                if request["op"] == "quit" && current.is_some() {
                    request["checkWindow"] = json!(true);
                }
                self.operation(0, request)?;
            }
            Event::Connected(id, socket) if current == Some(id) => {
                self.view.as_mut().unwrap().socket = Some(socket);
            }
            Event::Request(session, request) if current == Some(session) => {
                if request["op"] == "quit-refused" {
                    if self.view.as_mut().unwrap().quit_requested.take().is_some() {
                        refuse_quit("远程文件传输或磁盘清理仍在进行，请完成后再退出")?;
                    }
                    return Ok(());
                }
                let id = request["id"].clone();
                if let Err(err) = self.request(session, request) {
                    self.send_view(json!({"id":id,"error":err.to_string()}))?;
                }
                if let Some(page) = self.view.as_mut().unwrap().queued.take() {
                    self.send_view(json!({"event":"open","page":page}))?;
                }
            }
            Event::Closed(id) if current == Some(id) => {
                let view = self.view.as_ref().unwrap();
                if view.socket.is_none() {
                    notify("界面连接失败，请重新打开 LANHub");
                }
                let quit = view
                    .quit_requested
                    .is_some_and(|at| at.elapsed() < HANDSHAKE);
                self.close_view()?;
                if quit {
                    // Recheck the worker in case another transfer started
                    // while the desktop was deciding whether to close.
                    self.operation(0, json!({"op":"quit"}))?;
                }
            }
            Event::Worker(id, msg) if worker == Some(id) => match msg["event"].as_str() {
                Some("request-close") => {
                    if let Some(view) = self.view.as_mut() {
                        if let Some(socket) = view.socket.as_mut() {
                            write(socket, &msg)?;
                            view.quit_requested = Some(Instant::now());
                        } else {
                            refuse_quit("窗口正在启动，请稍后退出")?;
                        }
                    } else {
                        self.operation(0, json!({"op":"quit"}))?;
                    }
                }
                Some("idle") if msg["_seq"].as_u64() == Some(self.sequence) => {
                    self.worker = None;
                }
                Some("tasks") => self.tasks = msg["tasks"].as_array().cloned().unwrap_or_default(),
                Some("show") if !self.standalone => {
                    self.show(msg["page"].as_str().unwrap_or("devices").into())?
                }
                Some("notify") if self.standalone => {
                    if self.tasks.is_empty() && msg["error"] == true {
                        self.tasks.push(json!({"target":"LANHub","direction":"out","progress":0,"state":"失败","detail":msg["message"]}));
                    }
                }
                Some("notify") => notify(msg["message"].as_str().unwrap_or("LANHub")),
                None => {
                    if let (Some(session), Some(number)) =
                        (msg["_session"].as_u64(), msg["id"].as_i64())
                        && current == Some(session)
                        && self.pending.remove(&(session, number))
                    {
                        self.send_view(msg)?;
                    }
                }
                _ => {}
            },
            Event::Ended(id) if worker == Some(id) => {
                if !self.standalone {
                    let _ = fs::remove_file("tray.closing");
                }
                self.worker = None;
                self.tasks.clear();
                let requests = std::mem::take(&mut self.pending);
                for (_, number) in requests {
                    self.send_view(
                        json!({"id":number,"error":"后台操作意外结束，请核对操作结果"}),
                    )?;
                }
                notify("LANHub 后台操作意外结束");
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharing_requires_an_authenticated_non_standalone_view() {
        for standalone in [false, true] {
            let (tx, _rx) = mpsc::sync_channel(1);
            let mut service = Service::new(PathBuf::new(), PathBuf::new(), tx, standalone);
            for op in ["inputStart", "inputStop", "displaySet", "inputExec"] {
                assert!(service.request(7, json!({"id":1, "op":op})).is_err());
            }
            assert!(service.worker.is_none() && !service.input.enabled());
        }
    }

    #[test]
    fn only_live_rows_hide_their_own_checkpoint() {
        let mut rows = vec![
            json!({"recoveryId":"a"}),
            json!({"recoveryId":"b"}),
            json!({"id":"receipt"}),
        ];
        let current = [
            json!({"index":0,"state":"已暂停","recoveryId":"a"}),
            json!({"index":1,"state":"失败","recoveryId":"b"}),
        ];
        merge_tasks(&mut rows, &current);
        assert_eq!(&rows[..2], &current);
        assert_eq!(
            &rows[2..],
            &[json!({"recoveryId":"b"}), json!({"id":"receipt"})]
        );
    }

    #[test]
    fn full_bridge_reports_backpressure_to_the_outbox() {
        let (tx, rx) = mpsc::sync_channel(1);
        let bridge = Bridge(tx);
        let files = ["sample".to_owned()];
        assert!(bridge.send_files("first", &files));
        assert!(!bridge.send_files("second", &files));
        assert!(
            matches!(rx.try_recv(), Ok(Event::Menu(request)) if request["deviceId"] == "first" && request["paths"][0] == "sample")
        );
        assert!(bridge.send_files("second", &files));
        assert!(
            matches!(rx.try_recv(), Ok(Event::Menu(request)) if request["deviceId"] == "second")
        );
        drop(rx);
    }

    #[test]
    fn slow_first_request_still_requires_the_launch_token() -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        let (tx, rx) = mpsc::sync_channel(4);
        let reader = thread::spawn(move || receive(listener, "session".into(), 7, &tx));
        let mut other = TcpStream::connect(address)?;
        write(
            &mut other,
            &json!({"token":"invalid","op":"snapshot","id":4}),
        )?;
        drop(other);
        let mut client = TcpStream::connect(address)?;
        thread::sleep(Duration::from_millis(850));
        write(
            &mut client,
            &json!({"token":"session","op":"snapshot","id":9}),
        )?;
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2))?,
            Event::Connected(7, _)
        ));
        assert!(
            matches!(rx.recv_timeout(Duration::from_secs(2))?, Event::Request(7, request)
            if request["id"] == 9 && request.get("token").is_none())
        );
        drop(client);
        assert!(reader.join().unwrap().is_err());
        Ok(())
    }
}
