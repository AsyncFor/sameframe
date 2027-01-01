//! A window's presentation swapchain and its generations of shared textures.

use anyhow::{Context, Result};
use sameframe_protocol::RING;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::CompositionSwapchain::IPresentationBuffer;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use crate::d3d::Gpu;
use crate::present::{self, Composition, Presenter};
use crate::share::{Allocation, Buffer};

struct Slot {
    buffer: Buffer,
    presentation: IPresentationBuffer,
    /// Presented and not yet reported back to the guest.
    busy: bool,
}

struct Generation {
    number: u32,
    slots: [Slot; RING],
}

pub struct Surface {
    presenter: Presenter,
    /// Oldest first. A new generation replaces the older ones with its first present.
    generations: Vec<Generation>,
    /// The last presented buffer, which stays busy until another one replaces it.
    shown: Option<(u32, usize)>,
}

impl Surface {
    pub fn new(gpu: &Gpu, composition: &Composition, window: HWND) -> Result<Self> {
        Ok(Self {
            presenter: Presenter::new(gpu, composition, window)?,
            generations: Vec::new(),
            shown: None,
        })
    }

    pub fn presenter(&self) -> &Presenter {
        &self.presenter
    }

    /// See [`Presenter::set_backdrop`].
    pub fn set_backdrop(
        &mut self,
        composition: &Composition,
        size: Option<(i32, i32)>,
        dark: bool,
    ) -> Result<()> {
        self.presenter.set_backdrop(composition, size, dark)
    }

    /// The newest generation, if any was added.
    pub fn latest_generation(&self) -> Option<u32> {
        self.generations.last().map(|g| g.number)
    }

    pub fn add_generation(
        &mut self,
        gpu: &Gpu,
        number: u32,
        textures: [Allocation; RING],
    ) -> Result<()> {
        let mut slots = Vec::with_capacity(RING);
        for texture in textures {
            let buffer = texture.open(gpu)?;
            let presentation = self.presenter.add_buffer(&buffer.texture)?;
            slots.push(Slot {
                buffer,
                presentation,
                busy: false,
            });
        }
        let slots = slots.try_into().ok().context("one slot per texture")?;
        self.generations.push(Generation { number, slots });
        Ok(())
    }

    /// `None` if the generation was already dropped or the index is out of range.
    pub fn texture(&self, generation: u32, index: u8) -> Option<&ID3D11Texture2D> {
        self.generations
            .iter()
            .find(|g| g.number == generation)?
            .slots
            .get(usize::from(index))
            .map(|slot| &slot.buffer.texture)
    }

    /// Shows the buffer. `Ok(false)` if it belongs to a dropped generation.
    pub fn present(
        &mut self,
        generation: u32,
        index: u8,
        width: u32,
        height: u32,
        opaque: bool,
    ) -> windows::core::Result<bool> {
        let Some(position) = self.generations.iter().position(|g| g.number == generation) else {
            return Ok(false);
        };
        let index = usize::from(index);
        let Some(slot) = self.generations[position].slots.get_mut(index) else {
            return Ok(false);
        };
        self.presenter
            .present(&slot.presentation, width, height, opaque)?;
        slot.busy = true;
        self.shown = Some((generation, index));
        self.generations.drain(..position);
        Ok(true)
    }

    /// Reports each replaced buffer the system no longer reads.
    pub fn collect_released(&mut self, mut released: impl FnMut(u32, u8)) {
        for generation in &mut self.generations {
            for (index, slot) in generation.slots.iter_mut().enumerate() {
                if slot.busy
                    && self.shown != Some((generation.number, index))
                    && present::is_available(&slot.presentation)
                {
                    slot.busy = false;
                    released(generation.number, index as u8);
                }
            }
        }
    }

    /// Whether a replaced buffer still waits for its release.
    pub fn awaits_release(&self) -> bool {
        self.generations.iter().any(|generation| {
            generation
                .slots
                .iter()
                .enumerate()
                .any(|(index, slot)| slot.busy && self.shown != Some((generation.number, index)))
        })
    }
}
