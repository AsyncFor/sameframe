//! Ticks once per composition frame while something waits for one: a frame
//! callback, or a replaced buffer that is still read by the system.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows::Win32::Foundation::WAIT_OBJECT_0;
use windows::Win32::Graphics::DirectComposition::DCompositionWaitForCompositorClock;
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
};

use crate::handle::OwnedHandle;

struct Signals {
    quit: OwnedHandle,
    armed: OwnedHandle,
    /// A tick was sent and not yet handled.
    pending: AtomicBool,
}

pub struct VSync {
    signals: Arc<Signals>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl VSync {
    /// `tick` runs on the ticker thread; [`VSync::handled`] allows the next one.
    pub fn spawn(interval: Duration, tick: impl Fn() + Send + 'static) -> Result<Self> {
        let event = || {
            // SAFETY: a manual reset event without a name.
            unsafe { CreateEventW(None, true, false, None) }
                .map(OwnedHandle)
                .context("cannot create an event")
        };
        let signals = Arc::new(Signals {
            quit: event()?,
            armed: event()?,
            pending: AtomicBool::new(false),
        });
        let shared = signals.clone();
        let thread = std::thread::Builder::new()
            .name("vsync".into())
            .spawn(move || run(&shared, interval, tick))
            .context("cannot start the vsync thread")?;
        Ok(Self {
            signals,
            thread: Some(thread),
        })
    }

    pub fn set_armed(&self, armed: bool) {
        // SAFETY: our own event.
        let _ = unsafe {
            if armed {
                SetEvent(self.signals.armed.0)
            } else {
                ResetEvent(self.signals.armed.0)
            }
        };
    }

    pub fn handled(&self) {
        self.signals.pending.store(false, Ordering::Release);
    }
}

impl Drop for VSync {
    fn drop(&mut self) {
        // SAFETY: our own event.
        let _ = unsafe { SetEvent(self.signals.quit.0) };
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(signals: &Signals, interval: Duration, tick: impl Fn()) {
    let quit = signals.quit.0;
    loop {
        // SAFETY: both events live as long as `signals`.
        let woke = unsafe { WaitForMultipleObjects(&[quit, signals.armed.0], false, INFINITE) };
        if woke == WAIT_OBJECT_0 {
            return;
        }
        let start = Instant::now();
        // SAFETY: as above.
        if unsafe { DCompositionWaitForCompositorClock(Some(&[quit]), 100) } == WAIT_OBJECT_0.0 {
            return;
        }
        // With the monitors off the wait returns at once; do not spin.
        let elapsed = start.elapsed();
        if elapsed < interval / 2 {
            std::thread::sleep(interval - elapsed);
        }
        if !signals.pending.swap(true, Ordering::AcqRel) {
            tick();
        }
    }
}
