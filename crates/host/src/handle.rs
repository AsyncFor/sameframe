use windows::Win32::Foundation::{CloseHandle, HANDLE};

/// A kernel handle closed on drop.
pub struct OwnedHandle(pub HANDLE);

// SAFETY: a kernel handle is a process-wide value usable from any thread.
unsafe impl Send for OwnedHandle {}
// SAFETY: as above.
unsafe impl Sync for OwnedHandle {}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}
