//! Pointer and keyboard events from the host.
//!
//! Each toplevel has its own coordinate space: logical surface coordinates, with
//! the window geometry origin at the host window's client origin. The host reports
//! positions over popups in their toplevel's space.

use sameframe_protocol::WindowId;
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::desktop::{PopupManager, WindowSurfaceType, utils::under_from_surface_tree};
use smithay::input::keyboard::{FilterResult, Keycode, XkbConfig};
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, SERIAL_COUNTER};

use crate::state::State;
use crate::window::Role;

const KEY_CAPSLOCK: u32 = 58;
const KEY_NUMLOCK: u32 = 69;

impl State {
    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    /// `x` and `y` are physical pixels from the client origin of the toplevel.
    pub fn pointer_motion(&mut self, id: WindowId, x: f64, y: f64) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        let origin = window.geometry().loc.to_f64();
        let location = origin + Point::from((x / window.scale, y / window.scale));
        let under = surface_under(&window.surface, location);
        let time = self.time();
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        pointer.motion(
            self,
            under,
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
    }

    pub fn pointer_leave(&mut self) {
        let time = self.time();
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let location = pointer.current_location();
        pointer.motion(
            self,
            None,
            &MotionEvent {
                location,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
    }

    pub fn pointer_button(&mut self, button: u32, pressed: bool) {
        let time = self.time();
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        pointer.button(
            self,
            &ButtonEvent {
                button,
                state: if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
    }

    /// Wheel steps in 1/120 of a detent, positive down and right.
    pub fn pointer_axis(&mut self, x_v120: i32, y_v120: i32) {
        let time = self.time();
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let mut frame = AxisFrame::new(time).source(AxisSource::Wheel);
        for (axis, v120) in [(Axis::Horizontal, x_v120), (Axis::Vertical, y_v120)] {
            if v120 != 0 {
                // One detent scrolls 15 units, as libinput reports it.
                frame = frame
                    .value(axis, f64::from(v120) * 15.0 / 120.0)
                    .v120(axis, v120);
            }
        }
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    pub fn key(&mut self, evdev: u32, pressed: bool) {
        let time = self.time();
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        keyboard.input::<(), _>(
            self,
            Keycode::new(evdev + 8),
            if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
            SERIAL_COUNTER.next_serial(),
            time,
            |_, _, _| FilterResult::Forward,
        );
    }

    pub fn keyboard_focus(&mut self, focus: Option<WindowId>, caps_lock: bool, num_lock: bool) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if focus.is_none() {
            // Their releases go to another Windows application.
            for key in keyboard.pressed_keys() {
                self.key(key.raw() - 8, false);
            }
        }
        for (&id, window) in &self.windows {
            if let Role::Toplevel(toplevel) = &window.role {
                let active = focus == Some(id);
                toplevel.with_pending_state(|state| {
                    if active {
                        state.states.set(xdg_toplevel::State::Activated);
                    } else {
                        state.states.unset(xdg_toplevel::State::Activated);
                    }
                });
                if toplevel.is_initial_configure_sent() {
                    toplevel.send_pending_configure();
                }
            }
        }
        let surface = focus
            .and_then(|id| self.windows.get(&id))
            .map(|window| window.surface.clone());
        let focused = surface.is_some();
        keyboard.set_focus(self, surface, SERIAL_COUNTER.next_serial());
        if focused {
            let state = keyboard.modifier_state();
            for (key, wanted, current) in [
                (KEY_CAPSLOCK, caps_lock, state.caps_lock),
                (KEY_NUMLOCK, num_lock, state.num_lock),
            ] {
                if wanted != current {
                    self.key(key, true);
                    self.key(key, false);
                }
            }
        }
    }

    pub fn keyboard_layout(&mut self, layout: &str, variant: &str) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let config = XkbConfig {
            layout,
            variant,
            ..Default::default()
        };
        if let Err(error) = keyboard.set_xkb_config(self, config) {
            tracing::warn!("cannot use XKB layout {layout:?} {variant:?}: {error:?}");
        }
    }
}

/// The surface at `point` in the toplevel's coordinates, popups first, with the
/// surface's own origin.
fn surface_under(
    root: &WlSurface,
    point: Point<f64, Logical>,
) -> Option<(WlSurface, Point<f64, Logical>)> {
    let origin = crate::window::geometry(root).loc;
    PopupManager::popups_for_surface(root)
        .find_map(|(popup, location)| {
            under_from_surface_tree(
                popup.wl_surface(),
                point,
                origin + location - popup.geometry().loc,
                WindowSurfaceType::ALL,
            )
        })
        .or_else(|| under_from_surface_tree(root, point, (0, 0), WindowSurfaceType::ALL))
        .map(|(surface, location)| (surface, location.to_f64()))
}
