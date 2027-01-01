//! Waits for GPU work off the event loop: there is no fence the host could wait on,
//! so a frame is only presented once the guest saw it finish.

use std::sync::mpsc;

use anyhow::{Context, Result};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::reexports::calloop::channel;

/// Returns each payload on the channel once its sync point is reached, in order.
pub struct Waiter<T> {
    jobs: mpsc::Sender<(SyncPoint, T)>,
}

impl<T: Send + 'static> Waiter<T> {
    pub fn spawn() -> Result<(Self, channel::Channel<T>)> {
        let (jobs, queue) = mpsc::channel::<(SyncPoint, T)>();
        let (done, finished) = channel::channel();
        std::thread::Builder::new()
            .name("fence".into())
            .spawn(move || {
                for (sync, payload) in queue {
                    if sync.wait().is_err() {
                        tracing::warn!("waiting for the GPU was interrupted");
                    }
                    if done.send(payload).is_err() {
                        break;
                    }
                }
            })
            .context("cannot start the fence thread")?;
        Ok((Self { jobs }, finished))
    }

    pub fn wait(&self, sync: SyncPoint, payload: T) {
        // The thread only ends when the event loop is gone.
        let _ = self.jobs.send((sync, payload));
    }
}
