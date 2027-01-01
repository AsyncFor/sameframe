//! The cursor the client asked for, as the host can show it.

use std::sync::Mutex;

use sameframe_protocol::{Cursor, ToHost};
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::input::pointer::{CursorIcon, CursorImageAttributes, CursorImageStatus};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::protocol::{wl_shm, wl_surface::WlSurface};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shm::with_buffer_contents;

use crate::state::State;

/// Windows shows no larger cursors.
const MAX_SIZE: i32 = 256;
/// `wp_cursor_shape_device_v1.shape.default`.
const DEFAULT_SHAPE: u32 = 1;

impl State {
    pub fn set_cursor(&mut self, status: CursorImageStatus) {
        self.cursor_surface = match &status {
            CursorImageStatus::Surface(surface) if surface.is_alive() => {
                self.output.enter(surface);
                Some(surface.clone())
            }
            _ => None,
        };
        let cursor = match status {
            CursorImageStatus::Hidden => Cursor::Hidden,
            CursorImageStatus::Named(icon) => Cursor::Shape(shape(icon)),
            CursorImageStatus::Surface(surface) => image(&surface),
        };
        self.send(ToHost::Cursor(cursor));
    }

    /// An animated or newly drawn cursor surface.
    pub fn cursor_committed(&mut self, surface: &WlSurface) {
        if self.cursor_surface.as_ref() == Some(surface) {
            let cursor = image(surface);
            self.send(ToHost::Cursor(cursor));
        }
    }
}

/// The surface's shared memory buffer as an image; other buffers show as the arrow.
fn image(surface: &WlSurface) -> Cursor {
    let hotspot = with_states(surface, |states| {
        states
            .data_map
            .get::<Mutex<CursorImageAttributes>>()
            .map(|attributes| attributes.lock().unwrap().hotspot)
            .unwrap_or_default()
    });
    let image = with_renderer_surface_state(surface, |state| {
        let buffer = state.buffer()?;
        let scale = state.buffer_scale();
        with_buffer_contents(buffer, |pointer, length, data| {
            let opaque = match data.format {
                wl_shm::Format::Argb8888 => false,
                wl_shm::Format::Xrgb8888 => true,
                _ => return None,
            };
            let (width, height, stride) = (data.width, data.height, data.stride);
            if !(1..=MAX_SIZE).contains(&width) || !(1..=MAX_SIZE).contains(&height) {
                return None;
            }
            let end = i64::from(data.offset) + i64::from(stride) * i64::from(height);
            if data.offset < 0 || stride < width * 4 || end > length as i64 {
                return None;
            }
            let mut argb = Vec::with_capacity((width * height * 4) as usize);
            for row in 0..height {
                // SAFETY: the checks above keep every row inside the pool.
                let row = unsafe {
                    std::slice::from_raw_parts(
                        pointer.add((data.offset + row * stride) as usize),
                        width as usize * 4,
                    )
                };
                argb.extend_from_slice(row);
            }
            if opaque {
                for pixel in argb.as_chunks_mut::<4>().0 {
                    pixel[3] = 255;
                }
            }
            Some(Cursor::Image {
                width: width as u32,
                height: height as u32,
                hot_x: hotspot.x * scale,
                hot_y: hotspot.y * scale,
                argb,
            })
        })
        .ok()
        .flatten()
    })
    .flatten();
    image.unwrap_or(Cursor::Shape(DEFAULT_SHAPE))
}

/// The `wp_cursor_shape_device_v1.shape` value of an icon.
fn shape(icon: CursorIcon) -> u32 {
    match icon {
        CursorIcon::ContextMenu => 2,
        CursorIcon::Help => 3,
        CursorIcon::Pointer => 4,
        CursorIcon::Progress => 5,
        CursorIcon::Wait => 6,
        CursorIcon::Cell => 7,
        CursorIcon::Crosshair => 8,
        CursorIcon::Text => 9,
        CursorIcon::VerticalText => 10,
        CursorIcon::Alias => 11,
        CursorIcon::Copy => 12,
        CursorIcon::Move => 13,
        CursorIcon::NoDrop => 14,
        CursorIcon::NotAllowed => 15,
        CursorIcon::Grab => 16,
        CursorIcon::Grabbing => 17,
        CursorIcon::EResize => 18,
        CursorIcon::NResize => 19,
        CursorIcon::NeResize => 20,
        CursorIcon::NwResize => 21,
        CursorIcon::SResize => 22,
        CursorIcon::SeResize => 23,
        CursorIcon::SwResize => 24,
        CursorIcon::WResize => 25,
        CursorIcon::EwResize => 26,
        CursorIcon::NsResize => 27,
        CursorIcon::NeswResize => 28,
        CursorIcon::NwseResize => 29,
        CursorIcon::ColResize => 30,
        CursorIcon::RowResize => 31,
        CursorIcon::AllScroll => 32,
        CursorIcon::ZoomIn => 33,
        CursorIcon::ZoomOut => 34,
        _ => DEFAULT_SHAPE,
    }
}
