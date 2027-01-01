//! Mouse and keyboard messages of the windows, translated for the guest.
//!
//! Called from the window procedure; no borrow of [`INPUT`] is held across a Win32
//! call, since several of them send messages back.

use std::cell::{Cell, RefCell};

use sameframe_protocol::ToGuest;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, GetKeyboardLayoutNameW, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, ReleaseCapture,
    SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CAPITAL, VK_CONTROL, VK_F4,
    VK_MENU, VK_NUMLOCK, VK_PACKET, VK_PROCESSKEY, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageTime, MSG, PM_NOREMOVE, PeekMessageW, WM_CAPTURECHANGED, WM_INPUTLANGCHANGE,
    WM_KEYDOWN, WM_KEYFIRST, WM_KEYLAST, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SETFOCUS, WM_SYSCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
    WM_XBUTTONUP,
};

use crate::cursor;
use crate::window::{self, Intent, WindowData};

const WM_MOUSELEAVE: u32 = 0x02A3;
/// `BTN_LEFT`; right, middle, X1 and X2 follow it.
const BTN_LEFT: u32 = 0x110;

#[derive(Default)]
struct Input {
    /// Held buttons, bit `n` for evdev button `BTN_LEFT + n`.
    buttons: u8,
    /// Held keys by evdev code, as sent to the guest.
    keys: [u64; 4],
    /// The window `WM_MOUSELEAVE` was asked for.
    tracked: HWND,
    /// The Windows layout last sent to the guest.
    klid: [u16; 9],
}

thread_local! {
    static INPUT: RefCell<Input> = RefCell::default();
    /// `--xkb-layout` was given; Windows layout changes are not forwarded.
    static FIXED_LAYOUT: Cell<bool> = const { Cell::new(false) };
}

fn send(message: ToGuest) {
    window::post(Intent::Send(message));
}

/// The XKB layout and variant to start with. `forced` is `--xkb-layout L[:V]`.
pub fn initial_layout(forced: Option<&str>) -> (String, String) {
    if let Some(forced) = forced {
        FIXED_LAYOUT.set(true);
        let (layout, variant) = forced.split_once(':').unwrap_or((forced, ""));
        return (layout.into(), variant.into());
    }
    let klid = current_klid();
    INPUT.with_borrow_mut(|input| input.klid = klid);
    xkb_layout(&klid)
}

fn current_klid() -> [u16; 9] {
    let mut klid = [0; 9];
    // SAFETY: the buffer holds a KLID and its terminator.
    let _ = unsafe { GetKeyboardLayoutNameW(&mut klid) };
    klid
}

fn xkb_layout(klid: &[u16; 9]) -> (String, String) {
    let klid = String::from_utf16_lossy(&klid[..8]);
    let (layout, variant) = match klid.to_ascii_uppercase().as_str() {
        "00000409" => ("us", ""),
        "0000041F" => ("tr", ""),
        "0001041F" => ("tr", "f"),
        "00020409" => ("us", "intl"),
        "00000809" => ("gb", ""),
        "00000407" => ("de", ""),
        "0000040C" => ("fr", ""),
        "0000040A" => ("es", ""),
        "00000410" => ("it", ""),
        "00000416" => ("br", ""),
        "00000816" => ("pt", ""),
        "00000419" => ("ru", ""),
        "00000422" => ("ua", ""),
        "00000415" => ("pl", ""),
        "00000413" => ("nl", ""),
        "0000041D" => ("se", ""),
        "00000414" => ("no", ""),
        "00000406" => ("dk", ""),
        "0000040B" => ("fi", ""),
        "00000411" => ("jp", ""),
        "00000412" => ("kr", ""),
        _ => {
            eprintln!("sameframe-host: unknown keyboard layout {klid}, using us; see --xkb-layout");
            ("us", "")
        }
    };
    (layout.into(), variant.into())
}

/// Forwards a Windows layout change.
fn update_layout() {
    if FIXED_LAYOUT.get() {
        return;
    }
    let klid = current_klid();
    let changed = INPUT.with_borrow_mut(|input| std::mem::replace(&mut input.klid, klid) != klid);
    if changed {
        let (layout, variant) = xkb_layout(&klid);
        send(ToGuest::KeyboardLayout { layout, variant });
    }
}

