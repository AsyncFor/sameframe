//! What other threads hand to the UI thread.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use sameframe_protocol::ToHost;

use crate::alloc::Allocated;

pub enum Event {
    Message(ToHost),
    Allocated(Allocated),
    /// A window's presentation manager was lost and must be rebuilt.
    Lost(sameframe_protocol::WindowId),
    /// The guest connection ended; the reason, if it was not a clean close.
    Disconnected(Option<anyhow::Error>),
}

/// The sending side. Every post also wakes the receiver, which may be waiting on
/// its window messages.
#[derive(Clone)]
pub struct Events {
    sender: Sender<Event>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Events {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> (Self, Receiver<Event>) {
        let (sender, receiver) = channel();
        let events = Self {
            sender,
            wake: Arc::new(wake),
        };
        (events, receiver)
    }

    pub fn post(&self, event: Event) {
        // The receiver only goes away at exit.
        if self.sender.send(event).is_ok() {
            (self.wake)();
        }
    }
}
