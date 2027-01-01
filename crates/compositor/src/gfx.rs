//! The GLES renderer on the patched Mesa, and the host's textures as dmabufs.

use std::ffi::CStr;
use std::os::fd::OwnedFd;

use anyhow::{Context, Result, bail};
use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::backend::egl::native::EGLSurfacelessDisplay;
use smithay::backend::egl::{EGLContext, EGLDisplay};
use smithay::backend::renderer::gles::{GlesRenderer, ffi};
use smithay::backend::renderer::sync::SyncPoint;
use smithay::backend::renderer::{Bind, Color32F, Frame, Renderer};
use smithay::utils::{Physical, Rectangle, Size, Transform};

pub struct Gfx {
    pub renderer: GlesRenderer,
    /// `GL_RENDERER`, which names the Windows adapter: `D3D12 (<description>)`.
    pub name: String,
}

impl Gfx {
    pub fn new() -> Result<Self> {
        // SAFETY: the surfaceless platform needs no native display.
        let display = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }
            .context("no surfaceless EGL display")?;
        let context = EGLContext::new(&display).context("no EGL context")?;
        // SAFETY: the context is used by this thread only.
        let mut renderer = unsafe { GlesRenderer::new(context) }.context("no GLES renderer")?;
        let name = renderer.with_context(|gl| {
            // SAFETY: GL_RENDERER is a static NUL-terminated string.
            unsafe { CStr::from_ptr(gl.GetString(ffi::RENDERER).cast()) }
                .to_string_lossy()
                .into_owned()
        })?;
        if !name.starts_with("D3D12 (") {
            bail!("the GL renderer is {name:?}, not Mesa's d3d12 driver");
        }
        Ok(Self { renderer, name })
    }

    /// Clears each region of `buffer` to its color.
    pub fn clear(
        &mut self,
        buffer: &mut Dmabuf,
        size: Size<i32, Physical>,
        regions: &[(Rectangle<i32, Physical>, Color32F)],
    ) -> Result<SyncPoint> {
        let mut target = self
            .renderer
            .bind(buffer)
            .context("cannot bind the buffer")?;
        let mut frame = self.renderer.render(&mut target, size, Transform::Normal)?;
        for (region, color) in regions {
            frame.clear(*color, std::slice::from_ref(region))?;
        }
        Ok(frame.finish()?)
    }
}

/// Wraps a claimed dxg resource fd. `width` must be the texture's own width: Mesa
/// rejects an import whose size differs from the resource.
pub fn dmabuf(fd: OwnedFd, width: i32, height: i32) -> Result<Dmabuf> {
    let mut builder = Dmabuf::builder(
        (width, height),
        Fourcc::Argb8888,
        Modifier::Invalid,
        DmabufFlags::empty(),
    );
    builder.add_plane(fd, 0, 0, width as u32 * 4);
    builder.build().context("cannot build a dmabuf")
}
