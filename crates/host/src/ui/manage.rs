//! Window management: both directions of size, state, decorations and popups.

use anyhow::{Context, Result};
use sameframe_protocol::{Popup, Rect, ToGuest, WindowId};
use windows::Win32::Foundation::{LPARAM, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, ReleaseCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GWLP_HWNDPARENT, GetCursorPos, GetWindowLongPtrW, GetWindowPlacement, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    HWND_TOP, IsIconic, IsZoomed, PostMessageW, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
    SetWindowLongPtrW, SetWindowPlacement, SetWindowPos, ShowWindow, WINDOWPLACEMENT,
    WM_NCLBUTTONDOWN, WS_OVERLAPPEDWINDOW, WS_POPUP,
};

use super::{Ui, Window, attach};
use crate::input;
use crate::theme;
use crate::window::{self, WindowData};

/// What a `Configure` told the guest, to skip repeats.
#[derive(Clone, Copy, PartialEq)]
pub struct Configured {
    size: Option<(i32, i32)>,
    scale: f64,
    activated: bool,
    maximized: bool,
    fullscreen: bool,
    resizing: bool,
    bounds: Rect,
}

fn zoomed(window: &Window) -> bool {
    // SAFETY: a query of our window.
    unsafe { IsZoomed(window.hwnd) }.as_bool()
}

fn iconic(window: &Window) -> bool {
    // SAFETY: a query of our window.
    unsafe { IsIconic(window.hwnd) }.as_bool()
}

impl Window {
    /// Whether the window takes the size of its content.
    pub fn follows_content(&self, configure_seq: u32) -> bool {
        self.data.popup
            || (!zoomed(self)
                && !iconic(self)
                && self.restore.is_none()
                && !self.data.sizing.get()
                // The guest answered the last configure.
                && (!self.shown || configure_seq == self.configure_seq))
    }
}

impl Ui {
    pub(super) fn create_toplevel(&mut self, id: WindowId) -> Result<()> {
        let data = WindowData::toplevel(id);
        let hwnd = window::create(data.clone(), None)?;
        theme::apply(hwnd);
        let mut window = Window::new(hwnd, data);
        attach(&mut window, &self.gpu, &self.composition, &self.poster)?;
        self.windows.insert(id, window);
        self.configure(id);
        Ok(())
    }

    pub(super) fn create_popup(&mut self, id: WindowId, popup: Popup) -> Result<()> {
        let parent = self
            .windows
            .get(&popup.parent)
            .context("the popup's parent does not exist")?;
        let (x, y) = parent.data.origin.get();
        let data = WindowData::popup(id, parent.data.root, (x + popup.x, y + popup.y));
        let hwnd = window::create(data.clone(), Some(parent.hwnd))?;
        let mut window = Window::new(hwnd, data);
        window.popup = Some((popup.parent, popup.x, popup.y));
        attach(&mut window, &self.gpu, &self.composition, &self.poster)?;
        self.windows.insert(id, window);
        self.place_popup(id)
    }

    pub(super) fn reposition(&mut self, id: WindowId, x: i32, y: i32) -> Result<()> {
        let Some((parent, ..)) = self.windows.get(&id).and_then(|w| w.popup) else {
            return Ok(());
        };
        let Some((px, py)) = self.windows.get(&parent).map(|p| p.data.origin.get()) else {
            return Ok(());
        };
        if let Some(w) = self.windows.get_mut(&id) {
            w.popup = Some((parent, x, y));
            w.data.origin.set((px + x, py + y));
        }
        self.place_popup(id)
    }

