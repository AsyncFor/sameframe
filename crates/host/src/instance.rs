//! The running host: at most one per Windows session, since every distribution
//! shares the VM's vsock port.

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, GetLastError, LPARAM, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenProcess, PROCESS_SYNCHRONIZE, ResetEvent, SetEvent,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowThreadProcessId, HWND_MESSAGE, PostMessageW, WM_CLOSE,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::handle::OwnedHandle;

/// Class of the host's message-only window; `WM_CLOSE` ends the host.
pub const CONTROL_CLASS: PCWSTR = w!("sameframe-host");
/// Exit code of a host started while another one runs.
pub const ALREADY_RUNNING: u8 = 3;

/// A manual reset event, set while a host serves `distro`.
pub fn ready_event(distro: &str) -> Result<OwnedHandle> {
    let name = HSTRING::from(format!(r"Local\sameframe-ready-{distro}"));
    // SAFETY: a named event; opens the existing one if there is one.
    unsafe { CreateEventW(None, true, false, &name) }
        .map(OwnedHandle)
        .context("cannot create the ready event")
}

/// Held by the host for as long as it runs.
pub struct Instance {
    _mutex: OwnedHandle,
    ready: OwnedHandle,
}

impl Instance {
    /// `None` if another host runs.
    pub fn acquire(distro: &str) -> Result<Option<Self>> {
        // SAFETY: a named mutex; only its existence matters.
        let mutex = unsafe { CreateMutexW(None, false, w!(r"Local\sameframe-host")) }
            .map(OwnedHandle)
            .context("cannot create the instance mutex")?;
        // SAFETY: read right after the call that sets it.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            return Ok(None);
        }
        Ok(Some(Self {
            _mutex: mutex,
            ready: ready_event(distro)?,
        }))
    }

    /// Lets launchers start their apps.
    pub fn set_ready(&self) -> Result<()> {
        // SAFETY: our own event.
        unsafe { SetEvent(self.ready.0) }.context("cannot signal that the host is ready")
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: our own event.
        let _ = unsafe { ResetEvent(self.ready.0) };
    }
}

/// Ends the running host and waits for it; `false` if none runs.
pub fn stop() -> Result<bool> {
    // SAFETY: looks up a window and its process, and posts to it.
    unsafe {
        let Ok(window) = FindWindowExW(Some(HWND_MESSAGE), None, CONTROL_CLASS, None) else {
            return Ok(false);
        };
        let mut process = 0;
        GetWindowThreadProcessId(window, Some(&mut process));
        let process = OwnedHandle(
            OpenProcess(PROCESS_SYNCHRONIZE, false, process).context("cannot open the host")?,
        );
        PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0))?;
        if WaitForSingleObject(process.0, 15_000) != WAIT_OBJECT_0 {
            bail!("the host did not exit");
        }
    }
    Ok(true)
}
