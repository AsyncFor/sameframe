//! A GLES surface on the Wayland window, as small as it gets: each frame is one
//! clear to a changing color, or one full screen triangle that keeps the GPU
//! busy for a chosen time.

use std::ffi::{CStr, c_char, c_void};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use khronos_egl as egl;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Proxy};
use wayland_egl::WlEglSurface;

const PLATFORM_WAYLAND: egl::Enum = 0x31D8;
const COLOR_BUFFER_BIT: u32 = 0x4000;
const RENDERER: u32 = 0x1F01;
const TRIANGLES: u32 = 0x0004;
const FRAGMENT_SHADER: u32 = 0x8B30;
const VERTEX_SHADER: u32 = 0x8B31;
const COMPILE_STATUS: u32 = 0x8B81;
const LINK_STATUS: u32 = 0x8B82;
/// GPU time one frame of the load shader is calibrated to.
const GPU_LOAD: Duration = Duration::from_millis(2);
const FIRST_STEPS: i32 = 64;
const MAX_STEPS: i32 = 65536;

const VERTEX: &CStr = cr"#version 300 es
void main() {
    vec2 corner = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
";

const FRAGMENT: &CStr = cr"#version 300 es
precision highp float;
uniform int steps;
out vec4 color;
void main() {
    float value = gl_FragCoord.x * 0.001 + gl_FragCoord.y * 0.002;
    for (int i = 0; i < steps; i++) {
        value = sin(value + 0.1);
    }
    color = vec4(0.1, value, 1.0 - value, 1.0);
}
";

/// A GLES function, transmuted to its signature.
macro_rules! gl {
    ($egl:expr, $name:literal, $signature:ty) => {{
        let address = $egl
            .get_proc_address($name)
            .context(concat!("no ", $name))?;
        // SAFETY: the signature of this GLES function.
        unsafe { std::mem::transmute::<extern "system" fn(), $signature>(address) }
    }};
}

type GetIv = unsafe extern "system" fn(u32, u32, *mut i32);
type GetInfoLog = unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char);

pub struct Gpu {
    egl: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    surface: egl::Surface,
    /// Owns the `wl_egl_window` that `surface` draws into.
    window: WlEglSurface,
    clear_color: extern "system" fn(f32, f32, f32, f32),
    clear: extern "system" fn(u32),
    viewport: extern "system" fn(i32, i32, i32, i32),
    draw_arrays: extern "system" fn(u32, i32, i32),
    /// Loop count of the load shader, when a load was asked for.
    pub load_steps: Option<i32>,
    pub renderer: String,
}

impl Gpu {
    /// With `load`, every frame keeps the GPU busy for about 2 ms.
    pub fn new(
        connection: &Connection,
        surface: &WlSurface,
        width: i32,
        height: i32,
        load: bool,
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
                    egl::OPENGL_ES3_BIT,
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
            &[egl::CONTEXT_CLIENT_VERSION, 3, egl::NONE],
        )?;
        let window = WlEglSurface::new(surface.id(), width, height)?;
        // SAFETY: the window lives as long as the surface, in `Self`.
        let egl_surface =
            unsafe { egl.create_window_surface(display, config, window.ptr().cast_mut(), None) }?;
        egl.make_current(display, Some(egl_surface), Some(egl_surface), Some(context))?;
        // Paced by our own frame callbacks, or not at all; swapping must not
        // block on another.
        egl.swap_interval(display, 0)?;

