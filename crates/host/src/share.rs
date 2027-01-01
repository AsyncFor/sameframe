//! Shared textures: created with D3D12, duplicated into the WSL VM and opened in D3D11.

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{GENERIC_ALL, HANDLE, NTSTATUS};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAGS, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS, D3D12_RESOURCE_STATE_COMMON, ID3D12Device,
    ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, PCWSTR, s, w};

use crate::d3d::Gpu;
use crate::handle::OwnedHandle;

pub const MAX_SIZE: u32 = 16384;

/// A D3D12 texture and its NT handle, before any device opened it.
pub struct Allocation {
    resource: ID3D12Resource,
    handle: OwnedHandle,
}

// SAFETY: D3D12 devices and resources are free threaded.
unsafe impl Send for Allocation {}

impl Allocation {
    pub fn new(
        device: &ID3D12Device,
        heap_flags: D3D12_HEAP_FLAGS,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        if !(1..=MAX_SIZE).contains(&width) || !(1..=MAX_SIZE).contains(&height) {
            bail!("texture size {width}x{height} is out of range");
        }
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: width.into(),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
                | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
            ..Default::default()
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: the descriptions live through the call.
        unsafe {
            device.CreateCommittedResource(
                &heap,
                heap_flags,
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            )
        }
        .with_context(|| format!("cannot create a shared {width}x{height} texture"))?;
        let resource = resource.context("CreateCommittedResource returned no resource")?;
        // SAFETY: the resource was created shareable.
        let handle =
            unsafe { device.CreateSharedHandle(&resource, None, GENERIC_ALL.0, PCWSTR::null()) }
                .context("CreateSharedHandle failed")?;
        Ok(Self {
            resource,
            handle: OwnedHandle(handle),
        })
    }

    /// Copies the handle into the VM and returns the token the guest claims it with.
    /// Blocks until the guest answers, up to 5 s.
    pub fn duplicate_into(&self, vm: GUID) -> Result<u64> {
        duplicate(self.handle.0, vm)
    }

    pub fn open(self, gpu: &Gpu) -> Result<Buffer> {
        // SAFETY: the handle names a live resource of the same adapter.
        let texture = unsafe { gpu.d3d11.OpenSharedResource1(self.handle.0) }
            .context("OpenSharedResource1 failed")?;
        Ok(Buffer {
            texture,
            _resource: self.resource,
            _handle: self.handle,
        })
    }
}

/// A shared texture opened for presentation. The NT handle stays open as long as it lives.
pub struct Buffer {
    pub texture: ID3D11Texture2D,
    _resource: ID3D12Resource,
    _handle: OwnedHandle,
}

/// `D3DKMT_DUPLICATEHANDLE`; not in the SDK headers.
#[repr(C)]
struct DuplicateArgs {
    object: HANDLE,
    vm: GUID,
    target_process: HANDLE,
    out: HANDLE,
    desired_access: u32,
    flags: u32,
}

const _: () = assert!(size_of::<DuplicateArgs>() == 0x30);

type DuplicateFn = unsafe extern "system" fn(*mut DuplicateArgs) -> NTSTATUS;

fn duplicate(handle: HANDLE, vm: GUID) -> Result<u64> {
    // SAFETY: gdi32 is a system library that stays loaded.
    let address =
        unsafe { GetProcAddress(LoadLibraryW(w!("gdi32.dll"))?, s!("D3DKMTDuplicateHandle")) }
            .context("this Windows has no D3DKMTDuplicateHandle")?;
    // SAFETY: the export takes one D3DKMT_DUPLICATEHANDLE pointer.
    let function: DuplicateFn = unsafe { std::mem::transmute(address) };
    let mut args = DuplicateArgs {
        object: handle,
        vm,
        target_process: HANDLE::default(),
        out: HANDLE::default(),
        desired_access: 0,
        flags: 1,
    };
    // SAFETY: args is a valid D3DKMT_DUPLICATEHANDLE.
    let status = unsafe { function(&mut args) };
    if status.0 != 0 {
        bail!("D3DKMTDuplicateHandle failed with {:#010x}", status.0);
    }
    Ok(args.out.0 as u64)
}
