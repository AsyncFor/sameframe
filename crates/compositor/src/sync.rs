//! `sameframe_sync_v1`: a client commits a buffer its GPU is still drawing,
//! with a fence; the commit applies once the fence signals.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Mutex;

use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, Mode, PostAction};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::wayland::compositor::{
    Barrier, CompositorHandler, add_blocker, add_pre_commit_hook, with_states,
};

use self::protocol::sameframe_sync_v1::{Request, SameframeSyncV1};
use crate::state::State;

#[allow(non_upper_case_globals, non_camel_case_types)]
mod protocol {
    use smithay::reexports::wayland_server;
    use smithay::reexports::wayland_server::protocol::*;

    pub mod __interfaces {
        use smithay::reexports::wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/sameframe-sync-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("protocols/sameframe-sync-v1.xml");
}

/// The fence of a surface's next commit.
#[derive(Default)]
struct Pending(Mutex<Option<OwnedFd>>);

pub fn create_global(display: &DisplayHandle) {
    display.create_global::<State, SameframeSyncV1, ()>(1, ());
}

/// Makes commits of `surface` wait for the fence set for them.
pub fn watch(surface: &WlSurface) {
    add_pre_commit_hook::<State, _>(surface, wait_for_fence);
}

fn wait_for_fence(state: &mut State, _: &DisplayHandle, surface: &WlSurface) {
    let fence = with_states(surface, |states| {
        let pending = states.data_map.get::<Pending>()?;
        pending.0.lock().ok()?.take()
    });
    let Some(fence) = fence else {
        return;
    };
    if signaled(&fence) {
        return;
    }
    let barrier = Barrier::new(false);
    add_blocker(surface, barrier.clone());
    let (signal, surface) = (barrier.clone(), surface.clone());
    let watched = state.handle.insert_source(
        Generic::new(fence, Interest::READ, Mode::Level),
        move |_, _, state: &mut State| {
            signal.signal();
            if let Some(client) = surface.client() {
                let display = state.display.clone();
                state
                    .client_compositor_state(&client)
                    .blocker_cleared(state, &display);
            }
            Ok(PostAction::Remove)
        },
    );
    if let Err(error) = watched {
        tracing::warn!("cannot wait for a client's fence: {error}");
        barrier.signal();
    }
}

fn signaled(fence: &OwnedFd) -> bool {
    let mut poll = libc::pollfd {
        fd: fence.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd, no waiting.
    unsafe { libc::poll(&mut poll, 1, 0) == 1 && poll.revents & libc::POLLIN != 0 }
}

impl GlobalDispatch<SameframeSyncV1, ()> for State {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<SameframeSyncV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<SameframeSyncV1, ()> for State {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &SameframeSyncV1,
        request: Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        match request {
            Request::SetAcquireFence { surface, fence } => with_states(&surface, |states| {
                states
                    .data_map
                    .insert_if_missing_threadsafe(Pending::default);
                if let Some(Ok(mut pending)) = states.data_map.get::<Pending>().map(|p| p.0.lock())
                {
                    *pending = Some(fence);
                }
            }),
            Request::Destroy => {}
        }
    }
}
