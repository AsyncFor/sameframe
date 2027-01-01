use smithay::desktop::{
    PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy, find_popup_root_surface,
    get_popup_toplevel_coords,
};
use smithay::input::Seat;
use smithay::input::pointer::Focus;
use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::{self, ResizeEdge};
use smithay::reexports::wayland_server::protocol::{wl_output::WlOutput, wl_seat::WlSeat};
use smithay::utils::{Rectangle, Serial};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::decoration::XdgDecorationHandler;
use smithay::wayland::shell::xdg::{
    PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
    XdgToplevelSurfaceData,
};
use smithay::{delegate_xdg_decoration, delegate_xdg_shell};
use sameframe_protocol::{ToHost, WindowId, to_logical};

use crate::state::State;
use crate::window::{HostWindow, Role};

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let window = HostWindow::new(
            Role::Toplevel(surface),
            self.screen.scale,
            self.screen_bounds(),
        );
        self.add_window(window);
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.window_of(surface.wl_surface()) {
            self.remove_window(id);
        }
    }

    fn title_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.created_window(&surface) {
            self.send(ToHost::Title {
                window: id,
                title: title(&surface),
            });
        }
    }

    fn app_id_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.created_window(&surface) {
            self.send(ToHost::AppId {
                window: id,
                app_id: app_id(&surface),
            });
        }
    }

    fn parent_changed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.created_window(&surface) {
            let parent = self.parent_of(&surface);
            self.send(ToHost::Parent { window: id, parent });
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        surface.with_pending_state(|state| state.geometry = positioner.get_geometry());
        let parent = surface
            .get_parent_surface()
            .and_then(|parent| self.window_of(&parent))
            .and_then(|id| self.windows.get(&id));
        let (scale, bounds) = parent.map_or_else(
            || (self.screen.scale, self.screen_bounds()),
            |parent| (parent.scale, parent.bounds),
        );
        self.add_window(HostWindow::new(Role::Popup(surface.clone()), scale, bounds));
        self.unconstrain(&surface);
        if let Err(error) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            tracing::warn!("cannot track a popup: {error}");
        }
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        if let Some(id) = self.window_of(surface.wl_surface()) {
            self.remove_window(id);
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain(&surface);
        surface.send_repositioned(token);
    }

    fn grab(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let popup = PopupKind::Xdg(surface);
        let Ok(root) = find_popup_root_surface(&popup) else {
            return;
        };
        let Ok(mut grab) = self.popups.grab_popup(root, popup, &seat, serial) else {
            return;
        };
        if let Some(keyboard) = seat.get_keyboard() {
            if keyboard.is_grabbed()
                && !(keyboard.has_grab(serial)
                    || grab.previous_serial().is_none_or(|s| keyboard.has_grab(s)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || pointer.has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
    }

    fn move_request(&mut self, surface: ToplevelSurface, _seat: WlSeat, _serial: Serial) {
        // The host only starts the move while the button is still down.
        if let Some(id) = self.created_window(&surface) {
            self.send(ToHost::Move { window: id });
        }
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _seat: WlSeat,
        _serial: Serial,
        edges: ResizeEdge,
    ) {
        if let Some(id) = self.created_window(&surface) {
            self.send(ToHost::Resize {
                window: id,
                edges: edges.into(),
            });
        }
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.maximize(&surface, true);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.maximize(&surface, false);
    }

    fn fullscreen_request(&mut self, surface: ToplevelSurface, _output: Option<WlOutput>) {
        self.fullscreen(&surface, true);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.fullscreen(&surface, false);
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.created_window(&surface) {
            self.send(ToHost::Minimize { window: id });
        }
    }
}
delegate_xdg_shell!(State);

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.set_decoration(&toplevel, DecorationMode::ServerSide);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        self.set_decoration(&toplevel, mode);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.set_decoration(&toplevel, DecorationMode::ServerSide);
    }
}
delegate_xdg_decoration!(State);

impl State {
    fn set_decoration(&mut self, toplevel: &ToplevelSurface, mode: DecorationMode) {
        toplevel.with_pending_state(|state| state.decoration_mode = Some(mode));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
        if let Some(id) = self.created_window(toplevel) {
            self.send(ToHost::Decorated {
                window: id,
                server_side: mode == DecorationMode::ServerSide,
            });
        }
    }

    fn created_window(&self, toplevel: &ToplevelSurface) -> Option<WindowId> {
        self.window_of(toplevel.wl_surface())
            .filter(|id| self.windows[id].created)
    }

    fn parent_of(&self, toplevel: &ToplevelSurface) -> Option<WindowId> {
        toplevel
            .parent()
            .and_then(|parent| self.window_of(&parent))
            .filter(|id| self.windows[id].created)
    }

