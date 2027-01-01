//! Renders dirty windows into host textures and hands finished frames to the host.

use std::time::Duration;

use anyhow::{Context, Result};
use sameframe_protocol::{ToHost, WindowId};
use smithay::backend::renderer::Bind;
use smithay::backend::renderer::damage::OutputDamageTracker;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::surface::{
    WaylandSurfaceRenderElement, render_elements_from_surface_tree,
};
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::utils::{Buffer, RendererSurfaceStateUserData};
use smithay::desktop::utils::{
    OutputPresentationFeedback, send_frames_surface_tree, take_presentation_feedback_surface_tree,
    with_surfaces_surface_tree,
};
use smithay::output::Output;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Physical, Point, Size, Transform};

use crate::fence::Waiter;
use crate::gfx::Gfx;
use crate::state::State;
use crate::window::{HostWindow, Tracker, bucket};

/// A rendered frame waiting for the GPU.
pub struct Frame {
    window: WindowId,
    generation: u32,
    index: u8,
    size: Size<i32, Physical>,
    configure_seq: u32,
    opaque: bool,
    /// The client buffers the GPU reads; released once it is done.
    _buffers: Vec<Buffer>,
}

impl State {
    /// Allocates textures and renders every window that needs it.
    pub fn render(&mut self) {
        let mut requests = Vec::new();
        for (&id, window) in &mut self.windows {
            if !window.created || window.failed || !window.dirty {
                continue;
            }
            requests.extend(allocate(id, window));
            let drawn = draw(id, window, &mut self.gfx, &self.waiter, &self.output);
            if let Err(error) = drawn {
                tracing::error!("cannot render window {id}: {error:#}");
                window.dirty = false;
            }
        }
        for request in requests {
            self.send(request);
        }
    }

    /// The GPU finished a frame: show it.
    pub fn finished(&mut self, frame: Frame) {
        let Some(window) = self.windows.get_mut(&frame.window) else {
            return;
        };
        window.rendering = false;
        if window.created {
            self.send(ToHost::Present {
                window: frame.window,
                generation: frame.generation,
                index: frame.index,
                width: frame.size.w as u32,
                height: frame.size.h as u32,
                configure_seq: frame.configure_seq,
                opaque: frame.opaque,
            });
        }
    }

    /// The host's compositor clock ticked: let visible clients draw their next frame.
    pub fn vsync(&mut self) {
        self.vsync_requested = false;
        let time = self.start.elapsed();
        for window in self.windows.values() {
            if window.created && window.visible {
                send_frames(&window.surface, &self.output, time);
            }
        }
        if let Some(cursor) = &self.cursor_surface {
            send_frames(cursor, &self.output, time);
        }
    }

    pub fn request_vsync(&mut self) {
        if !self.vsync_requested {
            self.vsync_requested = true;
            self.send(ToHost::RequestVSync);
        }
    }
}

fn send_frames(surface: &WlSurface, output: &Output, time: Duration) {
    send_frames_surface_tree(surface, output, time, None, |_, _| Some(output.clone()));
}

/// Asks for textures that fit the content. Only one request is outstanding.
fn allocate(id: WindowId, window: &mut HostWindow) -> Option<ToHost> {
    if window.pending.is_some() {
        return None;
    }
    let content = window.content_size();
    if content.w <= 0 || content.h <= 0 {
        return None;
    }
    // Exactly the screen in fullscreen: only then may Windows scan it out.
    let (mut width, mut height) = if window.fullscreen_size == Some((content.w, content.h)) {
        (content.w, content.h)
    } else {
        bucket(content)
    };
    let current = window.ring.as_ref().map(|ring| (ring.width, ring.height));
    // While resizing only grow; shrink once when the resize ends.
    if window.resizing
        && let Some((w, h)) = current
    {
        width = width.max(w);
        height = height.max(h);
    }
    if current == Some((width, height)) {
        return None;
    }
    window.generation += 1;
    window.pending = Some((window.generation, width, height));
    Some(ToHost::AllocBuffers {
        window: id,
        generation: window.generation,
        width: width as u32,
        height: height as u32,
    })
}

fn draw(
    id: WindowId,
    window: &mut HostWindow,
    gfx: &mut Gfx,
    waiter: &Waiter<Frame>,
    output: &Output,
) -> Result<()> {
    if window.rendering || !window.visible {
        return Ok(());
    }
    let geometry = window.geometry();
    let content = window.content_size();
    let scale = window.scale;
    let Some(ring) = &mut window.ring else {
        return Ok(());
    };
    let Some(index) = ring.oldest_free() else {
        return Ok(());
    };
    // Until bigger textures arrive the old ones show what fits.
    let size = Size::<i32, Physical>::from((content.w.min(ring.width), content.h.min(ring.height)));
    if size.w <= 0 || size.h <= 0 {
        window.dirty = false;
        return Ok(());
    }
    let location: Point<i32, Physical> = (Point::default() - geometry.loc)
        .to_f64()
        .to_physical_precise_round(scale);
    let elements: Vec<WaylandSurfaceRenderElement<GlesRenderer>> =
        render_elements_from_surface_tree(
            &mut gfx.renderer,
            &window.surface,
            location,
            scale,
            1.0,
            Kind::Unspecified,
        );
    let tracker = match &mut window.tracker {
        Some(tracker) if tracker.size == size && tracker.scale == scale => tracker,
        tracker => tracker.insert(Tracker {
            damage: OutputDamageTracker::new(size, scale, Transform::Normal),
            size,
            scale,
        }),
    };
    // A new configure must be presented even if nothing visible changed.
    let age = if window.configure_seq == window.presented_seq {
        ring.age(index)
    } else {
        0
    };
    let mut framebuffer = gfx
        .renderer
        .bind(&mut ring.buffers[index].dmabuf)
        .context("cannot bind a host texture")?;
    let result = tracker
        .damage
        .render_output(
            &mut gfx.renderer,
            &mut framebuffer,
            age,
            &elements,
            [0.0; 4],
        )
        .context("rendering failed")?;
    window.dirty = false;
    if result.damage.is_none() {
        return Ok(());
    }
    let sync = result.sync.clone();
    drop(framebuffer);
    let generation = ring.generation;
    ring.drew(index);
    let mut feedback = OutputPresentationFeedback::new(output);
    take_presentation_feedback_surface_tree(
        &window.surface,
        &mut feedback,
        |_, _| Some(output.clone()),
        |_, _| wp_presentation_feedback::Kind::empty(),
    );
    // One left from a present the host skipped is discarded here.
    ring.buffers[index].feedback = Some(feedback);
    window.rendering = true;
    window.presented_seq = window.configure_seq;
    let frame = Frame {
        window: id,
        generation,
        index: index as u8,
        size,
        configure_seq: window.configure_seq,
        opaque: window.opaque(),
        _buffers: sampled(&window.surface),
    };
    waiter.wait(sync, frame);
    Ok(())
}

fn sampled(surface: &WlSurface) -> Vec<Buffer> {
    let mut buffers = Vec::new();
    with_surfaces_surface_tree(surface, |_, states| {
        if let Some(state) = states.data_map.get::<RendererSurfaceStateUserData>()
            && let Some(buffer) = state.lock().unwrap().buffer()
        {
            buffers.push(buffer.clone());
        }
    });
    buffers
}
