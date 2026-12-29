use super::*;
use input_event::{KeyboardEvent as K, PointerEvent as P};
use tokio::sync::mpsc;

/// Verify the native thread can start, acknowledge release and exit on a
/// logged-in Windows desktop. No capture target, input stream or network.
#[cfg(windows)]
#[test]
#[ignore = "requires an interactive Windows desktop"]
fn idle_windows_desktop_lifetime() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, async {
        for _ in 0..2 {
            let mut desk = Desktop::new().await.unwrap();
            desk.set_mode(&Focus::new(WINDOWS, true)).await.unwrap();
            assert!(!desk.registered);
            desk.stop().await;
        }
    });
}

#[tokio::test]
async fn display_shortcut_must_finish_locally_before_capture() {
    let mut chord = [true, true, false].into_iter();
    await_release(|| chord.next().unwrap(), Duration::from_secs(2))
        .await
        .unwrap();
    assert!(chord.next().is_none());
    assert!(
        await_release(|| true, Duration::from_millis(15))
            .await
            .is_err()
    );
}

#[test]
fn simultaneous_switches_converge() {
    for linked in [false, true] {
        let mut a = Focus::new(MAC, linked);
        let mut b = Focus::new(WINDOWS, linked);
        let x = a.next().unwrap();
        let y = b.next().unwrap();
        assert!(a.apply(x, WINDOWS, true).unwrap());
        assert!(b.apply(y, MAC, true).unwrap());
        assert!(!b.apply(x, WINDOWS, false).unwrap());
        assert!(a.apply(y, MAC, false).unwrap());
        assert!(a.accepts(y));
        assert!(!a.accepts(x));
        assert_eq!(b.mode, Mode::Sending);
        assert_eq!(a.next().unwrap(), 4);
    }
}
#[test]
fn no_unrequested_edge_capture_or_generation_jumps() {
    let mut a = Focus::new(MAC, false);
    assert!(a.apply(3, WINDOWS, false).is_err());
    assert!(a.apply(5, MAC, false).is_err());
    assert!(a.apply(2, MAC, false).is_err());
    assert!(a.apply(3, MAC, false).unwrap());
    assert!(a.accepts(3));
    assert!(a.apply(4, 0, true).unwrap());
    assert!(!a.accepts(3));
}

struct TestDesk {
    actions: mpsc::Receiver<Action>,
    reports: mpsc::Sender<Report>,
}
#[derive(Debug, PartialEq)]
enum Report {
    Mode(Mode),
    Event(Event),
}
impl Endpoint for TestDesk {
    async fn set_mode(&mut self, f: &Focus) -> Result<()> {
        self.reports.send(Report::Mode(f.mode)).await.unwrap();
        Ok(())
    }
    async fn apply(&mut self, e: Event) -> Result<()> {
        self.reports.send(Report::Event(e)).await.unwrap();
        Ok(())
    }
    async fn next(&mut self) -> Result<Action> {
        self.actions
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("complete"))
    }
}
struct TestUser {
    tx: mpsc::Sender<Action>,
    rx: mpsc::Receiver<Report>,
}
fn fixture() -> (TestDesk, TestUser) {
    let (tx, actions) = mpsc::channel(10);
    let (reports, rx) = mpsc::channel(10);
    (TestDesk { actions, reports }, TestUser { tx, rx })
}
fn inputs() -> [Event; 6] {
    [
        Event::Pointer(P::Motion {
            time: 1,
            dx: 18.,
            dy: -12.,
        }),
        Event::Pointer(P::Button {
            time: 2,
            button: 272,
            state: 1,
        }),
        Event::Pointer(P::Button {
            time: 3,
            button: 272,
            state: 0,
        }),
        Event::Pointer(P::AxisDiscrete120 {
            axis: 0,
            value: 120,
        }),
        Event::Keyboard(K::Key {
            time: 4,
            key: 30,
            state: 1,
        }),
        Event::Keyboard(K::Key {
            time: 5,
            key: 30,
            state: 0,
        }),
    ]
}
impl TestUser {
    async fn expect(&mut self, what: Report) {
        assert_eq!(self.rx.recv().await, Some(what));
    }
    async fn control(&mut self, seat: u8) {
        self.tx.send(Action::Select(seat)).await.unwrap();
    }
    async fn send(&mut self) {
        self.expect(Report::Mode(Mode::Sending)).await;
        for e in inputs() {
            self.tx.send(Action::Input(e)).await.unwrap();
        }
    }
    async fn receive(&mut self) {
        self.expect(Report::Mode(Mode::Receiving)).await;
        for e in inputs() {
            self.expect(Report::Event(e)).await;
        }
    }
    async fn scenario(&mut self, seat: u8, linked: bool) {
        self.expect(Report::Mode(Mode::Ready)).await;
        if seat == MAC {
            if linked {
                self.control(WINDOWS).await;
            } else {
                self.tx.send(Action::Edge).await.unwrap();
            }
            self.send().await;
            self.expect(Report::Mode(Mode::Ready)).await;
            self.receive().await;
            self.control(0).await;
            self.expect(Report::Mode(Mode::Ready)).await;
        } else {
            self.receive().await;
            self.control(0).await;
            self.expect(Report::Mode(Mode::Ready)).await;
            if linked {
                self.control(MAC).await;
            } else {
                self.tx.send(Action::Edge).await.unwrap();
            }
            self.send().await;
            self.expect(Report::Mode(Mode::Ready)).await;
        }
    }
}