    fn place_popup(&self, id: WindowId) -> Result<()> {
        let Some(w) = self.windows.get(&id) else {
            return Ok(());
        };
        let Some((parent, x, y)) = w.popup else {
            return Ok(());
        };
        let Some(parent) = self.windows.get(&parent) else {
            return Ok(());
        };
        let origin = window::client_origin(parent.hwnd);
        // SAFETY: moves our own window.
        unsafe {
            SetWindowPos(
                w.hwnd,
                None,
                origin.x + x,
                origin.y + y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        Ok(())
    }

    pub(super) fn destroy(&mut self, id: WindowId) {
        let Some(window) = self.windows.remove(&id) else {
            return;
        };
        // Windows destroys owned windows with their owner; the guest decides that.
        for other in self.windows.values() {
            // SAFETY: our own windows.
            unsafe {
                if GetWindowLongPtrW(other.hwnd, GWLP_HWNDPARENT) == window.hwnd.0 as isize {
                    SetWindowLongPtrW(other.hwnd, GWLP_HWNDPARENT, 0);
                }
            }
        }
    }

    pub(super) fn set_parent(&mut self, id: WindowId, parent: Option<WindowId>) {
        let owner = parent
            .and_then(|parent| self.windows.get(&parent))
            .map_or(0, |parent| parent.hwnd.0 as isize);
        if let Some(w) = self.windows.get(&id) {
            // SAFETY: our own windows.
            unsafe { SetWindowLongPtrW(w.hwnd, GWLP_HWNDPARENT, owner) };
        }
    }

    /// Tells the guest the window's size and state, if they changed.
    pub(super) fn configure(&mut self, id: WindowId) {
        let Some(w) = self.windows.get_mut(&id) else {
            return;
        };
        if w.data.popup || iconic(w) {
            return;
        }
        let maximized = zoomed(w);
        let fullscreen = w.restore.is_some();
        let next = Configured {
            // Until the first frame the guest chooses the size.
            size: (w.shown || maximized || fullscreen).then(|| window::client_size(w.hwnd)),
            scale: window::scale(w.hwnd),
            // SAFETY: a plain query.
            activated: unsafe { GetFocus() } == w.hwnd,
            maximized,
            fullscreen,
            resizing: w.data.sizing.get() && w.resized,
            bounds: window::bounds(w.hwnd),
        };
        if w.sent == Some(next) {
            return;
        }
        w.sent = Some(next);
        w.configure_seq += 1;
        self.guest.send(ToGuest::Configure {
            window: id,
            seq: w.configure_seq,
            size: next.size,
            scale: next.scale,
            activated: next.activated,
            maximized: next.maximized,
            fullscreen: next.fullscreen,
            resizing: next.resizing,
            bounds: next.bounds,
        });
    }

    /// `WM_SIZE`: resized, maximized, restored or minimized.
    pub(super) fn resized(&mut self, id: WindowId) -> Result<()> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Ok(());
        };
        if iconic(w) {
            if !w.minimized {
                w.minimized = true;
                self.guest.send(ToGuest::Visibility {
                    window: id,
                    visible: false,
                });
                self.guest.send(ToGuest::DismissPopups);
            }
            return Ok(());
        }
        if std::mem::take(&mut w.minimized) {
            self.guest.send(ToGuest::Visibility {
                window: id,
                visible: true,
            });
        }
        let size = window::client_size(w.hwnd);
        let sizing = w.data.sizing.get();
        if sizing && size != w.content {
            w.resized = true;
        }
        if sizing
            && w.resized
            && w.opaque
            && let Some(surface) = &mut w.surface
        {
            // Without a redirection bitmap the area not yet drawn is see-through.
            surface.set_backdrop(&self.composition, Some(size), theme::dark())?;
            self.composition.commit()?;
        }
        // Our own resize to the content is not news.
        let floating = !zoomed(w) && w.restore.is_none();
        if floating
            && !sizing
            && size == w.content
            && w.sent
                .is_none_or(|sent| !sent.maximized && !sent.fullscreen)
        {
            return Ok(());
        }
        self.configure(id);
        Ok(())
    }

