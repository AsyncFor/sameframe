use sameframe_protocol::{Popup, ToHost, WindowId};
use smithay::backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state};
use smithay::backend::renderer::{BufferType, buffer_type};
use smithay::reexports::wayland_server::Client;
use smithay::reexports::wayland_server::protocol::{wl_buffer, wl_surface::WlSurface};
use smithay::wayland::buffer::BufferHandler;
use smithay::wayland::compositor::{
    CompositorClientState, CompositorHandler, CompositorState, get_parent, is_sync_subsurface,
    with_states,
};
use smithay::wayland::shm::{ShmHandler, ShmState};
use smithay::{delegate_compositor, delegate_shm};

use crate::state::{ClientState, State};
use crate::window::{Role, wants_frame};

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("every client is inserted with ClientState")
            .compositor
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        log_buffer_type(surface);
        self.popups.commit(surface);
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(parent) = get_parent(&root) {
                root = parent;
            }
            if let Some(id) = self.window_of(&root) {
                self.committed(id);
            }
        }
        self.cursor_committed(surface);
        if wants_frame(surface) {
            self.request_vsync();
        }
    }
}
delegate_compositor!(State);

impl State {
    /// The root surface of window `id` applied a commit.
    fn committed(&mut self, id: WindowId) {
        let Some(window) = self.windows.get_mut(&id) else {
            return;
        };
        window.apply_scale(&self.output);
        let toplevel = match &window.role {
            Role::Toplevel(toplevel) => toplevel,
            Role::Popup(popup) => {
                if !popup.is_initial_configure_sent() {
                    if let Err(error) = popup.send_configure() {
                        tracing::warn!("cannot configure a popup: {error}");
                    }
                    return;
                }
                self.popup_committed(id);
                return;
            }
        };
        if !toplevel.is_initial_configure_sent() {
            toplevel.send_configure();
            return;
        }
        if let Some(serial) = window.committed_serial() {
            while let Some(&(sent, seq)) = window.configures.first()
                && sent <= serial
            {
                window.configure_seq = seq;
                window.configures.remove(0);
            }
        }
        if !window.has_buffer() {
            // Unmapped: the host window goes until the client draws again.
            if window.created {
                window.forget_host();
                self.send(ToHost::Destroy { window: id });
            }
            return;
        }
        if window.failed {
            return;
        }
        window.dirty = true;
        let limits = window.size_limits();
        let changed = !window.created || window.sent.limits != limits;
        window.sent.limits = limits;
        if !window.created {
            window.created = true;
            self.announce(id);
        }
        if changed {
            let (min, max) = limits;
            self.send(ToHost::SizeLimits {
                window: id,
                min,
                max,
            });
        }
    }
}

impl State {
    fn popup_committed(&mut self, id: WindowId) {
        let Some(window) = self.windows.get(&id) else {
            return;
        };
        let Role::Popup(popup) = &window.role else {
            return;
        };
        let parent = popup
            .get_parent_surface()
            .and_then(|parent| self.window_of(&parent))
            .filter(|parent| self.windows[parent].created);
        let (has_buffer, position) = (window.has_buffer(), window.popup_position());
        let Some(window) = self.windows.get_mut(&id) else {
            return;
        };
        if !has_buffer {
            if window.created {
                window.forget_host();
                self.send(ToHost::Destroy { window: id });
            }
            return;
        }
        // A popup shows once its parent does.
        let Some(parent) = parent else {
            return;
        };
        if window.failed {
            return;
        }
        window.dirty = true;
        let moved = window.sent.position != position;
        window.sent.position = position;
        let (x, y) = position;
        if !window.created {
            window.created = true;
            self.send(ToHost::Create {
                window: id,
                popup: Some(Popup { parent, x, y }),
            });
        } else if moved {
            self.send(ToHost::Reposition { window: id, x, y });
        }
    }
}

/// Marks a surface whose buffer type was logged.
struct Logged;

/// Tells once per surface whether the client shares GPU buffers or copies.
fn log_buffer_type(surface: &WlSurface) {
    let kind = with_renderer_surface_state(surface, |state| {
        state.buffer().and_then(|buffer| buffer_type(buffer))
    })
    .flatten();
    let kind = match kind {
        Some(BufferType::Dma) => "dmabuf",
        Some(BufferType::Shm) => "shm",
        _ => return,
    };
    if with_states(surface, |states| {
        states.data_map.insert_if_missing_threadsafe(|| Logged)
    }) {
        tracing::info!("client buffer: {kind}");
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm
    }
}
delegate_shm!(State);
