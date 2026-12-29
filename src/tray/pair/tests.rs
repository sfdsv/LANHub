//! Synthetic certificates, private loopback endpoints and no writes to a user profile.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};

fn certificate(name: &str) -> Vec<u8> {
    rcgen::generate_simple_self_signed(vec![name.into()])
        .unwrap()
        .cert
        .der()
        .to_vec()
}

fn waiting(listener: Option<TcpListener>, address: SocketAddrV4, pin: &str, der: &[u8]) -> Pairing {
    let hosting = listener.is_some();
    let name = if hosting { "主机" } else { "客机" };
    let attempt = Attempt {
        listener,
        address,
        name: name.into(),
        certificate: der.to_vec(),
        pin: pin.into(),
    };
    Pairing(Some(Session {
        key: name.into(),
        hosting,
        selected: Some(json!({"id":name})),
        stage: "waiting",
        address: address.ip().to_string(),
        pin: if hosting { pin.into() } else { String::new() },
        listener: None,
        discoverable: false,
        running: Some(Running::launch(attempt, Instant::now() + Duration::from_secs(6)).unwrap()),
        name: String::new(),
        code: String::new(),
        fingerprint: String::new(),
    }))
}

fn attempts(pin: &str, host: &[u8], client: &[u8]) -> (Pairing, Pairing) {
    let listener = listen(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        unreachable!()
    };
    (
        waiting(Some(listener), address, "006024", host),
        waiting(None, address, pin, client),
    )
}

fn request(pair: &mut Pairing, op: &str) -> (Value, Option<Paired>) {
    let command = json!({"op":op, "session":pair.0.as_ref().unwrap().key});
    pair.request(&command, &Value::Null).unwrap()
}

fn advance(pair: &mut Pairing, stage: &str) -> (Value, Option<Paired>) {
    let limit = Instant::now() + Duration::from_secs(7);
    while Instant::now() < limit {
        let (view, paired) = request(pair, "pairStatus");
        if view["stage"] == stage {
            return (view, paired);
        }
        assert_ne!(view["stage"], "error", "{}", view["error"]);
        assert!(paired.is_none());
        thread::sleep(Duration::from_millis(8));
    }
    panic!("timed out waiting for {stage}");
}

#[test]
fn both_sides_must_match_and_approve_once() {
    let a = certificate("lanclip.local");
    let b = certificate("lanclip.local");
    let (mut host, mut client) = attempts("006024", &a, &b);
    let (left, _) = advance(&mut host, "verify");
    let (right, _) = advance(&mut client, "verify");
    assert_eq!(left["code"], right["code"]);
    assert_eq!(left["code"].as_str().unwrap().len(), 12);
    assert_eq!(left["fingerprint"].as_str().unwrap().len(), 64);
    assert_eq!(left["name"], "客机");
    assert_eq!(left["pin"], "");
    assert!(!left.to_string().contains(&STANDARD.encode(&b)));
    let (view, paired) = request(&mut host, "pairConfirm");
    assert_eq!(view["stage"], "confirmed");
    assert!(paired.is_none());
    let (_, paired) = request(&mut client, "pairConfirm");
    let client_peer = paired.unwrap_or_else(|| advance(&mut client, "done").1.unwrap());
    let host_peer = advance(&mut host, "done").1.unwrap();
    assert!(host_peer.hosting && !client_peer.hosting);
    assert_eq!(host_peer.ip, "127.0.0.1");
    assert_eq!(host_peer.address, "127.0.0.1");
    assert_eq!(client_peer.name, "主机");
    assert_eq!(host_peer.cert, STANDARD.encode(&b));
    assert_eq!(client_peer.cert, STANDARD.encode(&a));
    assert_eq!(host_peer.selected.unwrap()["id"], "主机");
    assert!(!host.busy() && !client.busy());
    assert!(
        host.request(&json!({"op":"pairConfirm","session":"主机"}), &Value::Null)
            .is_err()
    );
}

#[test]
fn wrong_pin_wrong_san_and_own_identity_never_grant_trust() {
    let cert = certificate("lanclip.local");
    for (pin, other) in [
        ("006025", certificate("lanclip.local")),
        ("006024", certificate("unrelated.example")),
        ("006024", cert.clone()),
    ] {
        let (mut host, _client) = attempts(pin, &cert, &other);
        let (status, paired) = advance(&mut host, "error");
        assert!(paired.is_none());
        assert_eq!(status["pin"], "");
        assert!(!host.busy());
    }
}

#[test]
fn cancellation_drops_consent_and_expiry_releases_listener() {
    let (mut host, mut client) = attempts(
        "006024",
        &certificate("lanclip.local"),
        &certificate("lanclip.local"),
    );
    advance(&mut host, "verify");
    advance(&mut client, "verify");
    request(&mut host, "pairConfirm");
    assert!(
        client
            .request(&json!({"op":"pairCancel","session":"stale"}), &Value::Null)
            .is_err()
    );
    assert!(client.busy());
    request(&mut client, "pairCancel");
    assert!(!client.busy());
    assert!(advance(&mut host, "error").1.is_none());

    let listener = listen(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
        unreachable!()
    };
    let mut host = waiting(
        Some(listener),
        address,
        "003456",
        &certificate("lanclip.local"),
    );
    host.0.as_mut().unwrap().running.as_mut().unwrap().deadline = Instant::now();
    let (view, paired) = request(&mut host, "pairStatus");
    assert_eq!(view["stage"], "error");
    assert!(paired.is_none());
    // A concurrent test may have forked between bind and close. Its inherited
    // CLOEXEC descriptor is released on exec, typically within milliseconds.
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match listen(address) {
            Ok(_) => break,
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|err| err.kind() == std::io::ErrorKind::AddrInUse)
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("配对超时后仍无法复用端口: {e:#}"),
        }
    }
}
