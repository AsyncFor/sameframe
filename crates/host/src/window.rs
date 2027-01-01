//! Native windows and their window procedure.
//!
//! The procedure never touches the UI state: it reads the [`WindowData`] of its
//! window and queues [`Intent`]s, which the message window processes. Win32 calls
//! made while processing can therefore send messages back without re-entering it.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use anyhow::{Context, Result};
use sameframe_protocol::{Rect, ToGuest, WindowId};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmExtendFrameIntoClientArea,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, GWL_EXSTYLE, GWL_STYLE,
    GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, GetWindowRect, HTBOTTOM, HTBOTTOMLEFT,
    HTBOTTOMRIGHT, HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IDC_ARROW, IsZoomed,
    LoadCursorW, MA_NOACTIVATE, MINMAXINFO, NCCALCSIZE_PARAMS, PostMessageW, RegisterClassExW,
    SM_CXPADDEDBORDER, SM_CXSIZEFRAME, SM_CYSIZEFRAME, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetCursor, SetWindowLongPtrW, SetWindowPos,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATEAPP, WM_APP, WM_CLOSE, WM_DPICHANGED,
    WM_ENTERSIZEMOVE, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_MOUSEACTIVATE, WM_MOVE,
    WM_NCCALCSIZE, WM_NCCREATE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_SETCURSOR,
    WM_SETTINGCHANGE, WM_SIZE, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::cursor;
use crate::input;

/// Wakes the message window to process queued intents and events.
pub const WM_WAKE: u32 = WM_APP;

const CLASS: PCWSTR = w!("sameframe-window");
/// Resize borders of windows without a native frame, in logical pixels.
const BORDER: i32 = 5;

/// What a window procedure or another thread asks the UI to do.
pub enum Intent {
    Close(WindowId),
    /// Input for the guest.
    Send(ToGuest),
    /// The window was resized, maximized, restored or minimized.
    Size(WindowId),
    /// The window moved outside a move loop.
    Moved(WindowId),
    /// A move or resize loop started or ended.
    SizeMove(WindowId, bool),
    DpiChanged(WindowId),
    ThemeChanged,
    /// The compositor clock ticked.
    Tick,
}

#[derive(Default)]
struct Queue {
    intents: VecDeque<Intent>,
    /// The window processing them.
    target: Cell<HWND>,
}

thread_local! {
    static QUEUE: RefCell<Queue> = RefCell::default();
}

/// Sets the message window that processes this thread's intents.
pub fn set_target(target: HWND) {
    QUEUE.with_borrow(|queue| queue.target.set(target));
}

pub fn push(intent: Intent) {
    QUEUE.with_borrow_mut(|queue| queue.intents.push_back(intent));
}

/// Queues an intent and wakes the message window.
pub fn post(intent: Intent) {
    push(intent);
    let target = QUEUE.with_borrow(|queue| queue.target.get());
    // SAFETY: posting to our own window.
    let _ = unsafe { PostMessageW(Some(target), WM_WAKE, WPARAM(0), LPARAM(0)) };
}

pub fn next_intent() -> Option<Intent> {
    QUEUE.with_borrow_mut(|queue| queue.intents.pop_front())
}

/// The state of a window its procedure reads.
pub struct WindowData {
    pub id: WindowId,
    /// The toplevel whose coordinate space the window is in.
    pub root: WindowId,
    /// The client origin in that space, in physical pixels.
    pub origin: Cell<(i32, i32)>,
    pub popup: bool,
    /// Windows draws the title bar and borders.
    pub decorated: Cell<bool>,
    pub fullscreen: Cell<bool>,
    /// A move or resize loop runs.
    pub sizing: Cell<bool>,
    /// Minimum and maximum client size, physical; 0 is unlimited.
    pub limits: Cell<((i32, i32), (i32, i32))>,
}

impl WindowData {
    pub fn toplevel(id: WindowId) -> Rc<Self> {
        Self::new(id, id, (0, 0), false)
    }

    pub fn popup(id: WindowId, root: WindowId, origin: (i32, i32)) -> Rc<Self> {
        Self::new(id, root, origin, true)
    }

    fn new(id: WindowId, root: WindowId, origin: (i32, i32), popup: bool) -> Rc<Self> {
        Rc::new(Self {
            id,
            root,
            origin: Cell::new(origin),
            popup,
            decorated: Cell::new(true),
            fullscreen: Cell::new(false),
            sizing: Cell::new(false),
            limits: Cell::default(),
        })
    }

    /// Whether the window rectangle is larger than the client area.
    fn framed(&self) -> bool {
        !self.popup && self.decorated.get()
    }
}

pub fn register_class() -> Result<()> {
    // SAFETY: the class refers to a static name and procedure.
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(windows::core::Error::from_thread()).context("cannot register the class");
        }
    }
    Ok(())
}

