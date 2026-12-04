// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Handles to the Linux vhost-net driver and to the tap devices it uses.
//!
//! vhost-net is a kernel driver that runs the data path of one virtio-net
//! queue pair. It moves frames between the guest's virtqueues and a tap or
//! macvtap device without a round trip through userspace. This crate has
//! three types:
//!
//! - A [`VhostNet`] is one instance of the driver.
//! - A [`Tap`] is one open queue of a tap or macvtap [`Link`].
//! - An [`EventFd`] is how userspace tells the driver that a ring has work,
//!   and how the driver tells userspace to interrupt the guest.
//!
//! The crate does not implement a virtio device. The caller does that and
//! uses these types for the data path.
//!
//! The ioctl requests and structures are those of `<linux/vhost.h>`,
//! `<linux/vhost_types.h>`, and `<linux/if_tun.h>`.
//!
//! # Why not the rust-vmm `vhost` crate
//!
//! The kernel backend of that crate is generic over a guest address space
//! type from the `vm-memory` crate, which it uses to validate ring
//! addresses. Propolis has its own model of guest memory. To use the `vhost`
//! crate, Propolis would have to describe guest memory a second time in
//! `vm-memory` types. The `vhost` crate also has no support for tap devices,
//! which are half of this crate. The overlap between the two crates is about
//! a dozen ioctls.

#![cfg(target_os = "linux")]

mod net;
mod tap;

pub use net::{MemRegion, RingAddrs, VhostNet};
pub use tap::{Link, Tap};
/// The eventfd type from `vmm-sys-util`, which is the one that the rust-vmm
/// crates use.
pub use vmm_sys_util::eventfd::EventFd;

use std::io::{Error, Result};
use std::os::fd::{AsRawFd, BorrowedFd};

/// An ioctl request code and the name it has in the kernel's headers.
struct Request {
    name: &'static str,
    code: libc::Ioctl,
}

/// Defines a [`Request`] constant for each ioctl. The constant has the ioctl's
/// kernel name as its identifier and also as a string, which [`RequestError`]
/// uses to report which ioctl failed.
macro_rules! requests {
    ($($name:ident = $code:expr;)*) => {
        $(const $name: crate::Request =
            crate::Request { name: stringify!($name), code: $code };)*
    };
}
use requests;

/// An ioctl that failed.
///
/// The [`std::io::Error`] that reports the failure has this as its source. The
/// kind of that error is derived from the errno.
#[derive(Debug)]
pub struct RequestError {
    /// The request's name in the kernel's headers.
    pub op: &'static str,
    /// The error number that the kernel returned.
    pub errno: i32,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let os = Error::from_raw_os_error(self.errno);
        write!(f, "{}: {os}", self.op)
    }
}

impl std::error::Error for RequestError {}

/// Issues an ioctl that takes a pointer to T.
///
/// On failure, returns an IO error with a [`RequestError`] as its source.
///
/// # Safety
///
/// T must be the type that the request is defined to read or write.
unsafe fn ioctl<T>(
    fd: BorrowedFd<'_>,
    req: Request,
    arg: *mut T,
) -> Result<()> {
    match libc::ioctl(fd.as_raw_fd(), req.code, arg) {
        -1 => {
            let os = Error::last_os_error();
            let errno = os.raw_os_error().unwrap_or(0);
            Err(Error::new(os.kind(), RequestError { op: req.name, errno }))
        }
        _ => Ok(()),
    }
}
