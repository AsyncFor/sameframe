//! Wire protocol between the Windows host and the WSL2 compositor.
//!
//! Every frame is a `u32` little-endian length followed by a postcard payload.
//! All wire geometry is in **physical pixels**; only the compositor converts to
//! logical coordinates.

use std::fmt;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const VERSION: u32 = 3;
pub const PORT: u32 = 44100;
/// Number of shared textures per window.
pub const RING: usize = 3;
pub const MAX_FRAME: usize = 16 << 20;

pub type WindowId = u32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Screen {
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub refresh_mhz: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Popup {
    pub parent: WindowId,
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Cursor {
    Hidden,
    /// A `wp_cursor_shape_device_v1.shape` value.
    Shape(u32),
    /// Premultiplied BGRA rows, `width * height * 4` bytes.
    Image {
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
        argb: Vec<u8>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ToGuest {
    Hello {
        version: u32,
        token: [u8; 32],
        screen: Screen,
        xkb_layout: String,
        xkb_variant: String,
    },
    Buffers {
        window: WindowId,
        generation: u32,
        tokens: [u64; RING],
    },
    BuffersLost {
        window: WindowId,
        generation: u32,
    },
    AllocFailed {
        window: WindowId,
        generation: u32,
    },
    Released {
        window: WindowId,
        generation: u32,
        index: u8,
    },
    /// The buffer was handed to the Windows compositor.
    Presented {
        window: WindowId,
        generation: u32,
        index: u8,
        /// Windows showed the window's last reported frame without composing it.
        direct: bool,
    },
    VSync,
    Configure {
        window: WindowId,
        seq: u32,
        size: Option<(i32, i32)>,
        scale: f64,
        activated: bool,
        maximized: bool,
        fullscreen: bool,
        resizing: bool,
        bounds: Rect,
    },
    Visibility {
        window: WindowId,
        visible: bool,
    },
    Close {
        window: WindowId,
    },
    DismissPopups,
    PointerMotion {
        window: WindowId,
        x: f64,
        y: f64,
    },
    PointerLeave,
    PointerButton {
        button: u32,
        pressed: bool,
    },
    PointerAxis {
        x_v120: i32,
        y_v120: i32,
    },
    /// Raw mouse movement while the pointer is constrained, in mouse counts.
    RelativeMotion {
        dx: f64,
        dy: f64,
    },
    Key {
        evdev: u32,
        pressed: bool,
    },
    KeyboardFocus {
        window: Option<WindowId>,
        caps_lock: bool,
        num_lock: bool,
    },
    KeyboardLayout {
        layout: String,
        variant: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToHost {
    HelloAck {
        version: u32,
        renderer: String,
    },
    Create {
        window: WindowId,
        popup: Option<Popup>,
    },
    Reposition {
        window: WindowId,
        x: i32,
        y: i32,
    },
    Title {
        window: WindowId,
        title: String,
    },
    AppId {
        window: WindowId,
        app_id: String,
    },
    /// The toplevel a dialog belongs to.
    Parent {
        window: WindowId,
        parent: Option<WindowId>,
    },
    Decorated {
        window: WindowId,
        server_side: bool,
    },
    /// 0 means unlimited.
    SizeLimits {
        window: WindowId,
        min: (i32, i32),
        max: (i32, i32),
    },
    AllocBuffers {
        window: WindowId,
        generation: u32,
        width: u32,
        height: u32,
    },
    Present {
        window: WindowId,
        generation: u32,
        index: u8,
        width: u32,
        height: u32,
        configure_seq: u32,
        opaque: bool,
    },
    Destroy {
        window: WindowId,
    },
    RequestVSync,
    Move {
        window: WindowId,
    },
    Resize {
        window: WindowId,
        edges: u32,
    },
    SetMaximized {
        window: WindowId,
        on: bool,
    },
    SetFullscreen {
        window: WindowId,
        on: bool,
    },
    Minimize {
        window: WindowId,
    },
    Cursor(Cursor),
    /// How the pointer is held for the window; see [`Constraint`].
    Constrain {
        window: WindowId,
        constraint: Constraint,
    },
}

/// A pointer constraint. Positions are physical pixels from the window's client
/// origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Constraint {
    /// Released; the cursor is put at `warp`, if given.
    Free { warp: Option<(i32, i32)> },
    /// The cursor stays where it is; only relative motion is reported.
    Locked,
    /// The cursor stays inside the rectangle.
    Confined(Rect),
}

/// Logical to physical pixels.
pub fn to_physical(logical: i32, scale: f64) -> i32 {
    (f64::from(logical) * scale).round() as i32
}

/// The smallest logical value whose physical size covers `physical`.
pub fn to_logical(physical: i32, scale: f64) -> i32 {
    let mut logical = ((f64::from(physical) - 0.5) / scale).ceil() as i32;
    while to_physical(logical - 1, scale) >= physical {
        logical -= 1;
    }
    while to_physical(logical, scale) < physical {
        logical += 1;
    }
    logical
}

/// Frames rendered by `doctor --stage loop`; halfway the buffers are reallocated.
pub const DOCTOR_FRAMES: u32 = 300;

/// The color the guest renders into frame `frame` of `doctor --stage loop`, as `[r, g, b]`.
pub fn doctor_color(frame: u32) -> [u8; 3] {
    // Odd steps make neighbouring frames differ in every channel.
    [
        (frame * 37) as u8,
        (frame * 91 + 85) as u8,
        (frame * 151 + 170) as u8,
    ]
}

#[derive(Debug)]
pub enum Error {
    /// A frame longer than [`MAX_FRAME`]; the connection must be dropped.
    TooLong(usize),
    Codec(postcard::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::TooLong(len) => write!(f, "frame of {len} bytes exceeds {MAX_FRAME}"),
            Error::Codec(err) => write!(f, "malformed frame: {err}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<postcard::Error> for Error {
    fn from(err: postcard::Error) -> Self {
        Error::Codec(err)
    }
}

struct Append<'a>(&'a mut Vec<u8>);

impl postcard::ser_flavors::Flavor for Append<'_> {
    type Output = ();

    fn try_push(&mut self, byte: u8) -> postcard::Result<()> {
        self.0.push(byte);
        Ok(())
    }

    fn try_extend(&mut self, bytes: &[u8]) -> postcard::Result<()> {
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn finalize(self) -> postcard::Result<()> {
        Ok(())
    }
}

/// Appends one frame to `out`. On error `out` is left as it was.
pub fn encode<T: Serialize>(message: &T, out: &mut Vec<u8>) -> Result<(), Error> {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    let result = postcard::serialize_with_flavor(message, Append(out))
        .map_err(Error::Codec)
        .and_then(|()| {
            let len = out.len() - start - 4;
            if len > MAX_FRAME {
                Err(Error::TooLong(len))
            } else {
                out[start..start + 4].copy_from_slice(&(len as u32).to_le_bytes());
                Ok(())
            }
        });
    if result.is_err() {
        out.truncate(start);
    }
    result
}

/// Reassembles frames from a byte stream.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
    /// Start of the first unconsumed frame in `buf`.
    pos: usize,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete message, or `None` until more bytes arrive.
    // Not an `Iterator`: the item type is chosen per call and errors are fatal.
    #[allow(clippy::should_implement_trait)]
    pub fn next<T: DeserializeOwned>(&mut self) -> Result<Option<T>, Error> {
        let pending = &self.buf[self.pos..];
        let Some((header, rest)) = pending.split_first_chunk::<4>() else {
            return Ok(None);
        };
        let len = u32::from_le_bytes(*header) as usize;
        if len > MAX_FRAME {
            return Err(Error::TooLong(len));
        }
        let Some(payload) = rest.get(..len) else {
            return Ok(None);
        };
        let message = postcard::from_bytes(payload)?;
        self.pos += 4 + len;
        Ok(Some(message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title(window: WindowId) -> ToHost {
        ToHost::Title {
            window,
            title: "terminal — ğşıİ".into(),
        }
    }

    #[test]
    fn frame_split_at_every_byte_boundary() {
        let mut wire = Vec::new();
        encode(&title(7), &mut wire).unwrap();
        for split in 0..=wire.len() {
            let mut decoder = Decoder::default();
            decoder.push(&wire[..split]);
            if split < wire.len() {
                assert_eq!(decoder.next::<ToHost>().unwrap(), None, "split {split}");
            }
            decoder.push(&wire[split..]);
            assert_eq!(decoder.next::<ToHost>().unwrap(), Some(title(7)));
            assert_eq!(decoder.next::<ToHost>().unwrap(), None);
        }
    }

    #[test]
    fn two_frames_in_one_push() {
        let mut wire = Vec::new();
        encode(&title(1), &mut wire).unwrap();
        encode(&ToHost::RequestVSync, &mut wire).unwrap();
        let mut decoder = Decoder::default();
        decoder.push(&wire);
        assert_eq!(decoder.next::<ToHost>().unwrap(), Some(title(1)));
        assert_eq!(
            decoder.next::<ToHost>().unwrap(),
            Some(ToHost::RequestVSync)
        );
        assert_eq!(decoder.next::<ToHost>().unwrap(), None);
    }

    #[test]
    fn constraint_and_relative_motion_round_trip() {
        let mut wire = Vec::new();
        let constraints = [
            Constraint::Free {
                warp: Some((-3, 900)),
            },
            Constraint::Locked,
            Constraint::Confined(Rect {
                x: 8,
                y: 31,
                w: 1920,
                h: 1080,
            }),
        ];
        let sent = constraints.map(|constraint| ToHost::Constrain {
            window: 3,
            constraint,
        });
        for message in &sent {
            encode(message, &mut wire).unwrap();
        }
        let motion = ToGuest::RelativeMotion { dx: -2.5, dy: 14.0 };
        let mut back = Vec::new();
        encode(&motion, &mut back).unwrap();

        let mut decoder = Decoder::default();
        decoder.push(&wire);
        for message in sent {
            assert_eq!(decoder.next::<ToHost>().unwrap(), Some(message));
        }
        let mut decoder = Decoder::default();
        decoder.push(&back);
        assert_eq!(decoder.next::<ToGuest>().unwrap(), Some(motion));
    }

    #[test]
    fn oversize_length_is_rejected_before_the_payload_arrives() {
        let mut decoder = Decoder::default();
        decoder.push(&(MAX_FRAME as u32 + 1).to_le_bytes());
        assert!(matches!(decoder.next::<ToHost>(), Err(Error::TooLong(_))));
    }

    #[test]
    fn oversize_message_is_not_encoded() {
        let cursor = ToHost::Cursor(Cursor::Image {
            width: 2048,
            height: 2048,
            hot_x: 0,
            hot_y: 0,
            argb: vec![0; MAX_FRAME],
        });
        let mut wire = vec![1, 2, 3];
        assert!(matches!(encode(&cursor, &mut wire), Err(Error::TooLong(_))));
        assert_eq!(wire, [1, 2, 3]);
    }

    #[test]
    fn logical_round_trip_at_fractional_scales() {
        for scale in [1.0, 1.25, 1.5, 1.75] {
            for logical in -50..4000 {
                assert_eq!(to_logical(to_physical(logical, scale), scale), logical);
            }
            for physical in -50..7000 {
                let logical = to_logical(physical, scale);
                assert!(to_physical(logical, scale) >= physical);
                assert!(to_physical(logical - 1, scale) < physical);
            }
        }
    }
}