/// The result for an input message, or `None` to leave it to Windows.
pub fn handle(
    data: &WindowData,
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    match message {
        WM_MOUSEMOVE => {
            track_leave(hwnd);
            motion(data, lparam);
        }
        WM_MOUSELEAVE => {
            let held = INPUT.with_borrow_mut(|input| {
                input.tracked = HWND::default();
                input.buttons
            });
            // A drag keeps reporting its position through the capture. Moving into
            // another of our windows, like a menu, reports there instead.
            if held == 0 && !cursor::over_our_window() {
                send(ToGuest::PointerLeave);
            }
        }
        WM_LBUTTONDOWN => button(data, hwnd, lparam, 0, true),
        WM_LBUTTONUP => button(data, hwnd, lparam, 0, false),
        WM_RBUTTONDOWN => button(data, hwnd, lparam, 1, true),
        WM_RBUTTONUP => button(data, hwnd, lparam, 1, false),
        WM_MBUTTONDOWN => button(data, hwnd, lparam, 2, true),
        WM_MBUTTONUP => button(data, hwnd, lparam, 2, false),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            // The high word is XBUTTON1 or XBUTTON2.
            let index = if wparam.0 >> 16 == 1 { 3 } else { 4 };
            button(data, hwnd, lparam, index, message == WM_XBUTTONDOWN);
            return Some(LRESULT(1));
        }
        WM_CAPTURECHANGED => release_buttons(),
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = i32::from((wparam.0 >> 16) as i16);
            let (x_v120, y_v120) = if message == WM_MOUSEWHEEL {
                // Windows counts away from the user, Wayland towards.
                (0, -delta)
            } else {
                (delta, 0)
            };
            send(ToGuest::PointerAxis { x_v120, y_v120 });
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let vk = wparam.0 as u16;
            let system = message == WM_SYSKEYDOWN || message == WM_SYSKEYUP;
            // Alt+F4 and Alt+Space stay with Windows.
            if system && (vk == VK_F4.0 || vk == VK_SPACE.0) {
                return None;
            }
            key(
                vk,
                lparam,
                message == WM_KEYDOWN || message == WM_SYSKEYDOWN,
            );
        }
        // Alt+letter would beep; Alt+Space opens the system menu.
        WM_SYSCHAR if wparam.0 != usize::from(b' ') => {}
        WM_SETFOCUS => {
            update_layout();
            // SAFETY: queries of the keyboard state.
            let toggled = |vk: u16| unsafe { GetKeyState(vk.into()) } & 1 != 0;
            send(ToGuest::KeyboardFocus {
                window: Some(data.root),
                caps_lock: toggled(VK_CAPITAL.0),
                num_lock: toggled(VK_NUMLOCK.0),
            });
        }
        WM_KILLFOCUS => {
            // The guest releases every key it holds.
            INPUT.with_borrow_mut(|input| input.keys = [0; 4]);
            send(ToGuest::KeyboardFocus {
                window: None,
                caps_lock: false,
                num_lock: false,
            });
        }
        WM_INPUTLANGCHANGE => {
            update_layout();
            return None;
        }
        _ => return None,
    }
    Some(LRESULT(0))
}

