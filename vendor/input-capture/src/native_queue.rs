//! Single-producer queue used by the Mac event tap and the Windows hook thread.
//! A new channel at each release separates old events from later captures.
use super::{CaptureError, CaptureEvent, Position};
use input_event::{Event, KeyboardEvent, PointerEvent};
use std::task::{Context, Poll};
use tokio::sync::mpsc;

const CAPACITY: usize = 128;
const RESERVED: usize = 32;
type Item = (Position, CaptureEvent);

#[derive(Debug)]
pub(crate) struct Publisher(Option<mpsc::Sender<Item>>);
pub(crate) struct Events(mpsc::Receiver<Item>);

pub(crate) fn channel() -> (Publisher, Events) {
    let (tx, rx) = mpsc::channel(CAPACITY);
    (Publisher(Some(tx)), Events(rx))
}

impl Publisher {
    // Never wait in an OS callback. Reserve room for all key and button
    // transitions. On overflow close the stream and release native capture,
    // so the peer releases held input instead of missing a key-up.
    #[must_use]
    pub(crate) fn push(&mut self, pos: Position, event: CaptureEvent) -> bool {
        let Some(tx) = &self.0 else { return false };
        let essential = matches!(
            event,
            CaptureEvent::Begin
                | CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key { .. }))
                | CaptureEvent::Input(Event::Pointer(PointerEvent::Button { .. }))
        );
        if !essential && !tx.is_closed() && tx.capacity() <= RESERVED {
            return true;
        }
        if tx.try_send((pos, event)).is_err() {
            self.fail();
            return false;
        }
        true
    }

    pub(crate) fn fail(&mut self) {
        self.0 = None;
    }
}

impl Events {
    pub(crate) fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Item, CaptureError>>> {
        // No other producer owns a sender. Closure has priority over buffered
        // events, even if the receiver was already full when capture failed.
        let next = self.0.poll_recv(cx);
        if self.0.is_closed() {
            return Poll::Ready(Some(Err(CaptureError::ActivationClosed)));
        }
        next.map(|item| item.map(Ok))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::task::noop_waker_ref;
    const POS: Position = Position::Right;
    const MOVE: CaptureEvent = CaptureEvent::Input(Event::Pointer(PointerEvent::Motion {
        time: 0,
        dx: 1.,
        dy: 0.,
    }));
    const UP: CaptureEvent = CaptureEvent::Input(Event::Keyboard(KeyboardEvent::Key {
        time: 0,
        key: 29,
        state: 0,
    }));
    const CLICK: CaptureEvent = CaptureEvent::Input(Event::Pointer(PointerEvent::Button {
        time: 0,
        button: 0x110,
        state: 0,
    }));

    #[test]
    fn motion_pressure_preserves_key_and_button_releases() {
        let (mut tx, mut rx) = channel();
        for _ in 0..(CAPACITY * 8) {
            assert!(tx.push(POS, MOVE));
        }
        assert!(tx.push(POS, UP));
        assert!(tx.push(POS, CLICK));
        for _ in 0..(CAPACITY - RESERVED) {
            assert_eq!(rx.0.try_recv().unwrap().1, MOVE);
        }
        assert_eq!(rx.0.try_recv().unwrap().1, UP);
        assert_eq!(rx.0.try_recv().unwrap().1, CLICK);
    }

    #[test]
    fn saturated_transitions_fail_before_replaying_backlog() {
        let (mut tx, mut rx) = channel();
        for _ in 0..CAPACITY {
            assert!(tx.push(POS, UP));
        }
        assert!(!tx.push(POS, CLICK));
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(matches!(
            rx.poll(&mut cx),
            Poll::Ready(Some(Err(CaptureError::ActivationClosed)))
        ));
    }

    #[test]
    fn replacing_queue_discards_pending_events() {
        let (mut tx, mut rx) = channel();
        assert!(tx.push(POS, UP));
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(!rx.0.is_empty());
        (tx, rx) = channel();
        assert!(rx.poll(&mut cx).is_pending());
        assert!(tx.push(POS, CaptureEvent::Begin));
        assert!(matches!(
            rx.poll(&mut cx),
            Poll::Ready(Some(Ok((POS, CaptureEvent::Begin))))
        ));
    }
}
