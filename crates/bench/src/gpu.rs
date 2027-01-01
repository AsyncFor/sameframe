//! A GLES surface on the Wayland window, as small as it gets: each frame is one
//! clear to a changing color.

use std::ffi::{CStr, c_char, c_void};

use anyhow::{Context, Result};
use khronos_egl as egl;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Proxy};
use wayland_egl::WlEglSurface;

const PLATFORM_WAYLAND: egl::Enum = 0x31D8;
const COLOR_BUFFER_BIT: u32 = 0x4000;
const RENDERER: u32 = 0x1F01;

pub struct Gpu {
    egl: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    surface: egl::Surface,
    /// Owns the `wl_egl_window` that `surface` draws into.
    _window: WlEglSurface,
    clear_color: extern "system" fn(f32, f32, f32, f32),
    clear: extern "system" fn(u32),
    pub renderer: String,
}

impl Gpu {
    pub fn new(
        connection: &Connection,
        surface: &WlSurface,
        width: i32,
        height: i32,
    ) -> Result<Self> {
        // SAFETY: loads the EGL library of the environment.
        let egl = unsafe { egl::DynamicInstance::<egl::EGL1_5>::load_required() }
            .context("no EGL 1.5 library")?;
        // SAFETY: the connection's display outlives the EGL display use.
        let display = unsafe {
            egl.get_platform_display(
                PLATFORM_WAYLAND,
                connection.backend().display_ptr().cast::<c_void>(),
                &[egl::ATTRIB_NONE],
            )
        }?;
        egl.initialize(display)?;
        egl.bind_api(egl::OPENGL_ES_API)?;
        let config = egl
            .choose_first_config(
                display,
                &[
                    egl::SURFACE_TYPE,
                    egl::WINDOW_BIT,
                    egl::RENDERABLE_TYPE,
                    egl::OPENGL_ES2_BIT,
                    egl::RED_SIZE,
                    8,
                    egl::GREEN_SIZE,
                    8,
                    egl::BLUE_SIZE,
                    8,
                    egl::NONE,
                ],
            )?
            .context("no EGL config")?;
        let context = egl.create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_CLIENT_VERSION, 2, egl::NONE],
        )?;
        let window = WlEglSurface::new(surface.id(), width, height)?;
        // SAFETY: the window lives as long as the surface, in `Self`.
        let egl_surface =
            unsafe { egl.create_window_surface(display, config, window.ptr().cast_mut(), None) }?;
        egl.make_current(display, Some(egl_surface), Some(egl_surface), Some(context))?;
        // Paced by our own frame callbacks; swapping must not block on another.
        egl.swap_interval(display, 0)?;

        let load = |name: &str| {
            egl.get_proc_address(name)
                .with_context(|| format!("no {name}"))
        };
        // SAFETY: the signatures of these GLES 2 functions.
        let (clear_color, clear, get_string) = unsafe {
            (
                std::mem::transmute::<extern "system" fn(), extern "system" fn(f32, f32, f32, f32)>(
                    load("glClearColor")?,
                ),
                std::mem::transmute::<extern "system" fn(), extern "system" fn(u32)>(load(
                    "glClear",
                )?),
                std::mem::transmute::<extern "system" fn(), extern "system" fn(u32) -> *const c_char>(
                    load("glGetString")?,
                ),
            )
        };
        let name = get_string(RENDERER);
        let renderer = if name.is_null() {
            String::new()
        } else {
            // SAFETY: a NUL terminated string owned by GL.
            unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned()
        };
        Ok(Self {
            egl,
            display,
            surface: egl_surface,
            _window: window,
            clear_color,
            clear,
            renderer,
        })
    }

    /// Draws frame `frame` and commits it.
    pub fn draw(&self, frame: u32) -> Result<()> {
        let level = (frame % 60) as f32 / 60.0;
        (self.clear_color)(0.1, level, 1.0 - level, 1.0);
        (self.clear)(COLOR_BUFFER_BIT);
        self.egl.swap_buffers(self.display, self.surface)?;
        Ok(())
    }
}
