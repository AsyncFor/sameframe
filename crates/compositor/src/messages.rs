//! What the host asks of the compositor.

use std::time::Duration;

use anyhow::{Result, bail};
use sameframe_protocol::{Rect, ToGuest, ToHost, WindowId, to_logical};
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::utils::{Clock, Monotonic};
use smithay::wayland::presentation::Refresh;

use crate::buffers::Ring;
use crate::state::State;
use crate::window::Role;

/// The host's view of a toplevel.
struct Configure {
    seq: u32,
    size: Option<(i32, i32)>,
    scale: f64,
    activated: bool,
    maximized: bool,
    fullscreen: bool,
    resizing: bool,
    bounds: Rect,
}

impl State {
    pub fn host_message(&mut self, message: ToGuest) -> Result<()> {
        match message {
            ToGuest::Hello { .. } => bail!("a second Hello"),
            ToGuest::Buffers {
                window,
                generation,
                tokens,
            } => self.buffers(window, generation, tokens),
            ToGuest::BuffersLost { window, generation } => {
                if let Some(w) = self.windows.get_mut(&window)
                    && (w.ring.as_ref().is_some_and(|r| r.generation == generation)
                        || w.pending.is_some_and(|p| p.0 == generation))
                {
                    w.ring = None;
                    w.pending = None;
                    w.tracker = None;
                    w.dirty = true;
                }
            }
            ToGuest::AllocFailed { window, generation } => {
                if self
                    .windows
                    .get(&window)
                    .is_some_and(|w| w.pending.is_some_and(|p| p.0 == generation))
                {
                    tracing::error!("the host cannot share textures for window {window}");
                    self.give_up(window);
                }
            }
            ToGuest::Released {
                window,
                generation,
                index,
            } => {
                if let Some(ring) = self.windows.get_mut(&window).and_then(|w| w.ring.as_mut())
                    && ring.generation == generation
                {
                    ring.release(index);
                }
            }
            ToGuest::Presented {
                window,
                generation,
                index,
                direct,
            } => self.presented(window, generation, index, direct),
            ToGuest::VSync => self.vsync(),
            ToGuest::Configure {
                window,
                seq,
                size,
                scale,
                activated,
                maximized,
                fullscreen,
                resizing,
                bounds,
            } => self.configure(
                window,
                Configure {
                    seq,
                    size,
                    scale,
                    activated,
                    maximized,
                    fullscreen,
                    resizing,
                    bounds,
                },
            ),
            ToGuest::Visibility { window, visible } => {
                if let Some(w) = self.windows.get_mut(&window) {
                    w.visible = visible;
                    if visible {
                        w.dirty = true;
                        // Frame callbacks held while hidden are due now.
                        self.request_vsync();
                    }
                }
            }
            ToGuest::Close { window } => self.close(window),
            ToGuest::PointerMotion { window, x, y } => self.pointer_motion(window, x, y),
            ToGuest::PointerLeave => self.pointer_leave(),
            ToGuest::PointerButton { button, pressed } => self.pointer_button(button, pressed),
            ToGuest::PointerAxis { x_v120, y_v120 } => self.pointer_axis(x_v120, y_v120),
            ToGuest::Key { evdev, pressed } => self.key(evdev, pressed),
            ToGuest::KeyboardFocus {
                window,
                caps_lock,
                num_lock,
            } => self.keyboard_focus(window, caps_lock, num_lock),
            ToGuest::KeyboardLayout { layout, variant } => {
                self.keyboard_layout(&layout, &variant);
            }
            ToGuest::DismissPopups => self.dismiss_popups(),
            ToGuest::RelativeMotion { dx, dy } => self.relative_motion(dx, dy),
        }
        Ok(())
    }

    fn close(&mut self, id: WindowId) {
        match self.windows.get(&id).map(|w| &w.role) {
            Some(Role::Toplevel(toplevel)) => toplevel.send_close(),
            Some(Role::Popup(popup)) => popup.send_popup_done(),
            None => {}
        }
    }

