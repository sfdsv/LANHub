//! A fixed-size exchange inside the mutually authenticated session. No input
//! frames or desktop backends until both endpoints report readiness.
use super::*;
use crate::display::Panel;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Gate {
    Ready,
    Local,
    Peer,
    Display,
}

async fn exchange(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    access: bool,
    offer: [u8; 18],
) -> Result<(bool, [u8; 18])> {
    socket.write_u8(u8::from(access)).await?;
    socket.write_all(&offer).await?;
    socket.flush().await?;
    let ready = socket.read_u8().await?;
    ensure!(ready <= 1);
    let mut reply = [0u8; 18];
    socket.read_exact(&mut reply).await?;
    Ok((ready == 1, reply))
}

pub(super) async fn negotiate(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    root: &Path,
    local: Option<&Panel>,
    access: bool,
) -> Result<Gate> {
    let (peer, offer) =
        exchange(socket, access, local.map(Panel::offer).unwrap_or_default()).await?;
    let mapped = match local {
        Some(panel) => panel.accept(root, offer)?,
        None => {
            ensure!(offer == [0; 18]);
            true
        }
    };
    // A failed local write or malformed remote offer must prevent a one-sided
    // transition into the active protocol.
    socket.write_u8(u8::from(mapped)).await?;
    socket.flush().await?;
    let remote = socket.read_u8().await?;
    ensure!(remote <= 1);
    Ok(if !access {
        Gate::Local
    } else if !peer {
        Gate::Peer
    } else if !mapped || remote == 0 {
        Gate::Display
    } else {
        Gate::Ready
    })
}

pub(super) async fn changed(panel: Option<&Panel>) {
    if let Some(panel) = panel {
        loop {
            sleep(Duration::from_secs(1)).await;
            if &Panel::local(Path::new(".")) != panel {
                return;
            }
        }
    }
    std::future::pending().await
}

// Only a zero heartbeat is legal in standby. EOF wakes the peer immediately
// when the owner quits, retries a permission check or changes connections.
pub(super) async fn standby(mut s: impl AsyncRead + AsyncWrite + Unpin) -> Result<()> {
    loop {
        timeout(Duration::from_secs(5), async {
            s.write_u8(0).await?;
            s.flush().await?;
            ensure!(s.read_u8().await? == 0);
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn permission_blocks_both_desktops_and_no_input_in_standby() {
        let mut random = [0; 8];
        getrandom::getrandom(&mut random).unwrap();
        let dir =
            std::env::temp_dir().join(format!("lanhub-link-{:x}", u64::from_le_bytes(random)));
        let mac = dir.join("mac");
        let win = dir.join("win");
        fs::create_dir_all(&mac).unwrap();
        fs::create_dir_all(&win).unwrap();
        fs::write(mac.join("input-lg-local"), "PX dp1 edid").unwrap();
        for (record, allowed, expected) in [
            ("PX hdmi1 manual", true, (Gate::Display, Gate::Display)),
            ("PX hdmi unknown", true, (Gate::Display, Gate::Display)),
            ("PY hdmi1 edid", true, (Gate::Display, Gate::Display)),
            ("PX dp1 edid", true, (Gate::Display, Gate::Display)),
            ("PX hdmi1 edid", false, (Gate::Local, Gate::Peer)),
            ("PX hdmi2 edid", true, (Gate::Ready, Gate::Ready)),
        ] {
            fs::write(win.join("input-lg-local"), record).unwrap();
            let (mut a, mut b) = tokio::io::duplex(64);
            let (x, y) = (Panel::local(&mac), Panel::local(&win));
            let (x, y) = tokio::join!(
                negotiate(&mut a, &mac, Some(&x), allowed),
                negotiate(&mut b, &win, Some(&y), true)
            );
            assert_eq!((x.unwrap(), y.unwrap()), expected);
            if !allowed {
                assert_eq!(
                    fs::read_to_string(win.join("input-lg-peer")).unwrap(),
                    "PX dp1 edid\n"
                );
            }
        }
        fs::remove_dir_all(dir).unwrap();
        let (mut a, b) = tokio::io::duplex(64);
        a.write_u8(1).await.unwrap();
        assert!(standby(b).await.is_err());
    }
}