async fn simulate(mut socket: impl AsyncRead + AsyncWrite + Unpin, seat: u8, linked: bool) {
    hello(&mut socket, seat, linked).await.unwrap();
    // Exercise the production handshake with synthetic monitor records.
    let mut nonce = [0; 16];
    getrandom::getrandom(&mut nonce).unwrap();
    let root = std::env::temp_dir().join(format!("lanhub-panel-{:x}", u128::from_le_bytes(nonce)));
    fs::create_dir(&root).unwrap();
    if linked {
        let record = if seat == MAC {
            "LAB dp1 edid"
        } else {
            "LAB hdmi unknown"
        };
        fs::write(root.join("input-lg-local"), record).unwrap();
        if seat == WINDOWS {
            fs::write(root.join("input-lg-override"), "LAB hdmi1").unwrap();
        }
    }
    let panel = linked.then(|| crate::display::Panel::local(&root));
    assert_eq!(
        link::negotiate(&mut socket, &root, panel.as_ref(), true)
            .await
            .unwrap(),
        link::Gate::Ready
    );
    if linked {
        assert_eq!(
            fs::read_to_string(root.join("input-lg-peer"))
                .unwrap()
                .trim(),
            if seat == MAC {
                "LAB hdmi1 manual"
            } else {
                "LAB dp1 edid"
            }
        );
    } else {
        assert!(!root.join("input-lg-peer").exists());
    }
    fs::remove_dir_all(root).unwrap();
    let (mut d, mut u) = fixture();
    let mut stream = std::pin::pin!(session(
        socket,
        "127.0.0.1".parse().unwrap(),
        Focus::new(seat, linked),
        &mut d,
        false
    ));
    tokio::select! {
        result=&mut stream => panic!("early exit {result:?}"),
        _=u.scenario(seat,linked)=>()
    }
    // Keep the link up while the other endpoint reads its last mode change.
    tokio::select! { _=&mut stream=>(),_=sleep(Duration::from_millis(150))=>() }
}

#[tokio::test]
async fn both_keyboards_and_mice_in_both_modes() {
    for linked in [true, false] {
        let (a, b) = tokio::io::duplex(512);
        timeout(Duration::from_secs(3), async {
            tokio::join!(simulate(a, MAC, linked), simulate(b, WINDOWS, linked));
        })
        .await
        .unwrap();
    }
}
#[tokio::test]
async fn incompatible_modes_fail_before_capture() {
    let (mut a, mut b) = tokio::io::duplex(128);
    let (a, b) = tokio::join!(hello(&mut a, MAC, true), hello(&mut b, WINDOWS, false));
    assert!(a.is_err() && b.is_err());
}

/// Run one copy on each real host with isolated test certificates and no native input.
#[tokio::test]
#[ignore = "requires a second synthetic peer and a private test profile"]
async fn two_host_transport() {
    let root = std::env::var("LANHUB_TEST_PROFILE").unwrap();
    let root = Path::new(&root);
    let address = std::env::var("LANHUB_TEST_ADDRESS")
        .unwrap()
        .parse()
        .unwrap();
    let mode = std::env::var("LANHUB_TEST_ROLE").unwrap();
    let peer = CertificateDer::from(fs::read(root.join("peer.der")).unwrap());
    let role = Role::load(root, &mode, address, &peer, Some(ALPN))
        .await
        .unwrap();
    timeout(Duration::from_secs(35), async {
        for _ in 0..2 {
            let socket = loop {
                if let Ok(socket) = role.open(&peer).await {
                    break socket;
                }
                sleep(Duration::from_millis(250)).await;
            };
            assert_eq!(socket.get_ref().1.alpn_protocol(), Some(ALPN));
            simulate(socket, if mode == "listen" { MAC } else { WINDOWS }, true).await;
        }
    })
    .await
    .unwrap();
}
