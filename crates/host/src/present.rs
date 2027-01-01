//! One composition swapchain (`IPresentationManager`) per window, shown with
//! DirectComposition. The shared textures are the presentation buffers themselves.

use std::ffi::c_void;

use anyhow::{Context, Result, bail};
use sameframe_protocol::WindowId;
use windows::Win32::Foundation::{HANDLE, HWND, INVALID_HANDLE_VALUE, POINT, RECT};
use windows::Win32::Graphics::CompositionSwapchain::{
    CreatePresentationFactory, IPresentationBuffer, IPresentationFactory, IPresentationManager,
    IPresentationSurface,
};
use windows::Win32::Graphics::Direct3D11::{D3D11_BOX, ID3D11Texture2D};
use windows::Win32::Graphics::DirectComposition::{
    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, DCompositionCreateDevice2,
    DCompositionCreateSurfaceHandle, IDCompositionDesktopDevice, IDCompositionSurface,
    IDCompositionTarget, IDCompositionVisual, IDCompositionVisual2,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::{
    INFINITE, RegisterWaitForSingleObject, UnregisterWaitEx, WT_EXECUTEONLYONCE,
};
use windows::core::Interface;
use windows_numerics::Matrix3x2;

use crate::d3d::Gpu;
use crate::events::{Event, Events};
use crate::handle::OwnedHandle;

const SURFACE_ALL_ACCESS: u32 = 0x0003;

/// The DirectComposition device every window shares.
pub struct Composition {
    pub device: IDCompositionDesktopDevice,
    /// One pixel of the light and the dark app background.
    backdrops: [IDCompositionSurface; 2],
}

impl Composition {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        let dxgi: IDXGIDevice = gpu.d3d11.cast()?;
        // SAFETY: a composition device on a live D3D device.
        let device: IDCompositionDesktopDevice =
            unsafe { DCompositionCreateDevice2(&dxgi) }.context("no DirectComposition device")?;
        let backdrops = [
            solid(gpu, &device, [243, 243, 243, 255])?,
            solid(gpu, &device, [32, 32, 32, 255])?,
        ];
        Ok(Self { device, backdrops })
    }

    pub fn commit(&self) -> Result<()> {
        // SAFETY: commits our own device's pending changes.
        unsafe { self.device.Commit() }.context("DirectComposition commit failed")
    }
}

/// A 1 x 1 surface filled with premultiplied BGRA `color`.
fn solid(
    gpu: &Gpu,
    device: &IDCompositionDesktopDevice,
    color: [u8; 4],
) -> Result<IDCompositionSurface> {
    // SAFETY: draws one pixel into our own surface at the offset it hands out.
    unsafe {
        let surface = device.CreateSurface(
            1,
            1,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_ALPHA_MODE_PREMULTIPLIED,
        )?;
        let mut offset = POINT::default();
        let texture: ID3D11Texture2D = surface.BeginDraw(None, &mut offset)?;
        let area = D3D11_BOX {
            left: offset.x as u32,
            top: offset.y as u32,
            front: 0,
            right: offset.x as u32 + 1,
            bottom: offset.y as u32 + 1,
            back: 1,
        };
        gpu.context
            .UpdateSubresource(&texture, 0, Some(&area), color.as_ptr().cast(), 4, 0);
        surface.EndDraw()?;
        Ok(surface)
    }
}

pub struct Presenter {
    manager: IPresentationManager,
    surface: IPresentationSurface,
    _surface_handle: OwnedHandle,
    _target: IDCompositionTarget,
    root: IDCompositionVisual2,
    content: IDCompositionVisual2,
    /// Fills the window behind the content while it is being resized.
    backdrop: Option<IDCompositionVisual2>,
}

