//! The compositor: Wayland globals, windows and the event loop.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use sameframe_protocol::{Constraint, Rect, Screen, ToHost, WindowId};
use smithay::backend::allocator::{Format, Fourcc, Modifier};
use smithay::desktop::PopupManager;
use smithay::input::keyboard::XkbConfig;
use smithay::input::{Seat, SeatState};
use smithay::output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel};
use smithay::reexports::calloop::channel::Event;
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::WmCapabilities;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Display, DisplayHandle};
use smithay::utils::{Logical, Point, Transform};
use smithay::wayland::compositor::{CompositorClientState, CompositorState};
use smithay::wayland::cursor_shape::CursorShapeManagerState;
use smithay::wayland::dmabuf::DmabufState;
use smithay::wayland::fractional_scale::FractionalScaleManagerState;
use smithay::wayland::output::OutputManagerState;
use smithay::wayland::pointer_constraints::PointerConstraintsState;
use smithay::wayland::presentation::PresentationState;
use smithay::wayland::relative_pointer::RelativePointerManagerState;
use smithay::wayland::selection::data_device::DataDeviceState;
use smithay::wayland::shell::xdg::XdgShellState;
use smithay::wayland::shell::xdg::decoration::XdgDecorationState;
use smithay::wayland::shm::ShmState;
use smithay::wayland::socket::ListeningSocketSource;
use smithay::wayland::viewporter::ViewporterState;

use crate::claim;
use crate::fence::Waiter;
use crate::gfx::Gfx;
use crate::net::{self, Client, Hello, Link};
use crate::render::Frame;
use crate::sync;
use crate::window::HostWindow;

pub struct State {
    pub display: DisplayHandle,
    pub signal: LoopSignal,
    pub handle: LoopHandle<'static, State>,
    pub link: Link,
    pub gfx: Gfx,
    pub claim: claim::Device,
    pub waiter: Waiter<Frame>,
    pub compositor: CompositorState,
    pub shm: ShmState,
    pub dmabuf: DmabufState,
    pub xdg_shell: XdgShellState,
    pub output: Output,
    pub seat_state: SeatState<State>,
    pub seat: Seat<State>,
    pub data_device: DataDeviceState,
    pub popups: PopupManager,
    pub screen: Screen,
    pub windows: BTreeMap<WindowId, HostWindow>,
    next_window: WindowId,
    /// A `RequestVSync` is outstanding.
    pub vsync_requested: bool,
    /// The surface the client uses as its cursor.
    pub cursor_surface: Option<WlSurface>,
    /// The surface under the pointer and its origin, for relative motion.
    pub pointer_under: Option<(WlSurface, Point<f64, Logical>)>,
    /// Where a locked client draws its cursor, in the window's client pixels.
    pub hint: Option<(i32, i32)>,
    /// The constraint the host was last told about.
    pub constraint: Option<(WindowId, Constraint)>,
    pub start: Instant,
    pub error: Option<anyhow::Error>,
}

#[derive(Default)]
pub struct ClientState {
    pub compositor: CompositorClientState,
}

impl ClientData for ClientState {
    fn initialized(&self, _client: ClientId) {}
    fn disconnected(&self, _client: ClientId, _reason: DisconnectReason) {}
}

impl State {
    pub fn send(&mut self, message: ToHost) {
        if let Err(error) = self.link.send(&message) {
            self.fail(error);
        }
    }

    pub fn window_of(&self, surface: &WlSurface) -> Option<WindowId> {
        self.windows
            .iter()
            .find(|(_, window)| window.surface == *surface)
            .map(|(&id, _)| id)
    }

    pub fn add_window(&mut self, window: HostWindow) -> WindowId {
        let id = self.next_window;
        self.next_window += 1;
        self.windows.insert(id, window);
        id
    }

    pub fn remove_window(&mut self, id: WindowId) {
        if let Some(window) = self.windows.remove(&id)
            && window.created
        {
            self.send(ToHost::Destroy { window: id });
        }
    }

    /// The whole screen, for windows the host has not configured yet.
    pub fn screen_bounds(&self) -> Rect {
        Rect {
            x: 0,
            y: 0,
            w: self.screen.width,
            h: self.screen.height,
        }
    }
}

impl Client for State {
    fn link(&mut self) -> &mut Link {
        &mut self.link
    }

    fn message(&mut self, message: sameframe_protocol::ToGuest) -> Result<()> {
        self.host_message(message)
    }

    fn fail(&mut self, error: anyhow::Error) {
        self.error.get_or_insert(error);
        self.signal.stop();
    }
}