fn track_leave(hwnd: HWND) {
    let tracked = INPUT.with_borrow_mut(|input| std::mem::replace(&mut input.tracked, hwnd));
    if tracked != hwnd {
        let mut event = TRACKMOUSEEVENT {
            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        // SAFETY: a valid request for our window.
        let _ = unsafe { TrackMouseEvent(&mut event) };
    }
}

/// Sends the position of a mouse message in the root window's coordinates.
fn motion(data: &WindowData, lparam: LPARAM) {
    let (x, y) = data.origin.get();
    send(ToGuest::PointerMotion {
        window: data.root,
        x: f64::from(x + i32::from(lparam.0 as i16)),
        y: f64::from(y + i32::from((lparam.0 >> 16) as i16)),
    });
}

fn button(data: &WindowData, hwnd: HWND, lparam: LPARAM, index: u8, pressed: bool) {
    let bit = 1 << index;
    let held = INPUT.with_borrow(|input| input.buttons);
    // A release of a press that went elsewhere.
    if !pressed && held & bit == 0 {
        return;
    }
    motion(data, lparam);
    let held = if pressed { held | bit } else { held & !bit };
    INPUT.with_borrow_mut(|input| input.buttons = held);
    send(ToGuest::PointerButton {
        button: BTN_LEFT + u32::from(index),
        pressed,
    });
    // SAFETY: capture of our own window; both send WM_CAPTURECHANGED.
    unsafe {
        if pressed {
            SetCapture(hwnd);
        } else if held == 0 {
            let _ = ReleaseCapture();
        }
    }
}

/// Whether the left button is held over one of our windows.
pub fn left_down() -> bool {
    INPUT.with_borrow(|input| input.buttons & 1 != 0)
}

/// Releases every held button, as another window took the capture.
pub fn release_buttons() {
    let held = INPUT.with_borrow_mut(|input| std::mem::take(&mut input.buttons));
    for index in 0..5 {
        if held & (1 << index) != 0 {
            send(ToGuest::PointerButton {
                button: BTN_LEFT + index,
                pressed: false,
            });
        }
    }
}

fn key(vk: u16, lparam: LPARAM, pressed: bool) {
    // Injected text and IME processing have no key behind them.
    if vk == VK_PACKET.0 || vk == VK_PROCESSKEY.0 {
        return;
    }
    let mut extended = lparam.0 & (1 << 24) != 0;
    let mut scancode = ((lparam.0 >> 16) & 0xff) as u32;
    if scancode == 0 {
        // SAFETY: a plain table lookup.
        let mapped = unsafe { MapVirtualKeyW(vk.into(), MAPVK_VK_TO_VSC_EX) };
        scancode = mapped & 0xff;
        extended = mapped >> 8 == 0xe0;
    }
    if vk == VK_CONTROL.0 && !extended && before_altgr() {
        return;
    }
    let Some(evdev) = evdev(extended, scancode) else {
        return;
    };
    let (word, bit) = (evdev as usize / 64, 1 << (evdev % 64));
    let changed = INPUT.with_borrow_mut(|input| {
        let held = input.keys[word] & bit != 0;
        if pressed {
            input.keys[word] |= bit;
        } else {
            input.keys[word] &= !bit;
        }
        held != pressed
    });
    // Drops autorepeat and releases of keys the guest never saw.
    if changed {
        send(ToGuest::Key { evdev, pressed });
    }
}

/// Whether the current Control message is the one Windows makes up in front of
/// `AltGr`, which must not reach the guest.
fn before_altgr() -> bool {
    let mut next = MSG::default();
    // SAFETY: peeks at this thread's queue without removing anything.
    unsafe {
        PeekMessageW(&mut next, None, WM_KEYFIRST, WM_KEYLAST, PM_NOREMOVE).as_bool()
            && matches!(
                next.message,
                WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP
            )
            && next.wParam.0 == usize::from(VK_MENU.0)
            && next.lParam.0 & (1 << 24) != 0
            && next.time == GetMessageTime() as u32
    }
}

/// The Linux key code of a set 1 scancode.
fn evdev(extended: bool, scancode: u32) -> Option<u32> {
    Some(match (extended, scancode) {
        (false, 0x45) => 119,
        (false, 0x54) => 99,
        (false, 1..=0x58) => scancode,
        (false, 0x64..=0x6e) => scancode - 0x64 + 183,
        (false, 0x70) => 93,
        (false, 0x73) => 89,
        (false, 0x76) => 194,
        (false, 0x79) => 92,
        (false, 0x7b) => 94,
        (false, 0x7d) => 124,
        (true, 0x1c) => 96,
        (true, 0x1d) => 97,
        (true, 0x35) => 98,
        (true, 0x37) => 99,
        (true, 0x38) => 100,
        (true, 0x45) => 69,
        (true, 0x46) => 119,
        (true, 0x47) => 102,
        (true, 0x48) => 103,
        (true, 0x49) => 104,
        (true, 0x4b) => 105,
        (true, 0x4d) => 106,
        (true, 0x4f) => 107,
        (true, 0x50) => 108,
        (true, 0x51) => 109,
        (true, 0x52) => 110,
        (true, 0x53) => 111,
        (true, 0x5b) => 125,
        (true, 0x5c) => 126,
        (true, 0x5d) => 127,
        (true, 0x20) => 113,
        (true, 0x2e) => 114,
        (true, 0x30) => 115,
        (true, 0x19) => 163,
        (true, 0x22) => 164,
        (true, 0x10) => 165,
        (true, 0x24) => 166,
        _ => return None,
    })
}
