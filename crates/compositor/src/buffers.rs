//! The ring of host textures a window renders into.

use std::os::fd::OwnedFd;

use anyhow::{Context, Result};
use sameframe_protocol::RING;
use smithay::backend::allocator::dmabuf::Dmabuf;
use smithay::desktop::utils::OutputPresentationFeedback;

use crate::claim;
use crate::gfx;

pub struct HostBuffer {
    /// Kept for the buffer's lifetime: the renderer caches its EGLImage by identity.
    pub dmabuf: Dmabuf,
    /// Set from rendering until the host reports the buffer released.
    pub busy: bool,
    /// The ring's frame number of the last rendering into this buffer.
    drawn: Option<u64>,
    /// What the client wants to hear once the host shows the last rendering.
    pub feedback: Option<OutputPresentationFeedback>,
}

pub struct Ring {
    pub generation: u32,
    pub width: i32,
    pub height: i32,
    pub buffers: [HostBuffer; RING],
    /// Frames rendered into this ring.
    frames: u64,
}

impl Ring {
    pub fn import(
        device: &claim::Device,
        generation: u32,
        width: i32,
        height: i32,
        tokens: [u64; RING],
    ) -> Result<Self> {
        // Tokens expire after 10 s, so claim every one before anything can fail.
        let claimed = tokens.map(|token| device.claim(token));
        let mut buffers = Vec::with_capacity(RING);
        for fd in claimed {
            let fd: OwnedFd = fd.context("cannot claim a host texture")?;
            buffers.push(HostBuffer {
                dmabuf: gfx::dmabuf(fd, width, height)?,
                busy: false,
                drawn: None,
                feedback: None,
            });
        }
        let Ok(buffers) = buffers.try_into() else {
            unreachable!("one buffer per token");
        };
        Ok(Self {
            generation,
            width,
            height,
            buffers,
            frames: 0,
        })
    }

    /// The free buffer rendered longest ago.
    pub fn oldest_free(&self) -> Option<usize> {
        self.buffers
            .iter()
            .enumerate()
            .filter(|(_, buffer)| !buffer.busy)
            .min_by_key(|(_, buffer)| buffer.drawn)
            .map(|(index, _)| index)
    }

    /// Frames since the buffer was rendered, for damage tracking; 0 if never.
    pub fn age(&self, index: usize) -> usize {
        self.buffers[index]
            .drawn
            .map_or(0, |drawn| (self.frames - drawn) as usize)
    }

    /// Records a rendering into the buffer and marks it busy.
    pub fn drew(&mut self, index: usize) {
        let buffer = &mut self.buffers[index];
        buffer.busy = true;
        buffer.drawn = Some(self.frames);
        self.frames += 1;
    }

    pub fn release(&mut self, index: u8) {
        if let Some(buffer) = self.buffers.get_mut(usize::from(index)) {
            buffer.busy = false;
        }
    }
}