impl Presenter {
    pub fn new(gpu: &Gpu, composition: &Composition, window: HWND) -> Result<Self> {
        let device = &composition.device;
        // SAFETY: every call reads only its arguments; the handle is owned and closed
        // after the objects using it.
        unsafe {
            let factory: IPresentationFactory =
                CreatePresentationFactory(&gpu.d3d11).context("no presentation factory")?;
            if factory.IsPresentationSupported() == 0 {
                bail!("composition swapchains are not supported on this adapter");
            }
            let manager = factory
                .CreatePresentationManager()
                .context("CreatePresentationManager failed")?;
            let surface_handle = OwnedHandle(
                DCompositionCreateSurfaceHandle(SURFACE_ALL_ACCESS, None)
                    .context("DCompositionCreateSurfaceHandle failed")?,
            );
            let surface = manager
                .CreatePresentationSurface(surface_handle.0)
                .context("CreatePresentationSurface failed")?;
            surface.SetAlphaMode(DXGI_ALPHA_MODE_PREMULTIPLIED)?;
            surface.SetColorSpace(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;

            let target = device
                .CreateTargetForHwnd(window, true)
                .context("CreateTargetForHwnd failed")?;
            let root = device.CreateVisual()?;
            let content = device.CreateVisual()?;
            content.SetContent(&device.CreateSurfaceFromHandle(surface_handle.0)?)?;
            root.AddVisual(&content, true, None::<&IDCompositionVisual>)?;
            target.SetRoot(&root)?;
            composition.commit()?;

            Ok(Self {
                manager,
                surface,
                _surface_handle: surface_handle,
                _target: target,
                root,
                content,
                backdrop: None,
            })
        }
    }

    /// Shows an opaque background of `width` x `height` behind the content, or
    /// none. Takes effect on the next commit.
    pub fn set_backdrop(
        &mut self,
        composition: &Composition,
        size: Option<(i32, i32)>,
        dark: bool,
    ) -> Result<()> {
        // SAFETY: visuals of our own device.
        unsafe {
            let Some((width, height)) = size else {
                if let Some(backdrop) = self.backdrop.take() {
                    self.root.RemoveVisual(&backdrop)?;
                }
                return Ok(());
            };
            let backdrop = match &self.backdrop {
                Some(backdrop) => backdrop,
                None => {
                    let visual = composition.device.CreateVisual()?;
                    visual.SetContent(&composition.backdrops[usize::from(dark)])?;
                    visual.SetBitmapInterpolationMode(
                        DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                    )?;
                    self.root.AddVisual(&visual, false, &self.content)?;
                    self.backdrop.insert(visual)
                }
            };
            backdrop.SetTransform2(&Matrix3x2::scale(width as f32, height as f32))?;
        }
        Ok(())
    }

    pub fn add_buffer(&self, texture: &ID3D11Texture2D) -> Result<IPresentationBuffer> {
        // SAFETY: the texture belongs to the device the manager was made for.
        unsafe { self.manager.AddBufferFromResource(texture) }
            .context("AddBufferFromResource failed")
    }

    /// Shows the top-left `width` x `height` pixels of `buffer`.
    pub fn present(
        &self,
        buffer: &IPresentationBuffer,
        width: u32,
        height: u32,
    ) -> windows::core::Result<()> {
        let source = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        // SAFETY: the buffer was added to this manager. The source rectangle starts
        // empty, which would show nothing.
        unsafe {
            self.surface.SetSourceRect(&source)?;
            self.surface.SetBuffer(buffer)?;
            self.manager.Present()
        }
    }

    /// Signaled when the manager is lost. Owned by the manager.
    pub fn lost_event(&self) -> Result<HANDLE> {
        // SAFETY: a query of our own manager.
        unsafe { self.manager.GetLostEvent() }.context("GetLostEvent failed")
    }
}

/// `PRESENTATION_ERROR_LOST`: the manager and its buffers must be rebuilt.
pub fn is_lost(error: &windows::core::Error) -> bool {
    error.code().0 as u32 == 0x8881_0001
}

/// Whether the system no longer reads the buffer.
pub fn is_available(buffer: &IPresentationBuffer) -> bool {
    // SAFETY: a plain query.
    unsafe { buffer.IsAvailable() }.is_ok_and(|available| available != 0)
}

/// Posts [`Event::Lost`] when a manager is lost, so that a window that stopped
/// presenting notices too.
pub struct LostWatch {
    wait: HANDLE,
    context: *mut (Events, WindowId),
}

impl LostWatch {
    /// `presenter` must outlive the watch: it owns the event.
    pub fn new(presenter: &Presenter, events: Events, window: WindowId) -> Result<Self> {
        unsafe extern "system" fn lost(context: *mut c_void, _timed_out: u8) {
            // SAFETY: the context lives until the wait is unregistered, which waits
            // for running callbacks.
            let (events, window) = unsafe { &*context.cast::<(Events, WindowId)>() };
            events.post(Event::Lost(*window));
        }
        let event = presenter.lost_event()?;
        let context = Box::into_raw(Box::new((events, window)));
        let mut wait = HANDLE::default();
        // SAFETY: the event and context outlive the registration.
        let registered = unsafe {
            RegisterWaitForSingleObject(
                &mut wait,
                event,
                Some(lost),
                Some(context.cast()),
                INFINITE,
                WT_EXECUTEONLYONCE,
            )
        };
        if let Err(error) = registered {
            // SAFETY: not registered, so nothing else holds it.
            drop(unsafe { Box::from_raw(context) });
            return Err(error).context("cannot watch the presentation manager");
        }
        Ok(Self { wait, context })
    }
}

impl Drop for LostWatch {
    fn drop(&mut self) {
        // SAFETY: waits for a running callback before the context is freed.
        unsafe {
            let _ = UnregisterWaitEx(self.wait, Some(INVALID_HANDLE_VALUE));
            drop(Box::from_raw(self.context));
        }
    }
}
