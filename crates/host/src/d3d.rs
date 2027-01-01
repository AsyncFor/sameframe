//! The D3D12 device that owns the shared textures and the D3D11 device that presents them.

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
    D3D11_CREATE_DEVICE_SINGLETHREADED, D3D11_FEATURE_DATA_DISPLAYABLE, D3D11_FEATURE_DISPLAYABLE,
    D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device1, ID3D11DeviceContext,
};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_ALLOW_DISPLAY, D3D12_HEAP_FLAG_SHARED, D3D12_HEAP_FLAGS, D3D12CreateDevice,
    ID3D12Device,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory1,
};
use windows::core::Interface;

pub struct Gpu {
    pub d3d12: ID3D12Device,
    /// Single threaded: only the thread that created the [`Gpu`] may use it.
    pub d3d11: ID3D11Device1,
    pub context: ID3D11DeviceContext,
    /// For the shared textures: displayable where the driver can, so that
    /// Windows may scan them out without composing.
    pub heap_flags: D3D12_HEAP_FLAGS,
}

impl Gpu {
    /// `renderer` is the guest's `GL_RENDERER`, formatted `D3D12 (<adapter description>)` by
    /// Mesa; both sides must use that adapter. `None` takes the first hardware adapter.
    pub fn new(renderer: Option<&str>) -> Result<Self> {
        let adapter = adapter(renderer)?;
        let mut d3d12: Option<ID3D12Device> = None;
        // SAFETY: plain device creation; the out pointers are valid for the calls.
        unsafe { D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut d3d12) }
            .context("D3D12CreateDevice failed")?;
        let mut d3d11 = None;
        let mut context = None;
        // SAFETY: as above.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT
                    | D3D11_CREATE_DEVICE_SINGLETHREADED
                    | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d11),
                None,
                Some(&mut context),
            )
        }
        .context("D3D11CreateDevice failed")?;
        let d3d11: ID3D11Device1 = d3d11
            .context("D3D11CreateDevice returned no device")?
            .cast()
            .context("no ID3D11Device1")?;
        Ok(Self {
            d3d12: d3d12.context("D3D12CreateDevice returned no device")?,
            heap_flags: heap_flags(&d3d11),
            d3d11,
            context: context.context("D3D11CreateDevice returned no context")?,
        })
    }
}

fn heap_flags(device: &ID3D11Device1) -> D3D12_HEAP_FLAGS {
    let mut support = D3D11_FEATURE_DATA_DISPLAYABLE::default();
    // SAFETY: writes at most the structure passed. Fails on Windows without
    // displayable surfaces.
    let queried = unsafe {
        device.CheckFeatureSupport(
            D3D11_FEATURE_DISPLAYABLE,
            std::ptr::from_mut(&mut support).cast(),
            size_of_val(&support) as u32,
        )
    };
    if queried.is_ok() && support.DisplayableTexture.as_bool() {
        D3D12_HEAP_FLAG_SHARED | D3D12_HEAP_FLAG_ALLOW_DISPLAY
    } else {
        D3D12_HEAP_FLAG_SHARED
    }
}

fn adapter(renderer: Option<&str>) -> Result<IDXGIAdapter1> {
    // SAFETY: plain factory creation.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.context("no DXGI factory")?;
    let mut seen = Vec::new();
    // SAFETY: enumeration ends with an error.
    for adapter in (0..).map_while(|index| unsafe { factory.EnumAdapters1(index) }.ok()) {
        // SAFETY: a plain query of the adapter.
        let desc = unsafe { adapter.GetDesc1() }?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let len = desc.Description.iter().position(|&c| c == 0);
        let description =
            String::from_utf16_lossy(&desc.Description[..len.unwrap_or(desc.Description.len())]);
        if renderer.is_none_or(|renderer| renderer.contains(&description)) {
            return Ok(adapter);
        }
        seen.push(description);
    }
    match renderer {
        Some(renderer) => {
            bail!("no Windows adapter matches the guest renderer {renderer:?}; adapters: {seen:?}")
        }
        None => bail!("no hardware graphics adapter"),
    }
}
