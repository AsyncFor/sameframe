//! A Wayland surface tree shown in its own host window.

use sameframe_protocol::{Rect, to_physical};
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::desktop::utils::bbox_from_surface_tree;
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Physical, Rectangle, Serial, Size, Transform};
use smithay::wayland::compositor::{
    SurfaceAttributes, TraversalAction, get_parent, send_surface_state, with_states,
    with_surface_tree_downward,
};
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::shell::xdg::{
    PopupSurface, SurfaceCachedState, ToplevelSurface, XdgPopupSurfaceData, XdgToplevelSurfaceData,
};

use crate::buffers::Ring;

/// Textures are allocated in steps of this many pixels, so that resizing does not
/// reallocate on every step.
const BUCKET: i32 = 256;
const MAX_SIZE: i32 = 16384;

pub enum Role {
    Toplevel(ToplevelSurface),
    Popup(PopupSurface),
}

pub struct Tracker {
    pub damage: OutputDamageTracker,
    pub size: Size<i32, Physical>,
    pub scale: f64,
}

/// What the host was last told about a window.
#[derive(Default)]
pub struct Sent {
    pub limits: ((i32, i32), (i32, i32)),
    /// A popup's position relative to its parent.
    pub position: (i32, i32),
}

pub struct HostWindow {
    pub role: Role,
    pub surface: WlSurface,
    /// The host has a window for it.
    pub created: bool,
    /// The host could not share textures for it; it is being closed.
    pub failed: bool,
    pub scale: f64,
    pub visible: bool,
    pub resizing: bool,
    /// The host's size of a fullscreen window, for textures of exactly it.
    pub fullscreen_size: Option<(i32, i32)>,
    /// The monitor work area relative to the window's client origin, physical.
    pub bounds: Rect,
    pub ring: Option<Ring>,
    /// The generation and size of the outstanding `AllocBuffers`.
    pub pending: Option<(u32, i32, i32)>,
    pub generation: u32,
    pub tracker: Option<Tracker>,
    /// The content changed since it was last rendered.
    pub dirty: bool,
    /// A frame is waiting for the GPU.
    pub rendering: bool,
    /// Host configure sequence numbers of configures the client has not committed.
    pub configures: Vec<(Serial, u32)>,
    /// The host configure the committed content answers.
    pub configure_seq: u32,
    pub presented_seq: u32,
    pub sent: Sent,
    /// Requested before the host had the window.
    pub want_maximized: bool,
    pub want_fullscreen: bool,
}

impl HostWindow {
    pub fn new(role: Role, scale: f64, bounds: Rect) -> Self {
        let surface = match &role {
            Role::Toplevel(toplevel) => toplevel.wl_surface().clone(),
            Role::Popup(popup) => popup.wl_surface().clone(),
        };
        Self {
            role,
            surface,
            created: false,
            failed: false,
            scale,
            visible: true,
            resizing: false,
            fullscreen_size: None,
            bounds,
            ring: None,
            pending: None,
            generation: 0,
            tracker: None,
            dirty: false,
            rendering: false,
            configures: Vec::new(),
            configure_seq: 0,
            presented_seq: 0,
            sent: Sent::default(),
            want_maximized: false,
            want_fullscreen: false,
        }
    }

    /// Forgets everything the host knew, after its window was destroyed.
    pub fn forget_host(&mut self) {
        self.created = false;
        self.ring = None;
        self.pending = None;
        self.tracker = None;
        self.sent = Sent::default();
        self.fullscreen_size = None;
    }

    /// The part of the surface tree the window shows: the xdg window geometry,
    /// which leaves out client-side shadows.
    pub fn geometry(&self) -> Rectangle<i32, Logical> {
        geometry(&self.surface)
    }

    /// The window geometry in physical pixels.
    pub fn content_size(&self) -> Size<i32, Physical> {
        let size = self.geometry().size;
        (
            to_physical(size.w, self.scale),
            to_physical(size.h, self.scale),
        )
            .into()
    }

    /// The serial of the configure the committed state answers.
    pub fn committed_serial(&self) -> Option<Serial> {
        with_states(&self.surface, |states| match &self.role {
            Role::Toplevel(_) => states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .and_then(|data| data.lock().unwrap().current_serial),
            Role::Popup(_) => states
                .data_map
                .get::<XdgPopupSurfaceData>()
                .and_then(|data| data.lock().unwrap().current_serial),
        })
    }

    /// A popup's position relative to its parent's client origin, physical.
    pub fn popup_position(&self) -> (i32, i32) {
        with_states(&self.surface, |states| {
            states
                .data_map
                .get::<XdgPopupSurfaceData>()
                .map(|data| data.lock().unwrap().current.geometry.loc)
        })
        .map_or((0, 0), |loc| {
            (
                to_physical(loc.x, self.scale),
                to_physical(loc.y, self.scale),
            )
        })
    }

    pub fn size_limits(&self) -> ((i32, i32), (i32, i32)) {
        with_states(&self.surface, |states| {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            let limits = cached.current();
            let physical = |size: Size<i32, Logical>| {
                (
                    to_physical(size.w, self.scale),
                    to_physical(size.h, self.scale),
                )
            };
            (physical(limits.min_size), physical(limits.max_size))
        })
    }

    /// Whether the root surface covers the whole window without transparency.
    pub fn opaque(&self) -> bool {
        let geometry = self.geometry();
        with_renderer_surface_state(&self.surface, |state| {
            state
                .opaque_regions()
                .is_some_and(|regions| geometry.subtract_rects(regions.iter().copied()).is_empty())
        })
        .unwrap_or(false)
    }

    pub fn has_buffer(&self) -> bool {
        with_renderer_surface_state(&self.surface, |state| state.buffer().is_some())
            .unwrap_or(false)
    }

    /// Tells every surface of the tree its output and scale.
    pub fn apply_scale(&self, output: &Output) {
        with_surface_tree_downward(
            &self.surface,
            (),
            |_, _, _| TraversalAction::DoChildren(()),
            |surface, states, _| {
                output.enter(surface);
                // Clients without fractional scale round up and get scaled down.
                send_surface_state(surface, states, self.scale.ceil() as i32, Transform::Normal);
                with_fractional_scale(states, |scale| scale.set_preferred_scale(self.scale));
            },
            |_, _, _| true,
        );
    }
}

pub fn geometry(surface: &WlSurface) -> Rectangle<i32, Logical> {
    let bbox = bbox_from_surface_tree(surface, (0, 0));
    with_states(surface, |states| {
        states
            .cached_state
            .get::<SurfaceCachedState>()
            .current()
            .geometry
    })
    .and_then(|geometry| geometry.intersection(bbox))
    .unwrap_or(bbox)
}

/// The surface at the top of `surface`'s subsurface tree.
pub fn root_of(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

/// Whether the commit asked to hear about the next frame.
pub fn wants_frame(surface: &WlSurface) -> bool {
    with_states(surface, |states| {
        !states
            .cached_state
            .get::<SurfaceAttributes>()
            .current()
            .frame_callbacks
            .is_empty()
    })
}

/// The texture size for content of `size` pixels.
pub fn bucket(size: Size<i32, Physical>) -> (i32, i32) {
    let round = |v: i32| (v.min(MAX_SIZE) + BUCKET - 1) / BUCKET * BUCKET;
    (round(size.w), round(size.h))
}
