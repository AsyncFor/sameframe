//! The host: the UI thread owning every window.

mod manage;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use sameframe_protocol::{ToGuest, ToHost, WindowId};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcess, HIGH_PRIORITY_CLASS, SetPriorityClass};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW,
    GetWindowLongPtrW, HWND_MESSAGE, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SW_SHOW,
    SW_SHOWNOACTIVATE, SetForegroundWindow, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
    TranslateMessage, WINDOWPLACEMENT, WM_APP, WM_CLOSE, WNDCLASSEXW,
};
use windows::core::{BOOL, HSTRING};

use crate::Options;
use crate::alloc::{Allocated, Allocator, Request};
use crate::cursor;
use crate::d3d::Gpu;
use crate::events::{Event, Events};
use crate::guest::{self, Guest, Session};
use crate::input;
use crate::instance::{self, Instance};
use crate::present::{self, Composition, LostWatch};
use crate::screen;
use crate::surface::Surface;
use crate::vsync::VSync;
use crate::window::{self, Intent, WM_WAKE, WindowData};

const WM_TICK: u32 = WM_APP + 1;
/// How long a change in how frames reach the screen must hold to be reported.
const SETTLED: Duration = Duration::from_secs(1);

/// Whether a window's frames go straight to the screen, without composition.
#[derive(Default)]
struct Scanout {
    direct: bool,
    /// The state last reported.
    reported: bool,
    /// When `direct` last changed.
    since: Option<Instant>,
}

impl Scanout {
    /// Takes the newest verdict and returns a state worth reporting: a new one
    /// that has held, as Windows can switch many times a second.
    fn update(&mut self, verdict: Option<bool>, now: Instant) -> Option<bool> {
        if let Some(direct) = verdict
            && direct != self.direct
        {
            self.direct = direct;
            self.since = Some(now);
        }
        let settled = self.since.is_some_and(|since| now - since >= SETTLED);
        if !settled || self.direct == self.reported {
            return None;
        }
        self.reported = self.direct;
        Some(self.direct)
    }
}

/// A frame the guest sent.
#[derive(Clone, Copy)]
struct Frame {
    generation: u32,
    index: u8,
    width: u32,
    height: u32,
    configure_seq: u32,
    opaque: bool,
}

struct Window {
    hwnd: HWND,
    data: Rc<WindowData>,
    /// Dropped before `surface`, whose event it watches.
    watch: Option<LostWatch>,
    surface: Option<Surface>,
    /// The number of the last `Configure` sent.
    configure_seq: u32,
    sent: Option<manage::Configured>,
    shown: bool,
    /// The size of the last presented frame.
    content: (i32, i32),
    /// The last presented frame was opaque.
    opaque: bool,
    scanout: Scanout,
    /// A frame whose present failed, retried on the next tick.
    retry: Option<Frame>,
    minimized: bool,
    /// The size changed during the current move or resize loop.
    resized: bool,
    /// Placement and style to restore after fullscreen.
    restore: Option<(WINDOWPLACEMENT, isize)>,
    maximize_on_show: bool,
    fullscreen_on_show: bool,
    /// A popup's parent and position in it.
    popup: Option<(WindowId, i32, i32)>,
}

