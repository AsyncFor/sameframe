//! The worker creating and duplicating textures: `D3DKMTDuplicateHandle` blocks
//! until the guest answers, up to 5 s.

use std::sync::mpsc::{Sender, channel};

use anyhow::{Context, Result};
use sameframe_protocol::{RING, WindowId};
use windows::Win32::Graphics::Direct3D12::{D3D12_HEAP_FLAGS, ID3D12Device};
use windows::core::GUID;

use crate::events::{Event, Events};
use crate::share::Allocation;

#[derive(Clone, Copy)]
pub struct Request {
    pub window: WindowId,
    pub generation: u32,
    pub width: u32,
    pub height: u32,
}

pub struct Allocated {
    pub request: Request,
    /// Each texture with the token the guest claims it with.
    pub textures: Result<[(Allocation, u64); RING]>,
}

struct Device(ID3D12Device);

// SAFETY: D3D12 devices are free threaded.
unsafe impl Send for Device {}

pub struct Allocator {
    requests: Sender<Request>,
}

impl Allocator {
    pub fn spawn(
        device: ID3D12Device,
        heap_flags: D3D12_HEAP_FLAGS,
        vm: GUID,
        events: Events,
    ) -> Result<Self> {
        let (requests, queue) = channel::<Request>();
        let device = Device(device);
        std::thread::Builder::new()
            .name("alloc".into())
            .spawn(move || {
                let device = device;
                for request in queue {
                    let textures = allocate(&device.0, heap_flags, vm, request);
                    events.post(Event::Allocated(Allocated { request, textures }));
                }
            })
            .context("cannot start the allocation thread")?;
        Ok(Self { requests })
    }

    pub fn request(&self, request: Request) {
        // The thread only ends with the process.
        let _ = self.requests.send(request);
    }
}

fn allocate(
    device: &ID3D12Device,
    heap_flags: D3D12_HEAP_FLAGS,
    vm: GUID,
    request: Request,
) -> Result<[(Allocation, u64); RING]> {
    let mut textures = Vec::with_capacity(RING);
    for _ in 0..RING {
        let texture = Allocation::new(device, heap_flags, request.width, request.height)?;
        let token = texture.duplicate_into(vm)?;
        textures.push((texture, token));
    }
    textures.try_into().ok().context("one texture per slot")
}