    /// Asks the host to maximize; before the window exists, once it does.
    fn maximize(&mut self, toplevel: &ToplevelSurface, on: bool) {
        let Some(id) = self.window_of(toplevel.wl_surface()) else {
            return;
        };
        if !self.windows[&id].created {
            if let Some(window) = self.windows.get_mut(&id) {
                window.want_maximized = on;
            }
            return;
        }
        // Every request needs a configure, even one that changes nothing.
        if toplevel
            .current_state()
            .states
            .contains(xdg_toplevel::State::Maximized)
            == on
        {
            toplevel.send_configure();
        }
        self.send(ToHost::SetMaximized { window: id, on });
    }

    fn fullscreen(&mut self, toplevel: &ToplevelSurface, on: bool) {
        let Some(id) = self.window_of(toplevel.wl_surface()) else {
            return;
        };
        if !self.windows[&id].created {
            if let Some(window) = self.windows.get_mut(&id) {
                window.want_fullscreen = on;
            }
            return;
        }
        if toplevel
            .current_state()
            .states
            .contains(xdg_toplevel::State::Fullscreen)
            == on
        {
            toplevel.send_configure();
        }
        self.send(ToHost::SetFullscreen { window: id, on });
    }

    /// Keeps a popup inside the monitor's work area.
    fn unconstrain(&mut self, popup: &PopupSurface) {
        let kind = PopupKind::Xdg(popup.clone());
        let Some(window) = find_popup_root_surface(&kind)
            .ok()
            .and_then(|root| self.window_of(&root))
            .and_then(|id| self.windows.get(&id))
        else {
            return;
        };
        let (scale, bounds) = (window.scale, window.bounds);
        let mut target = Rectangle::new(
            (to_logical(bounds.x, scale), to_logical(bounds.y, scale)).into(),
            (to_logical(bounds.w, scale), to_logical(bounds.h, scale)).into(),
        );
        target.loc -= get_popup_toplevel_coords(&kind);
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    /// Closes every popup, as the user moved on.
    pub fn dismiss_popups(&mut self) {
        let popups: Vec<PopupSurface> = self
            .windows
            .values()
            .rev()
            .filter_map(|window| match &window.role {
                Role::Popup(popup) => Some(popup.clone()),
                Role::Toplevel(_) => None,
            })
            .collect();
        let Some(oldest) = popups.last() else {
            return;
        };
        let root = find_popup_root_surface(&PopupKind::Xdg(oldest.clone())).ok();
        let time = self.start.elapsed().as_millis() as u32;
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        if let Some(pointer) = self.seat.get_pointer()
            && pointer.is_grabbed()
        {
            pointer.unset_grab(self, serial, time);
        }
        if let Some(keyboard) = self.seat.get_keyboard()
            && keyboard.is_grabbed()
        {
            keyboard.unset_grab(self);
            keyboard.set_focus(self, root, serial);
        }
        for popup in popups {
            popup.send_popup_done();
        }
    }

    /// Creates the host window of a toplevel that showed its first buffer.
    pub fn announce(&mut self, id: WindowId) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        let Role::Toplevel(toplevel) = &window.role else {
            return;
        };
        let toplevel = toplevel.clone();
        let (want_maximized, want_fullscreen) = (window.want_maximized, window.want_fullscreen);
        let server_side = toplevel
            .with_pending_state(|state| state.decoration_mode == Some(DecorationMode::ServerSide));
        self.send(ToHost::Create {
            window: id,
            popup: None,
        });
        self.send(ToHost::Decorated {
            window: id,
            server_side,
        });
        self.send(ToHost::Title {
            window: id,
            title: title(&toplevel),
        });
        self.send(ToHost::AppId {
            window: id,
            app_id: app_id(&toplevel),
        });
        if let Some(parent) = self.parent_of(&toplevel) {
            self.send(ToHost::Parent {
                window: id,
                parent: Some(parent),
            });
        }
        if want_maximized {
            self.send(ToHost::SetMaximized {
                window: id,
                on: true,
            });
        }
        if want_fullscreen {
            self.send(ToHost::SetFullscreen {
                window: id,
                on: true,
            });
        }
    }
}

fn title(toplevel: &ToplevelSurface) -> String {
    with_states(toplevel.wl_surface(), |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|data| data.lock().unwrap().title.clone())
            .unwrap_or_default()
    })
}

fn app_id(toplevel: &ToplevelSurface) -> String {
    with_states(toplevel.wl_surface(), |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|data| data.lock().unwrap().app_id.clone())
            .unwrap_or_default()
    })
}