fn output(screen: Screen, display: &DisplayHandle) -> Output {
    let output = Output::new(
        "SAMEFRAME-1".into(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "sameframe".into(),
            model: "Windows".into(),
        },
    );
    let mode = OutputMode {
        size: (screen.width, screen.height).into(),
        refresh: screen.refresh_mhz,
    };
    output.change_current_state(
        Some(mode),
        Some(Transform::Normal),
        Some(Scale::Fractional(screen.scale)),
        Some((0, 0).into()),
    );
    output.set_preferred(mode);
    output.create_global::<State>(display);
    output
}

pub fn run(
    link: Link,
    hello: Hello,
    gfx: Gfx,
    claim: claim::Device,
    socket: ListeningSocketSource,
) -> Result<()> {
    let mut event_loop = EventLoop::<State>::try_new()?;
    let handle = event_loop.handle();
    let signal = event_loop.get_signal();
    let display = Display::<State>::new()?;
    let dh = display.handle();

    let compositor = CompositorState::new::<State>(&dh);
    sync::create_global(&dh);
    PresentationState::new::<State>(&dh, libc::CLOCK_MONOTONIC as u32);
    let shm = ShmState::new::<State>(&dh, vec![]);
    let mut dmabuf = DmabufState::new();
    // The patched Mesa allocates with the driver's implicit layout only.
    dmabuf.create_global::<State>(
        &dh,
        [Fourcc::Argb8888, Fourcc::Xrgb8888].map(|code| Format {
            code,
            modifier: Modifier::Invalid,
        }),
    );
    let xdg_shell = XdgShellState::new_with_capabilities::<State>(
        &dh,
        [
            WmCapabilities::Maximize,
            WmCapabilities::Fullscreen,
            WmCapabilities::Minimize,
        ],
    );
    OutputManagerState::new_with_xdg_output::<State>(&dh);
    XdgDecorationState::new::<State>(&dh);
    ViewporterState::new::<State>(&dh);
    FractionalScaleManagerState::new::<State>(&dh);
    CursorShapeManagerState::new::<State>(&dh);
    RelativePointerManagerState::new::<State>(&dh);
    PointerConstraintsState::new::<State>(&dh);
    let data_device = DataDeviceState::new::<State>(&dh);
    let mut seat_state = SeatState::new();
    let mut seat = seat_state.new_wl_seat(&dh, "sameframe");
    seat.add_keyboard(
        XkbConfig {
            layout: &hello.xkb_layout,
            variant: &hello.xkb_variant,
            ..Default::default()
        },
        400,
        30,
    )
    .with_context(|| {
        format!(
            "no XKB layout {:?} variant {:?}",
            hello.xkb_layout, hello.xkb_variant
        )
    })?;
    seat.add_pointer();
    let output = output(hello.screen, &dh);

    net::watch(&handle, signal.clone(), &link)?;
    let (waiter, finished) = Waiter::spawn()?;
    handle
        .insert_source(finished, |event, _, state: &mut State| {
            if let Event::Msg(frame) = event {
                state.finished(frame);
            }
        })
        .map_err(|error| anyhow!("cannot watch the fence thread: {error}"))?;
    handle
        .insert_source(socket, |stream, _, state: &mut State| {
            if let Err(error) = state
                .display
                .insert_client(stream, Arc::new(ClientState::default()))
            {
                tracing::warn!("cannot accept a client: {error}");
            }
        })
        .map_err(|error| anyhow!("cannot watch the Wayland socket: {error}"))?;
    handle
        .insert_source(
            Generic::new(display, Interest::READ, Mode::Level),
            |_, display, state: &mut State| {
                // SAFETY: the display stays registered and is not dropped here.
                unsafe { display.get_mut() }.dispatch_clients(state)?;
                Ok(PostAction::Continue)
            },
        )
        .map_err(|error| anyhow!("cannot watch the Wayland display: {error}"))?;

    let mut state = State {
        display: dh,
        handle,
        signal,
        link,
        gfx,
        claim,
        waiter,
        compositor,
        shm,
        dmabuf,
        xdg_shell,
        output,
        seat_state,
        seat,
        data_device,
        popups: PopupManager::default(),
        screen: hello.screen,
        windows: BTreeMap::new(),
        next_window: 1,
        vsync_requested: false,
        cursor_surface: None,
        pointer_under: None,
        hint: None,
        constraint: None,
        start: Instant::now(),
        error: None,
    };
    event_loop.run(None, &mut state, |state| {
        state.sync_constraint();
        state.render();
        state.popups.cleanup();
        if let Err(error) = state.display.flush_clients() {
            tracing::warn!("cannot flush clients: {error}");
        }
    })?;
    state.error.map_or(Ok(()), Err)
}
