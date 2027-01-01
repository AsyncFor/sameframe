//! The cursor over the windows, as the guest asks for it.

use std::cell::Cell;

use anyhow::{Context, Result, bail};
use sameframe_protocol::Cursor;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::GetCapture;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, GetCursorPos, GetWindowThreadProcessId, HCURSOR, HICON,
    ICONINFO, IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO,
    IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, LoadCursorW,
    SetCursor, WindowFromPoint,
};
use windows::core::PCWSTR;

thread_local! {
    static CURRENT: Cell<HCURSOR> = Cell::new(system(IDC_ARROW));
    /// The cursor made from an image, to destroy once replaced.
    static CUSTOM: Cell<Option<HICON>> = const { Cell::new(None) };
}

/// The cursor for `WM_SETCURSOR`; null hides it.
pub fn current() -> HCURSOR {
    CURRENT.get()
}

pub fn set(cursor: &Cursor) -> Result<()> {
    let (next, custom) = match cursor {
        Cursor::Hidden => (HCURSOR::default(), None),
        Cursor::Shape(shape) => (system(shape_id(*shape)), None),
        Cursor::Image {
            width,
            height,
            hot_x,
            hot_y,
            argb,
        } => {
            let icon = create(*width, *height, *hot_x, *hot_y, argb)?;
            (HCURSOR(icon.0), Some(icon))
        }
    };
    CURRENT.set(next);
    if over_our_window() {
        // SAFETY: a valid or null cursor.
        unsafe { SetCursor(Some(next)) };
    }
    if let Some(old) = CUSTOM.replace(custom) {
        // SAFETY: no longer set or referenced.
        let _ = unsafe { DestroyIcon(old) };
    }
    Ok(())
}

/// Whether the mouse is over, or captured by, a window of this thread.
pub fn over_our_window() -> bool {
    // SAFETY: plain queries.
    unsafe {
        if !GetCapture().is_invalid() {
            return true;
        }
        let mut point = POINT::default();
        GetCursorPos(&mut point).is_ok()
            && GetWindowThreadProcessId(WindowFromPoint(point), None) == GetCurrentThreadId()
    }
}

fn system(id: PCWSTR) -> HCURSOR {
    // SAFETY: a system cursor, never destroyed.
    unsafe { LoadCursorW(None, id) }.unwrap_or_default()
}

/// The Windows cursor closest to a `wp_cursor_shape_device_v1.shape`.
fn shape_id(shape: u32) -> PCWSTR {
    match shape {
        3 => IDC_HELP,
        4 | 16 | 17 => IDC_HAND,
        5 => IDC_APPSTARTING,
        6 => IDC_WAIT,
        7 | 8 => IDC_CROSS,
        9 | 10 => IDC_IBEAM,
        13 | 32 => IDC_SIZEALL,
        14 | 15 => IDC_NO,
        18 | 25 | 26 | 30 => IDC_SIZEWE,
        19 | 22 | 27 | 31 => IDC_SIZENS,
        20 | 24 | 28 => IDC_SIZENESW,
        21 | 23 | 29 => IDC_SIZENWSE,
        _ => IDC_ARROW,
    }
}

/// A cursor from premultiplied BGRA rows.
fn create(width: u32, height: u32, hot_x: i32, hot_y: i32, argb: &[u8]) -> Result<HICON> {
    if width == 0 || height == 0 || argb.len() != width as usize * height as usize * 4 {
        bail!("malformed {width}x{height} cursor image");
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative for rows from the top.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: the DIB holds width * height pixels, which are written before use;
    // the bitmaps are copied by CreateIconIndirect and deleted afterwards.
    unsafe {
        let mut bits = std::ptr::null_mut();
        let color = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .context("cannot create the cursor bitmap")?;
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u8>(), argb.len());
        // Windows wants straight alpha.
        for (out, pixel) in pixels
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(argb.as_chunks::<4>().0)
        {
            let alpha = u32::from(pixel[3]);
            for channel in 0..3 {
                out[channel] = (u32::from(pixel[channel]) * 255)
                    .checked_div(alpha)
                    .map_or(0, |value| value.min(255) as u8);
            }
            out[3] = pixel[3];
        }
        // The alpha channel decides; the mask stays empty.
        let zeros = vec![0u8; (width.div_ceil(16) * 2 * height) as usize];
        let mask = CreateBitmap(
            width as i32,
            height as i32,
            1,
            1,
            Some(zeros.as_ptr().cast()),
        );
        let icon = CreateIconIndirect(&ICONINFO {
            fIcon: false.into(),
            xHotspot: hot_x.clamp(0, width as i32 - 1) as u32,
            yHotspot: hot_y.clamp(0, height as i32 - 1) as u32,
            hbmMask: mask,
            hbmColor: color,
        });
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon.context("cannot create the cursor")
    }
}
