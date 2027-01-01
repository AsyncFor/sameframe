//! Pointer and keyboard events from the host.
//!
//! Each toplevel has its own coordinate space: logical surface coordinates, with
//! the window geometry origin at the host window's client origin. The host reports
//! positions over popups in their toplevel's space.

use sameframe_protocol::{Constraint, Rect, ToHost, WindowId};
use smithay::backend::input::{Axis, AxisSource, ButtonState, KeyState};
use smithay::desktop::{PopupManager, WindowSurfaceType, utils::under_from_surface_tree};
use smithay::input::keyboard::{FilterResult, Keycode, XkbConfig};
use smithay::input::pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Physical, Point, Rectangle, SERIAL_COUNTER, Size};
use smithay::wayland::compositor::{RectangleKind, RegionAttributes};
use smithay::wayland::pointer_constraints::{PointerConstraint, with_pointer_constraint};

use crate::state::State;
use crate::window::{HostWindow, Role, root_of};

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
        self.pointer_under.clone_from(&under);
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
        self.pointer_under = None;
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

    /// Raw mouse counts; games want them without acceleration.
    pub fn relative_motion(&mut self, dx: f64, dy: f64) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let delta = Point::from((dx, dy));
        let event = RelativeMotionEvent {
            delta,
            delta_unaccel: delta,
            utime: self.start.elapsed().as_micros() as u64,
        };
        pointer.relative_motion(self, self.pointer_under.clone(), &event);
        pointer.frame(self);
    }

    /// Tells the host how the pointer is constrained, if that changed. Smithay
    /// has no callback for a destroyed constraint, so this runs on every
    /// iteration of the event loop.
    pub fn sync_constraint(&mut self) {
        let wanted = self.wanted_constraint();
        if wanted == self.constraint {
            return;
        }
        let previous = std::mem::replace(&mut self.constraint, wanted);
        if let Some((window, constraint)) = wanted {
            if constraint == Constraint::Locked {
                self.hint = None;
            }
            self.send(ToHost::Constrain { window, constraint });
        } else if let Some((window, _)) = previous {
            let warp = self.hint.take();
            self.send(ToHost::Constrain {
                window,
                constraint: Constraint::Free { warp },
            });
        }
    }

    /// The constraint of the surface with the pointer, activated or deactivated
    /// by whether its window has the keyboard focus.
    fn wanted_constraint(&mut self) -> Option<(WindowId, Constraint)> {
        let pointer = self.seat.get_pointer()?;
        let surface = pointer.current_focus()?;
        let root = root_of(&surface);
        let id = self.window_of(&root)?;
        let focused = self.seat.get_keyboard()?.current_focus() == Some(root);
        let window = self.windows.get(&id)?;
        let origin = self.surface_origin(window, &surface)?;
        // Read before the constraint's lock on the surface, which these take too.
        let offset = origin - window.geometry().loc.to_f64();
        let (content, scale) = (window.content_size(), window.scale);
        let pointer_at = (pointer.current_location() - origin).to_i32_floor();
        with_pointer_constraint(&surface, &pointer, |constraint| {
            let constraint = constraint?;
            if !focused {
                if constraint.is_active() {
                    constraint.deactivate();
                }
                return None;
            }
            if !constraint.is_active() {
                if constraint
                    .region()
                    .is_some_and(|region| !region.contains(pointer_at))
                {
                    return None;
                }
                constraint.activate();
            }
            Some(match &*constraint {
                PointerConstraint::Locked(_) => Constraint::Locked,
                PointerConstraint::Confined(confined) => {
                    Constraint::Confined(confined_area(confined.region(), offset, scale, content))
                }
            })
        })
        .map(|constraint| (id, constraint))
    }

    /// A locked client draws its cursor at `location` of `surface`.
    pub fn cursor_hint(&mut self, surface: &WlSurface, location: Point<f64, Logical>) {
        let Some(window) = self
            .window_of(&root_of(surface))
            .and_then(|id| self.windows.get(&id))
        else {
            return;
        };
        let Some(origin) = self.surface_origin(window, surface) else {
            return;
        };
        let point = origin + location - window.geometry().loc.to_f64();
        self.hint = Some((
            (point.x * window.scale).round() as i32,
            (point.y * window.scale).round() as i32,
        ));
    }

    /// Where `surface` of `window` is in its toplevel's coordinates.
    fn surface_origin(
        &self,
        window: &HostWindow,
        surface: &WlSurface,
    ) -> Option<Point<f64, Logical>> {
        match &self.pointer_under {
            Some((under, origin)) if under == surface => Some(*origin),
            _ => (window.surface == *surface).then(Point::default),
        }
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
        // Now, so that a focus lost and regained at once still reaches the host.
        self.sync_constraint();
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

/// The bounding box of a confinement region in client pixels, within the
/// content; all of it without a region. `offset` moves surface coordinates to
/// the window geometry's origin.
fn confined_area(
    region: Option<&RegionAttributes>,
    offset: Point<f64, Logical>,
    scale: f64,
    content: Size<i32, Physical>,
) -> Rect {
    let bounds = region.and_then(|region| {
        region
            .rects
            .iter()
            .filter(|(kind, _)| matches!(kind, RectangleKind::Add))
            .map(|&(_, rect)| rect)
            .reduce(Rectangle::merge)
    });
    let Some(bounds) = bounds else {
        return Rect {
            x: 0,
            y: 0,
            w: content.w,
            h: content.h,
        };
    };
    let physical = |logical: i32, offset: f64, max: i32| {
        ((f64::from(logical) + offset) * scale)
            .round()
            .clamp(0.0, f64::from(max)) as i32
    };
    let end = bounds.loc + bounds.size.to_point();
    let (x, y) = (
        physical(bounds.loc.x, offset.x, content.w),
        physical(bounds.loc.y, offset.y, content.h),
    );
    Rect {
        x,
        y,
        w: physical(end.x, offset.x, content.w) - x,
        h: physical(end.y, offset.y, content.h) - y,
    }
}
