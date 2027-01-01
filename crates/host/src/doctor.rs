//! `sameframe doctor`: checks every assumption the design rests on, so a Windows or WSL
//! update that breaks one is reported by name.

use std::process::ExitCode;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use sameframe_protocol::{DOCTOR_FRAMES, ToGuest, ToHost, WindowId, doctor_color};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::DCompositionWaitForCompositorClock;
use windows::Win32::Graphics::Gdi::{ClientToScreen, GetDC, GetPixel, ReleaseDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
    MSG, PM_REMOVE, PeekMessageW, RegisterClassExW, SetForegroundWindow, TranslateMessage,
    WNDCLASSEXW, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};
use windows::core::{GUID, w};

use crate::Options;
use crate::alloc::{Allocator, Request};
use crate::d3d::Gpu;
use crate::events::{Event, Events};
use crate::guest::{self, Guest, Session};
use crate::present::{self, Composition, Presenter};
use crate::screen;
use crate::share::{Allocation, Buffer};
use crate::surface::Surface;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// DWM shows textures created by D3D12.
    Present,
    /// `D3DKMTDuplicateHandle` reaches the guest. Only meaningful without `sameframefd`.
    Duplicate,
    /// `sameframefd` turns a token into a dxg resource fd.
    Claim,
    /// The guest renders into shared textures and the host reads the pixels back.
    Pixels,
    /// Frames are rendered, presented and released, across a reallocation.
    Loop,
}

impl Stage {
    const DEFAULT: [Stage; 3] = [Stage::Present, Stage::Pixels, Stage::Loop];

    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "present" => Stage::Present,
            "duplicate" => Stage::Duplicate,
            "claim" => Stage::Claim,
            "pixels" => Stage::Pixels,
            "loop" => Stage::Loop,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Stage::Present => "present",
            Stage::Duplicate => "duplicate",
            Stage::Claim => "claim",
            Stage::Pixels => "pixels",
            Stage::Loop => "loop",
        }
    }
}

