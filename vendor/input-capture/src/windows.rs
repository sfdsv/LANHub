use async_trait::async_trait;
use core::task::{Context, Poll};
use event_thread::{ClientUpdate, EventThread};
use futures::Stream;
use std::pin::Pin;

use crate::{native_queue, CaptureCreationError};

use super::{Capture, CaptureError, CaptureEvent, Position};

mod display_util;
mod event_thread;

pub struct WindowsInputCapture {
    event_rx: native_queue::Events,
    event_thread: EventThread,
}

#[async_trait]
impl Capture for WindowsInputCapture {
    async fn select(&mut self, pos: Position) -> Result<(), CaptureError> {
        self.event_thread.apply(ClientUpdate::Select(pos))
    }

    async fn create(&mut self, pos: Position) -> Result<(), CaptureError> {
        self.event_thread.apply(ClientUpdate::Create(pos))
    }

    async fn destroy(&mut self, pos: Position) -> Result<(), CaptureError> {
        let (tx, rx) = native_queue::channel();
        self.event_thread.apply(ClientUpdate::Destroy(pos, tx))?;
        self.event_rx = rx;
        Ok(())
    }

    async fn release(&mut self) -> Result<(), CaptureError> {
        let (tx, rx) = native_queue::channel();
        self.event_thread.apply(ClientUpdate::Release(tx))?;
        self.event_rx = rx;
        Ok(())
    }

    async fn terminate(&mut self) -> Result<(), CaptureError> {
        Ok(())
    }
}

impl WindowsInputCapture {
    pub(crate) fn new() -> Result<Self, CaptureCreationError> {
        let (event_tx, event_rx) = native_queue::channel();
        let event_thread = EventThread::new(event_tx)?;
        Ok(Self {
            event_thread,
            event_rx,
        })
    }
}

impl Stream for WindowsInputCapture {
    type Item = Result<(Position, CaptureEvent), CaptureError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.event_rx.poll(cx)
    }
}