    pub(super) fn size_move(&mut self, id: WindowId, entering: bool) -> Result<()> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Ok(());
        };
        if entering {
            w.resized = false;
            return Ok(());
        }
        if let Some(surface) = &mut w.surface {
            surface.set_backdrop(&self.composition, None, false)?;
            self.composition.commit()?;
        }
        self.configure(id);
        Ok(())
    }

    pub(super) fn theme_changed(&mut self) {
        for w in self.windows.values() {
            if !w.data.popup {
                theme::apply(w.hwnd);
            }
        }
    }

    pub(super) fn set_maximized(&mut self, id: WindowId, on: bool) {
        let Some(w) = self.windows.get_mut(&id) else {
            return;
        };
        if !w.shown {
            w.maximize_on_show = on;
            return;
        }
        if zoomed(w) != on {
            // SAFETY: our own window.
            let _ = unsafe { ShowWindow(w.hwnd, if on { SW_MAXIMIZE } else { SW_RESTORE }) };
        }
        self.configure(id);
    }

    pub(super) fn minimize(&mut self, id: WindowId) {
        if let Some(w) = self.windows.get(&id) {
            // SAFETY: our own window.
            let _ = unsafe { ShowWindow(w.hwnd, SW_MINIMIZE) };
        }
    }

    pub(super) fn set_fullscreen(&mut self, id: WindowId, on: bool) -> Result<()> {
        let Some(w) = self.windows.get_mut(&id) else {
            return Ok(());
        };
        if !w.shown {
            w.fullscreen_on_show = on;
            return Ok(());
        }
        // SAFETY: style and placement of our own window.
        unsafe {
            if on && w.restore.is_none() {
                let mut placement = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                GetWindowPlacement(w.hwnd, &mut placement)?;
                let style = GetWindowLongPtrW(w.hwnd, GWL_STYLE);
                w.restore = Some((placement, style));
                w.data.fullscreen.set(true);
                SetWindowLongPtrW(
                    w.hwnd,
                    GWL_STYLE,
                    style & !(WS_OVERLAPPEDWINDOW.0 as isize) | WS_POPUP.0 as isize,
                );
                let screen = window::monitor(w.hwnd).rcMonitor;
                SetWindowPos(
                    w.hwnd,
                    Some(HWND_TOP),
                    screen.left,
                    screen.top,
                    screen.right - screen.left,
                    screen.bottom - screen.top,
                    SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
                )?;
            } else if !on && let Some((placement, style)) = w.restore.take() {
                w.data.fullscreen.set(false);
                SetWindowLongPtrW(w.hwnd, GWL_STYLE, style);
                SetWindowPlacement(w.hwnd, &placement)?;
                SetWindowPos(
                    w.hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                )?;
            }
        }
        self.configure(id);
        Ok(())
    }

    /// Hands a client-side title bar or border drag to Windows, which keeps Snap.
    pub(super) fn start_move(&mut self, id: WindowId, edges: Option<u32>) -> Result<()> {
        let hit = match edges {
            None => HTCAPTION,
            // xdg_toplevel resize edges.
            Some(1) => HTTOP,
            Some(2) => HTBOTTOM,
            Some(4) => HTLEFT,
            Some(5) => HTTOPLEFT,
            Some(6) => HTBOTTOMLEFT,
            Some(8) => HTRIGHT,
            Some(9) => HTTOPRIGHT,
            Some(10) => HTBOTTOMRIGHT,
            Some(_) => return Ok(()),
        };
        let Some(w) = self.windows.get(&id) else {
            return Ok(());
        };
        if !input::left_down() {
            return Ok(());
        }
        let mut cursor = POINT::default();
        // SAFETY: the modal loop starts when our own queue dispatches the message.
        unsafe {
            GetCursorPos(&mut cursor)?;
            ReleaseCapture()?;
            let position = (cursor.x as u16 as isize) | ((cursor.y as u16 as isize) << 16);
            PostMessageW(
                Some(w.hwnd),
                WM_NCLBUTTONDOWN,
                WPARAM(hit as usize),
                LPARAM(position),
            )?;
        }
        Ok(())
    }
}