pub fn run(options: &Options, stage: Option<Stage>) -> ExitCode {
    let stages = match &stage {
        Some(stage) => std::slice::from_ref(stage),
        None => &Stage::DEFAULT,
    };
    for &stage in stages {
        let result = match stage {
            Stage::Present => present_stage(),
            Stage::Duplicate => duplicate_stage(options),
            Stage::Claim => claim_stage(options),
            Stage::Pixels | Stage::Loop => guest_stage(options, stage),
        };
        match result {
            Ok(()) => println!("doctor: PASS {}", stage.name()),
            Err(error) => {
                println!("doctor: FAIL {}: {error:#}", stage.name());
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

/// A topmost window showing only what DirectComposition puts in it.
struct TestWindow {
    hwnd: HWND,
    width: u32,
    height: u32,
}

impl TestWindow {
    fn new() -> Result<Self> {
        unsafe extern "system" fn procedure(
            hwnd: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            // SAFETY: forwarding the message unchanged.
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        let class = w!("sameframe-doctor");
        // SAFETY: the class and window outlive nothing they reference.
        unsafe {
            let instance = GetModuleHandleW(None)?.into();
            RegisterClassExW(&WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(procedure),
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST,
                class,
                w!("sameframe doctor"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                640,
                640,
                None,
                None,
                Some(instance),
                None,
            )
            .context("CreateWindowExW failed")?;
            let _ = SetForegroundWindow(hwnd);
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client)?;
            Ok(Self {
                hwnd,
                width: client.right as u32,
                height: client.bottom as u32,
            })
        }
    }

    /// The composed color at the window's center, as `[r, g, b]`.
    fn screen_color(&self) -> Result<[u8; 3]> {
        let mut point = POINT {
            x: self.width as i32 / 2,
            y: self.height as i32 / 2,
        };
        // SAFETY: a screen device context is released after reading one pixel.
        let color = unsafe {
            ClientToScreen(self.hwnd, &mut point).ok()?;
            let dc = GetDC(None);
            let color: COLORREF = GetPixel(dc, point.x, point.y);
            ReleaseDC(None, dc);
            color
        };
        if color.0 == u32::MAX {
            bail!("cannot read the screen (locked or off?)");
        }
        let [r, g, b, _] = color.0.to_le_bytes();
        Ok([r, g, b])
    }
}

impl Drop for TestWindow {
    fn drop(&mut self) {
        // SAFETY: destroys our own window.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

fn pump_messages() {
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread.
    unsafe {
        while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// Pumps messages until `done` or the timeout.
fn pump_until(timeout: Duration, what: &str, mut done: impl FnMut() -> bool) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        pump_messages();
        if done() {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("timed out waiting for {what}");
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn present_stage() -> Result<()> {
    const FRAMES: u32 = 100;
    let gpu = Gpu::new(None)?;
    let composition = Composition::new(&gpu)?;
    let window = TestWindow::new()?;
    let presenter = Presenter::new(&gpu, &composition, window.hwnd)?;
    let mut buffers = Vec::new();
    for _ in 0..sameframe_protocol::RING {
        let buffer =
            Allocation::new(&gpu.d3d12, gpu.heap_flags, window.width, window.height)?.open(&gpu)?;
        let presentation = presenter.add_buffer(&buffer.texture)?;
        let mut view = None;
        // SAFETY: a render target view of our own texture.
        unsafe {
            gpu.d3d11
                .CreateRenderTargetView(&buffer.texture, None, Some(&mut view))
        }?;
        let view = view.context("no render target view")?;
        buffers.push((buffer, presentation, view));
    }

    let mut last = [0; 3];
    for frame in 0..FRAMES {
        let mut free = 0;
        pump_until(Duration::from_secs(2), "a free buffer", || {
            match buffers.iter().position(|b| present::is_available(&b.1)) {
                Some(index) => {
                    free = index;
                    true
                }
                None => false,
            }
        })?;
        let ramp = (frame * 255 / (FRAMES - 1)) as u8;
        last = [ramp, 128, 255 - ramp];
        let (_, presentation, view) = &buffers[free];
        let [r, g, b] = last.map(|c| f32::from(c) / 255.0);
        // SAFETY: clears and flushes our own texture.
        unsafe {
            gpu.context.ClearRenderTargetView(view, &[r, g, b, 1.0]);
            gpu.context.Flush();
        }
        presenter
            .present(presentation, window.width, window.height, false)
            .with_context(|| format!("present of frame {frame} failed"))?;
        // SAFETY: waits for the next composition frame.
        unsafe { DCompositionWaitForCompositorClock(None, 100) };
    }

    let mut seen = [0; 3];
    pump_until(Duration::from_secs(2), "the last frame on screen", || {
        seen = window.screen_color().unwrap_or_default();
        seen.iter().zip(last).all(|(&a, b)| a.abs_diff(b) <= 8)
    })
    .with_context(|| format!("screen shows {seen:?}, the last frame was {last:?}"))
}

fn duplicate_stage(options: &Options) -> Result<()> {
    let messages = || -> Result<usize> {
        let mut dmesg = std::process::Command::new("wsl.exe");
        dmesg.args(["-d", &options.distro, "-u", "root", "--exec", "dmesg"]);
        Ok(guest::output(dmesg)?
            .matches("unexpected host message 5")
            .count())
    };
    let gpu = Gpu::new(None)?;
    let vm = guest::vm_id(&options.distro)?;
    let allocation = Allocation::new(&gpu.d3d12, gpu.heap_flags, 256, 256)?;
    let before = messages()?;
    let start = Instant::now();
    let result = allocation.duplicate_into(vm);
    let elapsed = start.elapsed();
    let after = messages()?;
    match result {
        Ok(token) => bail!("duplication succeeded (token {token}); is sameframefd loaded?"),
        Err(error) if after > before => {
            println!("doctor: duplicate: failed after {elapsed:.1?} as expected: {error:#}");
            Ok(())
        }
        Err(error) => bail!("the guest saw no host message after {elapsed:.1?}: {error:#}"),
    }
}

fn claim_stage(options: &Options) -> Result<()> {
    let gpu = Gpu::new(None)?;
    let vm = guest::vm_id(&options.distro)?;
    let allocation = Allocation::new(&gpu.d3d12, gpu.heap_flags, 256, 256)?;
    let token = allocation.duplicate_into(vm)?;
    let mut claim = guest::wsl(&options.distro);
    claim.args([
        "/opt/sameframe/bin/sameframe-compositor",
        "--claim",
        &token.to_string(),
    ]);
    let output = guest::output(claim)?;
    if output.trim() != "claimed" {
        bail!("the guest did not claim the resource: {output:?}");
    }
    Ok(())
}

/// A running compositor in `--doctor` mode and the host side it talks to.
struct GuestSession {
    guest: Guest,
    gpu: Gpu,
    allocator: Allocator,
    events: Receiver<Event>,
}

impl GuestSession {
    fn start(options: &Options, stage: Stage, vm: GUID) -> Result<Self> {
        // The doctor waits on the channel itself.
        let (events, receiver) = Events::new(|| {});
        let session = Session {
            distro: &options.distro,
            screen: screen::primary()?,
            xkb_layout: "us".into(),
            xkb_variant: String::new(),
            doctor: Some(stage.name()),
        };
        let (guest, renderer) = Guest::start(session, vm, events.clone())?;
        println!("doctor: {}: guest renderer is {renderer}", stage.name());
        let gpu = Gpu::new(Some(&renderer))?;
        let allocator = Allocator::spawn(gpu.d3d12.clone(), gpu.heap_flags, vm, events)?;
        Ok(Self {
            guest,
            gpu,
            allocator,
            events: receiver,
        })
    }

    /// The next event; `None` after `timeout` without one.
    fn next(&self, timeout: Duration) -> Result<Option<Event>> {
        match self.events.recv_timeout(timeout) {
            Ok(Event::Disconnected(error)) => {
                Err(error
                    .unwrap_or_else(|| anyhow::anyhow!("the compositor closed the connection")))
            }
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("the event channel closed"),
        }
    }

    fn allocate(&self, window: WindowId, generation: u32, width: u32, height: u32) {
        self.allocator.request(Request {
            window,
            generation,
            width,
            height,
        });
    }
}

fn guest_stage(options: &Options, stage: Stage) -> Result<()> {
    let vm = guest::vm_id(&options.distro)?;
    let session = GuestSession::start(options, stage, vm)?;
    match stage {
        Stage::Pixels => pixels_stage(&session),
        _ => loop_stage(&session),
    }
}

fn pixels_stage(session: &GuestSession) -> Result<()> {
    let mut buffers: Vec<Buffer> = Vec::new();
    loop {
        let event = session
            .next(Duration::from_secs(10))?
            .context("the compositor sent nothing for 10 s")?;
        match event {
            Event::Message(ToHost::Create { .. }) => {}
            Event::Message(ToHost::AllocBuffers {
                window,
                generation,
                width,
                height,
            }) => session.allocate(window, generation, width, height),
            Event::Allocated(allocated) => {
                let textures = allocated.textures?;
                let tokens = textures.each_ref().map(|(_, token)| *token);
                for (texture, _) in textures {
                    buffers.push(texture.open(&session.gpu)?);
                }
                session.guest.send(ToGuest::Buffers {
                    window: allocated.request.window,
                    generation: allocated.request.generation,
                    tokens,
                });
            }
            Event::Message(ToHost::Present { index, .. }) => {
                let buffer = buffers
                    .get(usize::from(index))
                    .context("presented an unknown buffer")?;
                // BGRA: red above, blue below.
                for (y, expected) in [(32, [0, 0, 255, 255]), (224, [255, 0, 0, 255])] {
                    let pixel = read_pixel(&session.gpu, &buffer.texture, 128, y)?;
                    if pixel != expected {
                        bail!("pixel (128,{y}) is {pixel:?}, expected {expected:?}");
                    }
                }
                return Ok(());
            }
            _ => bail!("unexpected message from the compositor"),
        }
    }
}

fn loop_stage(session: &GuestSession) -> Result<()> {
    let window = TestWindow::new()?;
    let composition = Composition::new(&session.gpu)?;
    let mut surface = Surface::new(&session.gpu, &composition, window.hwnd)?;
    let mut presented = 0;
    let mut width = 0;
    let mut progress = Instant::now();
    while presented < DOCTOR_FRAMES {
        match session.next(Duration::from_millis(2))? {
            None | Some(Event::Message(ToHost::Create { .. })) => {}
            Some(Event::Message(ToHost::AllocBuffers {
                window,
                generation,
                width,
                height,
            })) => session.allocate(window, generation, width, height),
            Some(Event::Allocated(allocated)) => {
                let textures = allocated.textures?;
                let tokens = textures.each_ref().map(|(_, token)| *token);
                let textures = textures.map(|(texture, _)| texture);
                surface.add_generation(&session.gpu, allocated.request.generation, textures)?;
                session.guest.send(ToGuest::Buffers {
                    window: allocated.request.window,
                    generation: allocated.request.generation,
                    tokens,
                });
            }
            Some(Event::Message(ToHost::Present {
                generation,
                index,
                width: w,
                height,
                ..
            })) => {
                if !surface
                    .present(generation, index, w, height, false)
                    .with_context(|| format!("present of frame {presented} failed"))?
                {
                    bail!("frame {presented} uses the unknown generation {generation}");
                }
                presented += 1;
                width = w;
                progress = Instant::now();
                if presented % 50 == 0 {
                    let texture = surface
                        .texture(generation, index)
                        .context("the presented texture is gone")?;
                    let [r, g, b] = doctor_color(presented - 1);
                    let pixel = read_pixel(&session.gpu, texture, w / 2, height / 2)?;
                    if pixel != [b, g, r, 255] {
                        bail!(
                            "frame {} holds {pixel:?}, expected {:?}",
                            presented - 1,
                            [b, g, r, 255]
                        );
                    }
                }
            }
            Some(_) => bail!("unexpected message from the compositor"),
        }
        surface.collect_released(|generation, index| {
            session.guest.send(ToGuest::Released {
                window: 0,
                generation,
                index,
            });
        });
        pump_messages();
        if progress.elapsed() > Duration::from_secs(10) {
            bail!("no frame for 10 s after {presented} frames");
        }
    }
    if width != 512 {
        bail!("the last frame is {width} pixels wide; the reallocation did not happen");
    }
    Ok(())
}

/// Copies the texture to CPU memory and returns the four bytes at (`x`, `y`).
fn read_pixel(gpu: &Gpu, texture: &ID3D11Texture2D, x: u32, y: u32) -> Result<[u8; 4]> {
    // SAFETY: a staging copy of our own texture, read within its mapped rows.
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        if x >= desc.Width || y >= desc.Height {
            bail!("pixel ({x},{y}) is outside the texture");
        }
        desc.Usage = D3D11_USAGE_STAGING;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        desc.MiscFlags = 0;
        let mut staging = None;
        gpu.d3d11
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .context("no staging texture")?;
        let staging = staging.context("no staging texture")?;
        gpu.context.CopyResource(&staging, texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .context("cannot map the staging texture")?;
        let offset = y as usize * mapped.RowPitch as usize + x as usize * 4;
        let pixel = mapped
            .pData
            .cast::<u8>()
            .add(offset)
            .cast::<[u8; 4]>()
            .read();
        gpu.context.Unmap(&staging, 0);
        Ok(pixel)
    }
}
