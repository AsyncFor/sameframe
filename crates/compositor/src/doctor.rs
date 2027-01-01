//! The guest half of `sameframe-host doctor --stage pixels|loop`: renders into host
//! textures without any Wayland client.

use anyhow::{Context, Result, bail};
use sameframe_protocol::{DOCTOR_FRAMES, ToGuest, ToHost, doctor_color};
use smithay::backend::renderer::Color32F;
use smithay::reexports::calloop::EventLoop;
use smithay::reexports::calloop::channel::Event;
use smithay::utils::{Rectangle, Size};

use crate::buffers::Ring;
use crate::claim;
use crate::fence::Waiter;
use crate::gfx::Gfx;
use crate::net::{self, Client, Link};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Renders one frame: red top half, blue bottom half.
    Pixels,
    /// Renders many frames and reallocates the buffers halfway.
    Loop,
}

const WINDOW: u32 = 0;

/// A finished rendering, ready to present.
struct Frame {
    generation: u32,
    index: u8,
    width: u32,
    height: u32,
}

struct Doctor {
    link: Link,
    gfx: Gfx,
    claim: claim::Device,
    stage: Stage,
    waiter: Waiter<Frame>,
    ring: Option<Ring>,
    /// The generation and size asked for and not yet received.
    pending: Option<(u32, i32, i32)>,
    rendering: bool,
    frames: u32,
    error: Option<anyhow::Error>,
}

impl Doctor {
    fn allocate(&mut self, generation: u32, size: i32) -> Result<()> {
        self.pending = Some((generation, size, size));
        self.link.send(&ToHost::AllocBuffers {
            window: WINDOW,
            generation,
            width: size as u32,
            height: size as u32,
        })
    }

    fn render(&mut self) -> Result<()> {
        let limit = match self.stage {
            Stage::Pixels => 1,
            Stage::Loop => DOCTOR_FRAMES,
        };
        if self.rendering || self.pending.is_some() || self.frames >= limit {
            return Ok(());
        }
        let Some(ring) = &mut self.ring else {
            return Ok(());
        };
        let Some(index) = ring.oldest_free() else {
            return Ok(());
        };
        let size = Size::from((ring.width, ring.height));
        let color = |[r, g, b]: [u8; 3]| {
            Color32F::new(
                f32::from(r) / 255.0,
                f32::from(g) / 255.0,
                f32::from(b) / 255.0,
                1.0,
            )
        };
        let full = Rectangle::from_size(size);
        let half = Size::from((ring.width, ring.height / 2));
        let halves = [
            (Rectangle::from_size(half), color([255, 0, 0])),
            (Rectangle::new((0, half.h).into(), half), color([0, 0, 255])),
        ];
        let sync = match self.stage {
            Stage::Pixels => self
                .gfx
                .clear(&mut ring.buffers[index].dmabuf, size, &halves)?,
            Stage::Loop => self.gfx.clear(
                &mut ring.buffers[index].dmabuf,
                size,
                &[(full, color(doctor_color(self.frames)))],
            )?,
        };
        ring.drew(index);
        self.rendering = true;
        self.waiter.wait(
            sync,
            Frame {
                generation: ring.generation,
                index: index as u8,
                width: ring.width as u32,
                height: ring.height as u32,
            },
        );
        Ok(())
    }

    fn finished(&mut self, frame: Frame) -> Result<()> {
        self.rendering = false;
        self.frames += 1;
        self.link.send(&ToHost::Present {
            window: WINDOW,
            generation: frame.generation,
            index: frame.index,
            width: frame.width,
            height: frame.height,
            configure_seq: 0,
            opaque: true,
        })?;
        if self.stage == Stage::Loop && self.frames == DOCTOR_FRAMES / 2 {
            self.allocate(2, 512)?;
        }
        self.render()
    }
}

impl Client for Doctor {
    fn link(&mut self) -> &mut Link {
        &mut self.link
    }

    fn message(&mut self, message: ToGuest) -> Result<()> {
        match message {
            ToGuest::Buffers {
                window: WINDOW,
                generation,
                tokens,
            } => {
                let (expected, width, height) =
                    self.pending.take().context("unexpected Buffers")?;
                if generation != expected {
                    bail!("got generation {generation}, asked for {expected}");
                }
                self.ring = Some(Ring::import(
                    &self.claim,
                    generation,
                    width,
                    height,
                    tokens,
                )?);
                self.render()
            }
            ToGuest::Released {
                window: WINDOW,
                generation,
                index,
            } => {
                if let Some(ring) = &mut self.ring
                    && ring.generation == generation
                {
                    ring.release(index);
                }
                self.render()
            }
            ToGuest::AllocFailed { .. } => bail!("the host could not allocate the textures"),
            message => bail!("unexpected message {message:?}"),
        }
    }

    fn fail(&mut self, error: anyhow::Error) {
        self.error = Some(error);
    }
}

pub fn run(link: Link, gfx: Gfx, claim: claim::Device, stage: Stage) -> Result<()> {
    let mut event_loop = EventLoop::<Doctor>::try_new()?;
    let handle = event_loop.handle();
    let signal = event_loop.get_signal();
    net::watch(&handle, signal.clone(), &link)?;
    let (waiter, finished) = Waiter::spawn()?;
    let stop = signal.clone();
    handle
        .insert_source(finished, move |event, _, doctor: &mut Doctor| {
            if let Event::Msg(frame) = event
                && let Err(error) = doctor.finished(frame)
            {
                doctor.fail(error);
                stop.stop();
            }
        })
        .map_err(|error| anyhow::anyhow!("cannot watch the fence thread: {error}"))?;

    let mut doctor = Doctor {
        link,
        gfx,
        claim,
        stage,
        waiter,
        ring: None,
        pending: None,
        rendering: false,
        frames: 0,
        error: None,
    };
    doctor.link.send(&ToHost::Create {
        window: WINDOW,
        popup: None,
    })?;
    doctor.allocate(1, 256)?;
    event_loop.run(None, &mut doctor, |_| {})?;
    doctor.error.map_or(Ok(()), Err)
}
