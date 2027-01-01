//! `/dev/sameframefd`: trades the host's token for a dxg shared-resource fd.

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use anyhow::{Context, Result};

/// `struct sameframefd_claim` of `kmod/sameframefd/sameframefd_uapi.h`.
#[repr(C)]
struct Claim {
    token: u64,
    fd: i32,
    pad: u32,
}

/// `_IOWR('W', 1, struct sameframefd_claim)`.
const SAMEFRAMEFD_IOC_CLAIM: libc::Ioctl = 0xC010_5701_u32 as libc::Ioctl;

pub struct Device(File);

impl Device {
    pub fn open() -> Result<Self> {
        File::options()
            .read(true)
            .write(true)
            .open("/dev/sameframefd")
            .map(Self)
            .context("sameframefd module not loaded: cannot open /dev/sameframefd")
    }

    /// A token is claimable once, for 10 s after the host duplicated it.
    pub fn claim(&self, token: u64) -> std::io::Result<OwnedFd> {
        let mut claim = Claim {
            token,
            fd: -1,
            pad: 0,
        };
        // SAFETY: the ioctl reads and writes one `struct sameframefd_claim`.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), SAMEFRAMEFD_IOC_CLAIM, &mut claim) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: the kernel just installed this fd for us.
        Ok(unsafe { OwnedFd::from_raw_fd(claim.fd) })
    }
}