/// A hidden window showing only what DirectComposition puts in it. Popups are
/// owned by their parent, never activate and keep square corners.
pub fn create(data: Rc<WindowData>, owner: Option<HWND>) -> Result<HWND> {
    let popup = data.popup;
    let (style, extended) = if popup {
        (
            WS_POPUP,
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
        )
    } else {
        (WS_OVERLAPPEDWINDOW, WS_EX_NOREDIRECTIONBITMAP)
    };
    let data = Rc::into_raw(data);
    // SAFETY: WM_NCCREATE takes over the reference; on failure it is reclaimed there.
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let hwnd = CreateWindowExW(
            extended,
            CLASS,
            PCWSTR::null(),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            owner,
            None,
            Some(instance),
            Some(data.cast()),
        )
        .context("cannot create a window")?;
        if popup {
            let corners = DWMWCP_DONOTROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                std::ptr::from_ref(&corners).cast(),
                size_of_val(&corners) as u32,
            );
        }
        Ok(hwnd)
    }
}

/// Switches between the native frame and a bare window keeping the shadow.
pub fn set_decorated(hwnd: HWND, data: &WindowData, decorated: bool) -> Result<()> {
    data.decorated.set(decorated);
    let margins = MARGINS {
        cyBottomHeight: i32::from(!decorated),
        ..Default::default()
    };
    // SAFETY: attributes of our own window; the frame change resends WM_NCCALCSIZE.
    unsafe {
        DwmExtendFrameIntoClientArea(hwnd, &margins)?;
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
    }
    Ok(())
}

fn data<'a>(hwnd: HWND) -> Option<&'a WindowData> {
    // SAFETY: the pointer is the Rc stored at WM_NCCREATE, released at WM_NCDESTROY.
    unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowData).as_ref() }
}

unsafe extern "system" fn procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_NCCREATE => {
            // SAFETY: lparam of WM_NCCREATE is a CREATESTRUCTW.
            unsafe {
                let create = &*(lparam.0 as *const CREATESTRUCTW);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            }
        }
        WM_NCDESTROY => {
            // SAFETY: releases the reference taken in `create`, exactly once.
            unsafe {
                let pointer = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *const WindowData;
                if !pointer.is_null() {
                    drop(Rc::from_raw(pointer));
                }
            }
        }
        _ => {
            if let Some(data) = data(hwnd)
                && let Some(result) = handle(data, hwnd, message, wparam, lparam)
            {
                return result;
            }
        }
    }
    // SAFETY: forwarding the message unchanged.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn handle(
    data: &WindowData,
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    let id = data.id;
    match message {
        WM_CLOSE => {
            // The application decides; the window goes when it destroys its surface.
            post(Intent::Close(id));
            Some(LRESULT(0))
        }
        WM_ERASEBKGND => Some(LRESULT(1)),
        WM_SETCURSOR if lparam.0 as u16 == HTCLIENT as u16 => {
            // SAFETY: a valid or null cursor.
            unsafe { SetCursor(Some(cursor::current())) };
            Some(LRESULT(1))
        }
        WM_SIZE if !data.popup => {
            post(Intent::Size(id));
            None
        }
        WM_MOVE if !data.popup && !data.sizing.get() => {
            post(Intent::Moved(id));
            None
        }
        WM_ENTERSIZEMOVE | WM_EXITSIZEMOVE => {
            let entering = message == WM_ENTERSIZEMOVE;
            data.sizing.set(entering);
            if entering {
                post(Intent::Send(ToGuest::DismissPopups));
            }
            post(Intent::SizeMove(id, entering));
            Some(LRESULT(0))
        }
        // A click on the title bar or losing the application ends menus.
        WM_NCLBUTTONDOWN => {
            post(Intent::Send(ToGuest::DismissPopups));
            None
        }
        WM_ACTIVATEAPP if wparam.0 == 0 => {
            post(Intent::Send(ToGuest::DismissPopups));
            None
        }
        WM_MOUSEACTIVATE if data.popup => Some(LRESULT(MA_NOACTIVATE as isize)),
        WM_DPICHANGED if !data.popup => {
            // SAFETY: lparam is the suggested window rectangle.
            unsafe {
                let r = &*(lparam.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            post(Intent::DpiChanged(id));
            Some(LRESULT(0))
        }
        WM_SETTINGCHANGE if !data.popup => {
            post(Intent::ThemeChanged);
            None
        }
        WM_GETMINMAXINFO if !data.popup => {
            // SAFETY: lparam is a MINMAXINFO prefilled with the defaults.
            let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            limit(data, hwnd, info);
            Some(LRESULT(0))
        }
        WM_NCCALCSIZE if !data.popup && !data.decorated.get() && wparam.0 != 0 => {
            // SAFETY: queries of our window; lparam is an NCCALCSIZE_PARAMS.
            unsafe {
                // A maximized window reaches past the screen by its frame; one made
                // fullscreen from there is still zoomed but covers exactly the screen.
                if IsZoomed(hwnd).as_bool() && !data.fullscreen.get() {
                    let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
                    let dpi = GetDpiForWindow(hwnd);
                    let padding = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                    let x = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + padding;
                    let y = GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + padding;
                    let rect = &mut params.rgrc[0];
                    rect.left += x;
                    rect.right -= x;
                    rect.top += y;
                    rect.bottom -= y;
                }
            }
            Some(LRESULT(0))
        }
        WM_NCHITTEST
            if !data.popup
                && !data.decorated.get()
                && !data.fullscreen.get()
                // SAFETY: a query of our window.
                && !unsafe { IsZoomed(hwnd) }.as_bool() =>
        {
            Some(LRESULT(hit_test(hwnd, lparam) as isize))
        }
        _ => input::handle(data, hwnd, message, wparam, lparam),
    }
}

/// The resize borders of a window without a native frame.
fn hit_test(hwnd: HWND, lparam: LPARAM) -> u32 {
    let (x, y) = (
        i32::from(lparam.0 as i16),
        i32::from((lparam.0 >> 16) as i16),
    );
    let mut rect = RECT::default();
    // SAFETY: a query of our window.
    let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    let border = (f64::from(BORDER) * scale(hwnd)).round() as i32;
    let (left, right) = (x < rect.left + border, x >= rect.right - border);
    let (top, bottom) = (y < rect.top + border, y >= rect.bottom - border);
    match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, ..) => HTLEFT,
        (_, true, ..) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (_, _, _, true) => HTBOTTOM,
        _ => HTCLIENT,
    }
}