impl Window {
    fn new(hwnd: HWND, data: Rc<WindowData>) -> Self {
        Self {
            hwnd,
            data,
            watch: None,
            surface: None,
            configure_seq: 0,
            sent: None,
            shown: false,
            content: (0, 0),
            opaque: false,
            scanout: Scanout::default(),
            retry: None,
            minimized: false,
            resized: false,
            restore: None,
            maximize_on_show: false,
            fullscreen_on_show: false,
            popup: None,
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.watch = None;
        self.surface = None;
        // SAFETY: our own window.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

struct Ui {
    guest: Guest,
    gpu: Gpu,
    composition: Composition,
    allocator: Allocator,
    events: Receiver<Event>,
    poster: Events,
    woken: Arc<AtomicBool>,
    vsync: VSync,
    vsync_requested: bool,
    windows: HashMap<WindowId, Window>,
    error: Option<anyhow::Error>,
}

pub fn run(options: &Options, instance: &Instance) -> Result<()> {
    // SAFETY: once, on the UI thread; the shell property store needs COM.
    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
    // Frames should not wait behind a busy game; the threads mostly sleep.
    // SAFETY: changes our own process.
    if let Err(error) = unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) } {
        eprintln!("sameframe: cannot raise the process priority: {error}");
    }
    window::register_class()?;
    let target = message_window()?;
    window::set_target(target);

    let woken = Arc::new(AtomicBool::new(false));
    let address = target.0 as isize;
    let wake = {
        let woken = woken.clone();
        move || {
            if !woken.swap(true, Ordering::AcqRel) {
                // SAFETY: posting to a window; it may already be gone at exit.
                let _ = unsafe {
                    PostMessageW(Some(HWND(address as _)), WM_WAKE, WPARAM(0), LPARAM(0))
                };
            }
        }
    };
    let (poster, events) = Events::new(wake);

    let screen = screen::primary()?;
    let (xkb_layout, xkb_variant) = input::initial_layout(options.xkb_layout.as_deref());
    let vm = guest::vm_id(&options.distro)?;
    let session = Session {
        distro: &options.distro,
        screen,
        xkb_layout,
        xkb_variant,
        doctor: None,
    };
    let (guest, renderer) = Guest::start(session, vm, poster.clone())?;
    let gpu = Gpu::new(Some(&renderer))?;
    let composition = Composition::new(&gpu)?;
    let allocator = Allocator::spawn(gpu.d3d12.clone(), gpu.heap_flags, vm, poster.clone())?;
    let interval = Duration::from_secs_f64(1000.0 / f64::from(screen.refresh_mhz));
    let vsync = VSync::spawn(interval, move || {
        // SAFETY: posting to a window; it may already be gone at exit.
        let _ = unsafe { PostMessageW(Some(HWND(address as _)), WM_TICK, WPARAM(0), LPARAM(0)) };
    })?;
    println!("sameframe: connected to the compositor on {renderer}");

    let ui = Box::into_raw(Box::new(RefCell::new(Ui {
        guest,
        gpu,
        composition,
        allocator,
        events,
        poster,
        woken,
        vsync,
        vsync_requested: false,
        windows: HashMap::new(),
        error: None,
    })));
    // SAFETY: the pointer stays valid until the window forgets it below.
    unsafe {
        SetWindowLongPtrW(target, GWLP_USERDATA, ui as isize);
        // Events may have arrived before the pointer was set.
        PostMessageW(Some(target), WM_WAKE, WPARAM(0), LPARAM(0))?;
    }
    instance.set_ready()?;

    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
        // SAFETY: as above.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    // SAFETY: the loop ended, nothing is processing; take the state back.
    let ui = unsafe {
        SetWindowLongPtrW(target, GWLP_USERDATA, 0);
        Box::from_raw(ui)
    }
    .into_inner();
    ui.error.map_or(Ok(()), Err)
}

/// A message-only window: unlike thread messages, its messages survive the modal
/// loops of window moves and resizes.
fn message_window() -> Result<HWND> {
    unsafe extern "system" fn procedure(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == WM_WAKE || message == WM_TICK {
            if message == WM_TICK {
                window::push(Intent::Tick);
            }
            // SAFETY: set by `run` and cleared before the state is freed.
            let ui =
                unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<Ui>).as_ref() };
            // Re-entered from a nested message loop: the outer call processes all.
            if let Some(Ok(mut ui)) = ui.map(RefCell::try_borrow_mut) {
                ui.drain();
            }
            return LRESULT(0);
        }
        // `sameframe stop`.
        if message == WM_CLOSE {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        // SAFETY: forwarding the message unchanged.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }
    // SAFETY: a class with a static name and procedure, and one window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            lpszClassName: instance::CONTROL_CLASS,
            ..Default::default()
        });
        CreateWindowExW(
            Default::default(),
            instance::CONTROL_CLASS,
            None,
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )
        .context("cannot create the message window")
    }
}