    /// Closes a window the host cannot show, and does not retry.
    fn give_up(&mut self, id: WindowId) {
        self.close(id);
        if let Some(window) = self.windows.get_mut(&id) {
            window.failed = true;
            if window.created {
                window.forget_host();
                self.send(ToHost::Destroy { window: id });
            }
        }
    }

    fn buffers(&mut self, id: WindowId, generation: u32, tokens: [u64; sameframe_protocol::RING]) {
        let pending = self
            .windows
            .get(&id)
            .and_then(|w| w.pending)
            .filter(|p| p.0 == generation);
        let Some((_, width, height)) = pending else {
            // The window is gone or asked for something else: claim and drop.
            for token in tokens {
                let _ = self.claim.claim(token);
            }
            return;
        };
        match Ring::import(&self.claim, generation, width, height, tokens) {
            Ok(ring) => {
                if let Some(window) = self.windows.get_mut(&id) {
                    window.ring = Some(ring);
                    window.pending = None;
                    window.dirty = true;
                }
            }
            Err(error) => {
                tracing::error!("cannot import the textures of window {id}: {error:#}");
                self.give_up(id);
            }
        }
    }

    /// Tells the client that its frame reached the Windows compositor.
    fn presented(&mut self, id: WindowId, generation: u32, index: u8, direct: bool) {
        let Some(ring) = self.windows.get_mut(&id).and_then(|w| w.ring.as_mut()) else {
            return;
        };
        if ring.generation != generation {
            return;
        }
        let buffer = ring.buffers.get_mut(usize::from(index));
        let Some(mut feedback) = buffer.and_then(|buffer| buffer.feedback.take()) else {
            return;
        };
        let refresh_mhz = self
            .output
            .current_mode()
            .map_or(60_000, |mode| mode.refresh);
        let kind = if direct {
            wp_presentation_feedback::Kind::ZeroCopy
        } else {
            wp_presentation_feedback::Kind::empty()
        };
        feedback.presented(
            Clock::<Monotonic>::new().now(),
            Refresh::fixed(Duration::from_secs_f64(1000.0 / f64::from(refresh_mhz))),
            0,
            kind,
        );
    }

    fn configure(&mut self, id: WindowId, configure: Configure) {
        let Some(window) = self.windows.get_mut(&id) else {
            return;
        };
        let scale = configure.scale;
        if window.scale != scale {
            window.scale = scale;
            window.apply_scale(&self.output);
        }
        window.resizing = configure.resizing;
        window.fullscreen_size = configure.size.filter(|_| configure.fullscreen);
        window.bounds = configure.bounds;
        window.dirty = true;
        let Role::Toplevel(toplevel) = &window.role else {
            return;
        };
        toplevel.with_pending_state(|state| {
            state.size = configure
                .size
                .map(|(w, h)| (to_logical(w, scale), to_logical(h, scale)).into());
            state.bounds = Some(
                (
                    to_logical(configure.bounds.w, scale),
                    to_logical(configure.bounds.h, scale),
                )
                    .into(),
            );
            for (flag, on) in [
                (xdg_toplevel::State::Activated, configure.activated),
                (xdg_toplevel::State::Maximized, configure.maximized),
                (xdg_toplevel::State::Fullscreen, configure.fullscreen),
                (xdg_toplevel::State::Resizing, configure.resizing),
            ] {
                if on {
                    state.states.set(flag);
                } else {
                    state.states.unset(flag);
                }
            }
        });
        if !toplevel.is_initial_configure_sent() {
            return;
        }
        match toplevel.send_pending_configure() {
            Some(serial) => window.configures.push((serial, configure.seq)),
            // Nothing new for the client: the last configure answers this one too.
            None => match window.configures.last_mut() {
                Some(last) => last.1 = configure.seq,
                None => window.configure_seq = configure.seq,
            },
        }
    }
}