fn limit(data: &WindowData, hwnd: HWND, info: &mut MINMAXINFO) {
    let (min, max) = data.limits.get();
    let (mut dx, mut dy) = (0, 0);
    if data.framed() {
        let mut frame = RECT::default();
        if adjust(hwnd, &mut frame).is_ok() {
            (dx, dy) = (frame.right - frame.left, frame.bottom - frame.top);
        }
    }
    if min.0 > 0 {
        info.ptMinTrackSize.x = min.0 + dx;
    }
    if min.1 > 0 {
        info.ptMinTrackSize.y = min.1 + dy;
    }
    if max.0 > 0 {
        info.ptMaxTrackSize.x = max.0 + dx;
    }
    if max.1 > 0 {
        info.ptMaxTrackSize.y = max.1 + dy;
    }
}

/// Grows a client rectangle by the window's native frame.
fn adjust(hwnd: HWND, rect: &mut RECT) -> windows::core::Result<()> {
    // SAFETY: queries of our window.
    unsafe {
        AdjustWindowRectExForDpi(
            rect,
            WINDOW_STYLE(GetWindowLongPtrW(hwnd, GWL_STYLE) as u32),
            false,
            WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32),
            GetDpiForWindow(hwnd),
        )
    }
}

pub fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: a query of our window.
    let _ = unsafe { GetClientRect(hwnd, &mut rect) };
    (rect.right, rect.bottom)
}

/// Resizes the window so its client area is `width` x `height` physical pixels.
pub fn set_client_size(hwnd: HWND, data: &WindowData, width: i32, height: i32) -> Result<()> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    if data.framed() {
        adjust(hwnd, &mut rect)?;
    }
    // SAFETY: resizes our window.
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            rect.right - rect.left,
            rect.bottom - rect.top,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
    }
    Ok(())
}

/// The screen position of the client area's top left corner.
pub fn client_origin(hwnd: HWND) -> POINT {
    let mut origin = POINT::default();
    // SAFETY: a query of our window.
    let _ = unsafe { ClientToScreen(hwnd, &mut origin) };
    origin
}

pub fn scale(hwnd: HWND) -> f64 {
    // SAFETY: a query of our window.
    f64::from(unsafe { GetDpiForWindow(hwnd) }) / 96.0
}

/// The window's monitor and its work area, in screen coordinates.
pub fn monitor(hwnd: HWND) -> MONITORINFO {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: queries of our window's monitor.
    unsafe {
        let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
    }
    info
}

/// The work area of the window's monitor, relative to its client origin.
pub fn bounds(hwnd: HWND) -> Rect {
    let work = monitor(hwnd).rcWork;
    let origin = client_origin(hwnd);
    Rect {
        x: work.left - origin.x,
        y: work.top - origin.y,
        w: work.right - work.left,
        h: work.bottom - work.top,
    }
}