impl Ui {
    /// Processes every queued intent and event.
    fn drain(&mut self) {
        loop {
            // Cleared first: anything posted from now on wakes us again.
            self.woken.store(false, Ordering::Release);
            if let Some(intent) = window::next_intent() {
                self.intent(intent);
            } else if let Ok(event) = self.events.try_recv() {
                if let Err(error) = self.event(event) {
                    self.quit(Some(error));
                }
            } else {
                break;
            }
        }
        let busy = self.vsync_requested
            || self.windows.values().any(|w| {
                w.retry.is_some() || w.surface.as_ref().is_some_and(Surface::awaits_release)
            });
        self.vsync.set_armed(busy);
    }

    fn quit(&mut self, error: Option<anyhow::Error>) {
        if let Some(error) = error {
            self.error.get_or_insert(error);
        }
        // SAFETY: ends this thread's message loop.
        unsafe { PostQuitMessage(0) };
    }

    fn intent(&mut self, intent: Intent) {
        match intent {
            Intent::Close(id) => self.guest.send(ToGuest::Close { window: id }),
            Intent::Send(message) => self.guest.send(message),
            Intent::Size(id) => {
                if let Err(error) = self.resized(id) {
                    self.quit(Some(error));
                }
                self.reclip(id);
            }
            Intent::Moved(id) => {
                self.configure(id);
                self.reclip(id);
            }
            Intent::DpiChanged(id) => self.configure(id),
            Intent::SizeMove(id, entering) => {
                if let Err(error) = self.size_move(id, entering) {
                    self.quit(Some(error));
                }
            }
            Intent::ThemeChanged => self.theme_changed(),
            Intent::Tick => self.tick(),
        }
    }

    /// The pointer constraint's rectangle follows its window.
    fn reclip(&self, id: WindowId) {
        if let Some(w) = self.windows.get(&id) {
            input::reclip(w.hwnd);
        }
    }