        let get_string = gl!(egl, "glGetString", extern "system" fn(u32) -> *const c_char);
        let name = get_string(RENDERER);
        let renderer = if name.is_null() {
            String::new()
        } else {
            // SAFETY: a NUL terminated string owned by GL.
            unsafe { CStr::from_ptr(name) }
                .to_string_lossy()
                .into_owned()
        };
        let mut gpu = Self {
            clear_color: gl!(egl, "glClearColor", extern "system" fn(f32, f32, f32, f32)),
            clear: gl!(egl, "glClear", extern "system" fn(u32)),
            viewport: gl!(egl, "glViewport", extern "system" fn(i32, i32, i32, i32)),
            draw_arrays: gl!(egl, "glDrawArrays", extern "system" fn(u32, i32, i32)),
            egl,
            display,
            surface: egl_surface,
            window,
            load_steps: None,
            renderer,
        };
        if load {
            gpu.load_steps = Some(gpu.start_load()?);
        }
        Ok(gpu)
    }

    /// The size of the frames from the next one on.
    pub fn resize(&self, width: i32, height: i32) {
        self.window.resize(width, height, 0, 0);
        (self.viewport)(0, 0, width, height);
    }

    /// Draws frame `frame` and commits it.
    pub fn draw(&self, frame: u32) -> Result<()> {
        if self.load_steps.is_some() {
            (self.draw_arrays)(TRIANGLES, 0, 3);
        } else {
            let level = (frame % 60) as f32 / 60.0;
            (self.clear_color)(0.1, level, 1.0 - level, 1.0);
            (self.clear)(COLOR_BUFFER_BIT);
        }
        self.egl.swap_buffers(self.display, self.surface)?;
        Ok(())
    }

    /// Binds the load shader and raises its loop count until one draw keeps the
    /// GPU busy for `GPU_LOAD`.
    fn start_load(&self) -> Result<i32> {
        let use_program = gl!(self.egl, "glUseProgram", extern "system" fn(u32));
        let get_location = gl!(
            self.egl,
            "glGetUniformLocation",
            unsafe extern "system" fn(u32, *const c_char) -> i32
        );
        let uniform = gl!(self.egl, "glUniform1i", extern "system" fn(i32, i32));
        let finish = self
            .egl
            .get_proc_address("glFinish")
            .context("no glFinish")?;

        let program = self.load_program()?;
        use_program(program);
        // SAFETY: a NUL terminated name.
        let location = unsafe { get_location(program, c"steps".as_ptr()) };
        let draw = |steps| {
            uniform(location, steps);
            let start = Instant::now();
            (self.draw_arrays)(TRIANGLES, 0, 3);
            finish();
            start.elapsed()
        };
        // The first draw also compiles and allocates.
        draw(FIRST_STEPS);
        // The fastest of three: a GPU waking from idle is not the load.
        let (mut steps, mut took) = (FIRST_STEPS, Duration::ZERO);
        while took < GPU_LOAD && steps <= MAX_STEPS {
            took = draw(steps).min(draw(steps)).min(draw(steps));
            steps *= 2;
        }
        // Doubling overshoots by up to twice; scale back, so runs compare.
        let scale = (GPU_LOAD.as_secs_f64() / took.as_secs_f64()).min(1.0);
        let steps = (f64::from(steps / 2) * scale) as i32;
        uniform(location, steps);
        Ok(steps)
    }

    fn load_program(&self) -> Result<u32> {
        let create_shader = gl!(self.egl, "glCreateShader", extern "system" fn(u32) -> u32);
        let source = gl!(
            self.egl,
            "glShaderSource",
            unsafe extern "system" fn(u32, i32, *const *const c_char, *const i32)
        );
        let compile = gl!(self.egl, "glCompileShader", extern "system" fn(u32));
        let shader_status = gl!(self.egl, "glGetShaderiv", GetIv);
        let shader_log = gl!(self.egl, "glGetShaderInfoLog", GetInfoLog);
        let create_program = gl!(self.egl, "glCreateProgram", extern "system" fn() -> u32);
        let attach = gl!(self.egl, "glAttachShader", extern "system" fn(u32, u32));
        let link = gl!(self.egl, "glLinkProgram", extern "system" fn(u32));
        let program_status = gl!(self.egl, "glGetProgramiv", GetIv);
        let program_log = gl!(self.egl, "glGetProgramInfoLog", GetInfoLog);

        let program = create_program();
        for (kind, text) in [(VERTEX_SHADER, VERTEX), (FRAGMENT_SHADER, FRAGMENT)] {
            let shader = create_shader(kind);
            // SAFETY: one NUL terminated string.
            unsafe { source(shader, 1, &text.as_ptr(), std::ptr::null()) };
            compile(shader);
            check(
                "shader compilation",
                shader,
                COMPILE_STATUS,
                shader_status,
                shader_log,
            )?;
            attach(program, shader);
        }
        link(program);
        check(
            "shader linking",
            program,
            LINK_STATUS,
            program_status,
            program_log,
        )?;
        Ok(program)
    }
}

/// Fails with GL's info log unless `object` reports success.
fn check(
    what: &str,
    object: u32,
    status: u32,
    get_status: GetIv,
    get_log: GetInfoLog,
) -> Result<()> {
    let mut ok = 0;
    // SAFETY: writes one integer.
    unsafe { get_status(object, status, &mut ok) };
    if ok != 0 {
        return Ok(());
    }
    let mut log = [0u8; 4096];
    let mut length = 0;
    // SAFETY: writes at most the buffer's length, and the length written.
    unsafe {
        get_log(
            object,
            log.len() as i32,
            &mut length,
            log.as_mut_ptr().cast(),
        )
    };
    bail!(
        "{what} failed: {}",
        String::from_utf8_lossy(&log[..length.max(0) as usize])
    )
}
