// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::{self, File, OpenOptions};
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsFd, BorrowedFd};

use crate::ioctl;

crate::requests! {
    TUNSETIFF = libc::TUNSETIFF;
    TUNSETOFFLOAD = libc::TUNSETOFFLOAD;
    TUNSETVNETHDRSZ = libc::TUNSETVNETHDRSZ;
    TUNSETQUEUE = libc::TUNSETQUEUE;
}

/// A tap or macvtap network interface, as described by [`Link::query`].
#[derive(Clone, Debug)]
pub struct Link {
    pub name: String,
    /// The interface index.
    pub index: u32,
    /// The MAC address of the interface. For a tap, this is the address of the
    /// host's end of the link.
    pub mac: [u8; 6],
    pub mtu: u16,
    /// True if the interface is a macvtap. A macvtap is opened through its own
    /// character device, `/dev/tapN`, and a tap through `/dev/net/tun`.
    pub macvtap: bool,
}

fn invalid(msg: String) -> Error {
    Error::new(ErrorKind::InvalidData, msg)
}

impl Link {
    /// Looks up an interface by name in sysfs.
    ///
    /// # Errors
    ///
    /// - `InvalidInput` if the name is not a valid interface name.
    /// - `NotFound` if there is no such interface.
    /// - `InvalidData` if the contents of the interface's sysfs files cannot be
    ///   parsed.
    pub fn query(name: &str) -> Result<Self> {
        if name.is_empty() || name.len() >= libc::IFNAMSIZ || name.contains('/')
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("invalid interface name {name:?}"),
            ));
        }
        let attr = |attr: &str| -> Result<String> {
            let path = format!("/sys/class/net/{name}/{attr}");
            Ok(fs::read_to_string(path)?.trim().to_string())
        };
        let index: u32 = attr("ifindex")?
            .parse()
            .map_err(|e| invalid(format!("{name} ifindex: {e}")))?;
        let mtu: u16 = attr("mtu")?
            .parse()
            .map_err(|e| invalid(format!("{name} mtu: {e}")))?;

        let address = attr("address")?;
        let mut mac = [0u8; 6];
        let mut octets = address.split(':');
        for byte in mac.iter_mut() {
            *byte = octets
                .next()
                .and_then(|o| u8::from_str_radix(o, 16).ok())
                .ok_or_else(|| invalid(format!("{name} address {address}")))?;
        }
        if octets.next().is_some() {
            return Err(invalid(format!("{name} address {address}")));
        }

        let macvtap = fs::exists(format!("/sys/class/net/{name}/tap{index}"))?;
        Ok(Self { name: name.to_string(), index, mac, mtu, macvtap })
    }
}

/// One open queue of a tap or macvtap. [`Tap::open`] disables all offloads on
/// it.
pub struct Tap(File);

impl Tap {
    /// Opens a queue of the link. Each frame read from or written to the queue
    /// begins with a virtio-net header.
    ///
    /// To open more than one queue of a link, pass `multi_queue` on every open.
    /// The kernel refuses `multi_queue` on a tap that was not created as a
    /// multi-queue device.
    pub fn open(link: &Link, multi_queue: bool) -> Result<Self> {
        let path = if link.macvtap {
            format!("/dev/tap{}", link.index)
        } else {
            "/dev/net/tun".to_string()
        };
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|e| Error::new(e.kind(), format!("{path}: {e}")))?;

        // Safety: ifreq is plain data for which all zeroes is a valid value.
        let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
        for (dst, src) in ifr.ifr_name.iter_mut().zip(link.name.bytes()) {
            *dst = src as libc::c_char;
        }
        let mut flags = libc::IFF_TAP | libc::IFF_NO_PI | libc::IFF_VNET_HDR;
        if multi_queue {
            flags |= libc::IFF_MULTI_QUEUE;
        }
        ifr.ifr_ifru.ifru_flags = flags as i16;
        // Safety: TUNSETIFF takes a pointer to an ifreq. TUNSETOFFLOAD takes
        // the offload flags as an integer in place of a pointer, and null is
        // the value with no flags set.
        unsafe {
            ioctl(file.as_fd(), TUNSETIFF, &raw mut ifr)?;
            ioctl(file.as_fd(), TUNSETOFFLOAD, std::ptr::null_mut::<u8>())?;
        }
        Ok(Self(file))
    }

    /// Attaches or detaches this queue. The link delivers received frames only
    /// to queues that are attached.
    ///
    /// This works only on a queue that was opened with `multi_queue`. The
    /// kernel returns an error for an attach of a queue that is already
    /// attached and for a detach of a queue that is not attached.
    pub fn set_attached(&self, attached: bool) -> Result<()> {
        // Safety: ifreq is plain data for which all zeroes is a valid value.
        let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
        let flag = if attached {
            libc::IFF_ATTACH_QUEUE
        } else {
            libc::IFF_DETACH_QUEUE
        };
        ifr.ifr_ifru.ifru_flags = flag as i16;
        // Safety: TUNSETQUEUE takes an ifreq.
        unsafe { ioctl(self.0.as_fd(), TUNSETQUEUE, &raw mut ifr) }
    }

    /// Sets the size in bytes of the virtio-net header at the start of each
    /// frame.
    pub fn set_vnet_hdr_len(&self, len: u32) -> Result<()> {
        let mut len = len as libc::c_int;
        // Safety: TUNSETVNETHDRSZ takes an int.
        unsafe { ioctl(self.0.as_fd(), TUNSETVNETHDRSZ, &raw mut len) }
    }
}

impl AsFd for Tap {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