    fn event(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Message(message) => self.message(message)?,
            Event::Allocated(allocated) => self.allocated(allocated),
            Event::Lost(id) => self.rebuild(id)?,
            Event::Disconnected(error) => {
                println!("sameframe: the compositor closed the connection");
                self.quit(error);
            }
        }
        Ok(())
    }

    fn message(&mut self, message: ToHost) -> Result<()> {
        match message {
            ToHost::HelloAck { .. } => bail!("a second HelloAck"),
            ToHost::Create {
                window,
                popup: None,
            } => self.create_toplevel(window)?,
            ToHost::Create {
                window,
                popup: Some(popup),
            } => self.create_popup(window, popup)?,
            ToHost::Title { window, title } => {
                if let Some(w) = self.windows.get(&window) {
                    // SAFETY: our own window.
                    unsafe { SetWindowTextW(w.hwnd, &HSTRING::from(title)) }?;
                }
            }
            ToHost::AppId { window, app_id } => {
                if let Some(w) = self.windows.get(&window)
                    && !app_id.is_empty()
                    && let Err(error) = set_app_id(w.hwnd, &app_id)
                {
                    eprintln!("sameframe: cannot set the taskbar identity: {error:#}");
                }
            }
            ToHost::AllocBuffers {
                window,
                generation,
                width,
                height,
            } => self.allocator.request(Request {
                window,
                generation,
                width,
                height,
            }),
            ToHost::Present {
                window,
                generation,
                index,
                width,
                height,
                configure_seq,
                opaque,
            } => {
                let frame = Frame {
                    generation,
                    index,
                    width,
                    height,
                    configure_seq,
                    opaque,
                };
                self.present(window, frame)?;
            }
            ToHost::Destroy { window } => self.destroy(window),
            ToHost::RequestVSync => self.vsync_requested = true,
            ToHost::Reposition { window, x, y } => self.reposition(window, x, y)?,
            ToHost::Parent { window, parent } => self.set_parent(window, parent),
            ToHost::Decorated {
                window,
                server_side,
            } => {
                if let Some(w) = self.windows.get(&window) {
                    window::set_decorated(w.hwnd, &w.data, server_side)?;
                }
            }
            ToHost::SizeLimits { window, min, max } => {
                if let Some(w) = self.windows.get(&window) {
                    w.data.limits.set((min, max));
                }
            }
            ToHost::Move { window } => self.start_move(window, None)?,
            ToHost::Resize { window, edges } => self.start_move(window, Some(edges))?,
            ToHost::SetMaximized { window, on } => self.set_maximized(window, on),
            ToHost::SetFullscreen { window, on } => self.set_fullscreen(window, on)?,
            ToHost::Minimize { window } => self.minimize(window),
            ToHost::Cursor(cursor) => {
                if let Err(error) = cursor::set(&cursor) {
                    eprintln!("sameframe: {error:#}");
                }
            }
            ToHost::Constrain { window, constraint } => {
                if let Some(w) = self.windows.get(&window) {
                    input::constrain(w.hwnd, constraint);
                }
            }
        }
        Ok(())
    }

    fn allocated(&mut self, allocated: Allocated) {
        let Request {
            window, generation, ..
        } = allocated.request;
        let Some(w) = self.windows.get_mut(&window) else {
            return;
        };
        let added = allocated.textures.and_then(|textures| {
            let tokens = textures.each_ref().map(|(_, token)| *token);
            let surface = w.surface.as_mut().context("the window has no surface")?;
            let textures = textures.map(|(texture, _)| texture);
            surface.add_generation(&self.gpu, generation, textures)?;
            Ok(tokens)
        });
        match added {
            Ok(tokens) => self.guest.send(ToGuest::Buffers {
                window,
                generation,
                tokens,
            }),
            Err(error) => {
                eprintln!("sameframe: cannot share textures for window {window}: {error:#}");
                self.guest.send(ToGuest::AllocFailed { window, generation });
            }
        }
    }

    fn present(&mut self, id: WindowId, frame: Frame) -> Result<()> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Ok(());
        };
        if w.surface
            .as_ref()
            .and_then(|surface| surface.texture(frame.generation, frame.index))
            .is_none()
        {
            return Ok(());
        }
        let (width, height) = (frame.width as i32, frame.height as i32);
        // Set first, so that the resize to it is not reported back as news.
        w.content = (width, height);
        w.opaque = frame.opaque;
        if w.follows_content(frame.configure_seq) && window::client_size(w.hwnd) != w.content {
            window::set_client_size(w.hwnd, &w.data, width, height)?;
        }
        let Some(surface) = &mut w.surface else {
            return Ok(());
        };
        let opaque = frame.opaque || w.data.fullscreen.get();
        // xdg-shell lets nothing show through a fullscreen window.
        match surface.present(
            frame.generation,
            frame.index,
            frame.width,
            frame.height,
            opaque,
        ) {
            Ok(_) => {
                w.retry = None;
                self.guest.send(ToGuest::Presented {
                    window: id,
                    generation: frame.generation,
                    index: frame.index,
                    direct: w.scanout.direct,
                });
                // Replaced buffers may be free already; do not wait for the tick.
                if let Some(surface) = &mut w.surface {
                    release(&self.guest, id, surface);
                }
                if !w.shown {
                    self.show(id)?;
                }
            }
            Err(error) if present::is_lost(&error) => self.rebuild(id)?,
            Err(error) => {
                // SAFETY: a query of the device.
                unsafe { self.gpu.d3d11.GetDeviceRemovedReason() }
                    .map_err(|reason| anyhow!("the graphics device was removed: {reason}"))?;
                eprintln!("sameframe: present failed, retrying: {error}");
                w.retry = Some(frame);
            }
        }
        Ok(())
    }

    /// First frame: shows the window in the state the application asked for.
    fn show(&mut self, id: WindowId) -> Result<()> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Ok(());
        };
        w.shown = true;
        // SAFETY: our own window.
        unsafe {
            if w.data.popup {
                let _ = ShowWindow(w.hwnd, SW_SHOWNOACTIVATE);
            } else {
                if w.fullscreen_on_show {
                    // The opening animation keeps a fullscreen window composed
                    // for the first fraction of a second.
                    let disabled = BOOL::from(true);
                    let _ = DwmSetWindowAttribute(
                        w.hwnd,
                        DWMWA_TRANSITIONS_FORCEDISABLED,
                        std::ptr::from_ref(&disabled).cast(),
                        size_of_val(&disabled) as u32,
                    );
                }
                let _ = ShowWindow(w.hwnd, SW_SHOW);
                let _ = SetForegroundWindow(w.hwnd);
            }
        }
        let (maximize, fullscreen) = (w.maximize_on_show, w.fullscreen_on_show);
        if maximize {
            self.set_maximized(id, true);
        }
        if fullscreen {
            self.set_fullscreen(id, true)?;
        }
        Ok(())
    }

    /// Rebuilds a lost presentation manager; the guest reallocates its textures.
    fn rebuild(&mut self, id: WindowId) -> Result<()> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Ok(());
        };
        // SAFETY: a query of the device.
        unsafe { self.gpu.d3d11.GetDeviceRemovedReason() }
            .map_err(|reason| anyhow!("the graphics device was removed: {reason}"))?;
        let generation = w.surface.as_ref().and_then(Surface::latest_generation);
        w.retry = None;
        w.watch = None;
        // The old composition target must go before a new one can be made.
        w.surface = None;
        attach(w, &self.gpu, &self.composition, &self.poster)?;
        if let Some(generation) = generation {
            self.guest.send(ToGuest::BuffersLost {
                window: id,
                generation,
            });
        }
        Ok(())
    }

    fn tick(&mut self) {
        self.vsync.handled();
        let retries: Vec<(WindowId, Frame)> = self
            .windows
            .iter_mut()
            .filter_map(|(&id, w)| w.retry.take().map(|frame| (id, frame)))
            .collect();
        for (id, frame) in retries {
            if let Err(error) = self.present(id, frame) {
                self.quit(Some(error));
            }
        }
        for (&id, w) in &mut self.windows {
            if let Some(surface) = &mut w.surface {
                let verdict = surface.presenter().poll_direct();
                if let Some(direct) = w.scanout.update(verdict, Instant::now()) {
                    println!(
                        "sameframe: window {id} {}",
                        if direct {
                            "goes straight to the screen"
                        } else {
                            "is composed by Windows"
                        }
                    );
                }
                release(&self.guest, id, surface);
            }
        }
        if std::mem::take(&mut self.vsync_requested) {
            self.guest.send(ToGuest::VSync);
        }
    }
}

