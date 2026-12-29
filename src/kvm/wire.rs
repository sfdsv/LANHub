//! Fixed-size frames inside the dedicated authenticated stream. Every press /
//! release travels in order. Control generations discard input from old owners.
use anyhow::{Result, bail, ensure};
use input_event::{Event, KeyboardEvent as K, PointerEvent as P, scancode::Linux};
use lan_mouse_proto::{MAX_EVENT_SIZE, ProtoEvent};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) const ALPN: &[u8] = b"lanhub-input/1";
pub(super) const SIZE: usize = 5 + MAX_EVENT_SIZE;
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Frame {
    Focus(u32, u8),
    Input(u32, Event),
    Ping(u32),
    Pong(u32),
}

// Bound data before it reaches platform-specific APIs. Ignore event timestamps
// from the peer; both platforms inject at current desktop time.
pub(super) fn supported(ev: Event) -> bool {
    match ev {
        Event::Keyboard(K::Key { key, state, .. }) => state <= 1 && Linux::try_from(key).is_ok(),
        Event::Keyboard(K::Modifiers { .. }) => false, // both backends send explicit modifier keys
        Event::Pointer(P::Button { button, state, .. }) => {
            (0x110..=0x114).contains(&button) && state <= 1
        }
        Event::Pointer(P::Motion { dx, dy, .. }) => dx.abs() <= 32768. && dy.abs() <= 32768.,
        Event::Pointer(P::Axis { axis, value, .. }) => axis <= 1 && value.abs() <= 32768.,
        Event::Pointer(P::AxisDiscrete120 { axis, value }) => {
            axis <= 1 && value.unsigned_abs() <= 32768
        }
    }
}

impl Frame {
    fn encode(self) -> [u8; SIZE] {
        let mut b = [0; SIZE];
        let (kind, id) = match self {
            Self::Focus(id, target) => {
                b[5] = target;
                (1, id)
            }
            Self::Input(id, ev) => {
                let (payload, _) = ProtoEvent::Input(ev).into();
                b[5..].copy_from_slice(&payload);
                (2, id)
            }
            Self::Ping(id) => (3, id),
            Self::Pong(id) => (4, id),
        };
        b[0] = kind;
        b[1..5].copy_from_slice(&id.to_be_bytes());
        b
    }

    pub(super) fn decode(b: [u8; SIZE]) -> Result<Self> {
        let id = u32::from_be_bytes(b[1..5].try_into()?);
        let frame = match b[0] {
            1 if b[5] <= 2 && id >= 2 => Self::Focus(id, b[5]),
            2 if id >= 2 => {
                let payload: [u8; MAX_EVENT_SIZE] = b[5..].try_into()?;
                let ProtoEvent::Input(ev) = ProtoEvent::try_from(payload)? else {
                    bail!("invalid input")
                };
                ensure!(supported(ev));
                Self::Input(id, ev)
            }
            3 => Self::Ping(id),
            4 => Self::Pong(id),
            _ => bail!("invalid frame"),
        };
        ensure!(frame.encode() == b);
        Ok(frame)
    }
    pub(super) async fn send(self, w: &mut (impl AsyncWrite + Unpin)) -> Result<()> {
        tokio::time::timeout(Duration::from_millis(600), async {
            w.write_all(&self.encode()).await?;
            w.flush().await
        })
        .await??;
        Ok(())
    }
}

/// Safe to cancel between fragments: read() either consumes nothing or updates
/// the cursor. Do not select! on read_exact() for the live stream.
#[derive(Default)]
pub(super) struct Reader {
    buffer: [u8; SIZE],
    used: usize,
}
impl Reader {
    pub(super) async fn next(&mut self, s: &mut (impl AsyncRead + Unpin)) -> Result<Frame> {
        while self.used < SIZE {
            let n = s.read(&mut self.buffer[self.used..]).await?;
            ensure!(n != 0, "connection closed");
            self.used += n;
        }
        self.used = 0;
        Frame::decode(self.buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_invalid_frames() {
        assert!(Frame::decode([0; SIZE]).is_err());
        assert!(Frame::decode(Frame::Focus(2, 3).encode()).is_err());
        let bad = Event::Pointer(P::Motion {
            time: 0,
            dx: f64::NAN,
            dy: 1.,
        });
        assert!(Frame::decode(Frame::Input(3, bad).encode()).is_err());
        let mut bytes = Frame::Ping(10).encode();
        bytes[6] = 1;
        assert!(Frame::decode(bytes).is_err());
    }
    #[tokio::test]
    async fn partial_reads_preserve_input_order() {
        let (mut left, mut right) = tokio::io::duplex(256);
        let mut reader = Reader::default();
        let down = Frame::Input(
            4,
            Event::Keyboard(K::Key {
                time: 0,
                key: 29,
                state: 1,
            }),
        );
        let up = Frame::Input(
            4,
            Event::Keyboard(K::Key {
                time: 0,
                key: 29,
                state: 0,
            }),
        );
        let bytes = down.encode();
        left.write_all(&bytes[..6]).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), reader.next(&mut right))
                .await
                .is_err()
        );
        left.write_all(&bytes[6..]).await.unwrap();
        up.send(&mut left).await.unwrap();
        assert_eq!(reader.next(&mut right).await.unwrap(), down);
        assert_eq!(reader.next(&mut right).await.unwrap(), up);
    }
}
