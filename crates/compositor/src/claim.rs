//! `/dev/wslgfd`: trades the host's token for a dxg shared-resource fd.

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use anyhow::{Context, Result};

/// `struct wslgfd_claim` of `kmod/wslgfd/wslgfd_uapi.h`.
#[repr(C)]
struct Claim {
    token: u64,
    fd: i32,
    pad: u32,
}

/// `_IOWR('W', 1, struct wslgfd_claim)`.
const WSLGFD_IOC_CLAIM: libc::Ioctl = 0xC010_5701_u32 as libc::Ioctl;

pub struct Device(File);

impl Device {
    pub fn open() -> Result<Self> {
        File::options()
            .read(true)
            .write(true)
            .open("/dev/wslgfd")
            .map(Self)
            .context("wslgfd module not loaded: cannot open /dev/wslgfd")
    }

    /// A token is claimable once, for 10 s after the host duplicated it.
    pub fn claim(&self, token: u64) -> std::io::Result<OwnedFd> {
        let mut claim = Claim {
            token,
            fd: -1,
            pad: 0,
        };
        // SAFETY: the ioctl reads and writes one `struct wslgfd_claim`.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), WSLGFD_IOC_CLAIM, &mut claim) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the kernel just installed this fd for us.
        Ok(unsafe { OwnedFd::from_raw_fd(claim.fd) })
    }
}