/// Reports the window's replaced buffers the system no longer reads.
fn release(guest: &Guest, id: WindowId, surface: &mut Surface) {
    surface.collect_released(|generation, index| {
        guest.send(ToGuest::Released {
            window: id,
            generation,
            index,
        });
    });
}

/// Gives the window a presentation surface.
fn attach(
    window: &mut Window,
    gpu: &Gpu,
    composition: &Composition,
    events: &Events,
) -> Result<()> {
    let surface = Surface::new(gpu, composition, window.hwnd)?;
    window.watch = Some(LostWatch::new(
        surface.presenter(),
        events.clone(),
        window.data.id,
    )?);
    window.surface = Some(surface);
    Ok(())
}

/// Groups the taskbar buttons by application.
fn set_app_id(window: HWND, app_id: &str) -> Result<()> {
    // SAFETY: the property store of our own window.
    unsafe {
        let store: IPropertyStore = SHGetPropertyStoreForWindow(window)?;
        let value = PROPVARIANT::from(format!("sameframe.{app_id}").as_str());
        store.SetValue(&PKEY_AppUserModel_ID, &value)?;
        store.Commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanout_is_reported_once_it_settles() {
        let start = Instant::now();
        let at = |milliseconds| start + Duration::from_millis(milliseconds);
        let mut scanout = Scanout::default();
        for step in 0..50 {
            assert_eq!(scanout.update(Some(step % 2 == 0), at(step * 40)), None);
        }
        assert_eq!(scanout.update(Some(true), at(2000)), None);
        assert_eq!(scanout.update(None, at(2999)), None);
        assert_eq!(scanout.update(None, at(3000)), Some(true));
        assert_eq!(scanout.update(Some(true), at(5000)), None);
    }
}
