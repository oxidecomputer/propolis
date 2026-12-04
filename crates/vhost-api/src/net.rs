// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsFd, AsRawFd};

use libc::{_IO, _IOR, _IOW, _IOWR};
use zerocopy::{Immutable, IntoBytes};

use crate::{ioctl, EventFd, Tap};

/// The ioctl type of the vhost requests.
const VHOST_VIRTIO: u32 = 0xaf;

crate::requests! {
    VHOST_GET_FEATURES = _IOR::<u64>(VHOST_VIRTIO, 0x00);
    VHOST_SET_FEATURES = _IOW::<u64>(VHOST_VIRTIO, 0x00);
    VHOST_SET_OWNER = _IO(VHOST_VIRTIO, 0x01);
    VHOST_SET_MEM_TABLE = _IOW::<vhost_memory>(VHOST_VIRTIO, 0x03);
    VHOST_SET_VRING_NUM = _IOW::<vhost_vring_state>(VHOST_VIRTIO, 0x10);
    VHOST_SET_VRING_ADDR = _IOW::<vhost_vring_addr>(VHOST_VIRTIO, 0x11);
    VHOST_SET_VRING_BASE = _IOW::<vhost_vring_state>(VHOST_VIRTIO, 0x12);
    VHOST_GET_VRING_BASE = _IOWR::<vhost_vring_state>(VHOST_VIRTIO, 0x12);
    VHOST_SET_VRING_KICK = _IOW::<vhost_vring_file>(VHOST_VIRTIO, 0x20);
    VHOST_SET_VRING_CALL = _IOW::<vhost_vring_file>(VHOST_VIRTIO, 0x21);
    VHOST_NET_SET_BACKEND = _IOW::<vhost_vring_file>(VHOST_VIRTIO, 0x30);
}

/// The header of a memory table. The kernel expects `nregions`
/// [`vhost_memory_region`] entries immediately after it.
#[repr(C)]
#[derive(IntoBytes, Immutable)]
struct vhost_memory {
    nregions: u32,
    padding: u32,
}

#[repr(C)]
#[derive(IntoBytes, Immutable)]
struct vhost_memory_region {
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
    flags_padding: u64,
}

#[repr(C)]
struct vhost_vring_state {
    index: u32,
    num: u32,
}

#[repr(C)]
struct vhost_vring_file {
    index: u32,
    fd: i32,
}

#[repr(C)]
struct vhost_vring_addr {
    index: u32,
    flags: u32,
    desc_user_addr: u64,
    used_user_addr: u64,
    avail_user_addr: u64,
    log_guest_addr: u64,
}

/// A range of guest-physical memory and where it is mapped in this process.
#[derive(Clone, Copy, Debug)]
pub struct MemRegion {
    /// The guest-physical address at which the range starts.
    pub gpa: u64,
    pub len: u64,
    /// The address in this process of the first byte of the range.
    pub host_addr: u64,
}

/// The addresses in this process of the three parts of a virtqueue: the
/// descriptor table, the available ring, and the used ring.
#[derive(Clone, Copy, Debug)]
pub struct RingAddrs {
    pub desc: u64,
    pub avail: u64,
    pub used: u64,
}

/// An instance of vhost-net. One instance runs one receive ring and one
/// transmit ring.
///
/// The driver accesses guest memory from a kernel thread and uses the memory
/// table to translate the guest-physical addresses it finds in a ring. Set up a
/// ring in this order:
///
/// 1. [`set_mem_table`](Self::set_mem_table) and
///    [`set_features`](Self::set_features), once for the instance.
/// 2. [`set_ring_size`](Self::set_ring_size),
///    [`set_ring_base`](Self::set_ring_base), and
///    [`set_ring_addrs`](Self::set_ring_addrs).
/// 3. [`set_ring_kick`](Self::set_ring_kick) and
///    [`set_ring_call`](Self::set_ring_call).
/// 4. [`set_backend`](Self::set_backend) with a tap. The driver starts
///    processing the ring.
///
/// To stop a ring, call `set_backend` with `None`. After that,
/// [`ring_base`](Self::ring_base) returns the available index that the driver
/// reached.
pub struct VhostNet(File);

impl VhostNet {
    /// The index of the ring that the guest receives frames on.
    pub const RING_RX: u32 = 0;
    /// The index of the ring that the guest transmits frames on.
    pub const RING_TX: u32 = 1;

    /// Opens `/dev/vhost-net` and makes the calling process the owner of the
    /// new instance.
    pub fn new() -> Result<Self> {
        const PATH: &str = "/dev/vhost-net";
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(PATH)
            .map_err(|e| Error::new(e.kind(), format!("{PATH}: {e}")))?;
        // Safety: VHOST_SET_OWNER takes no argument.
        unsafe {
            ioctl(file.as_fd(), VHOST_SET_OWNER, std::ptr::null_mut::<u8>())?
        };
        Ok(Self(file))
    }

    /// Returns the virtio features that the driver supports.
    pub fn features(&self) -> Result<u64> {
        let mut feat = 0u64;
        // Safety: VHOST_GET_FEATURES writes a u64.
        unsafe { ioctl(self.0.as_fd(), VHOST_GET_FEATURES, &raw mut feat)? };
        Ok(feat)
    }

    /// Sets the virtio features that were negotiated with the guest.
    pub fn set_features(&self, mut feat: u64) -> Result<()> {
        // Safety: VHOST_SET_FEATURES reads a u64.
        unsafe { ioctl(self.0.as_fd(), VHOST_SET_FEATURES, &raw mut feat) }
    }

    /// Describes guest memory to the driver.
    ///
    /// # Safety
    ///
    /// Each region must be a mapping of guest memory in this process, and the
    /// mapping must outlive this instance. The driver reads and writes that
    /// memory from the kernel at addresses the guest chooses.
    pub unsafe fn set_mem_table(&self, regions: &[MemRegion]) -> Result<()> {
        let nregions = u32::try_from(regions.len())
            .map_err(|_| Error::from(ErrorKind::InvalidInput))?;
        let head = vhost_memory { nregions, padding: 0 };
        let mut table = head.as_bytes().to_vec();
        for region in regions {
            let region = vhost_memory_region {
                guest_phys_addr: region.gpa,
                memory_size: region.len,
                userspace_addr: region.host_addr,
                flags_padding: 0,
            };
            table.extend_from_slice(region.as_bytes());
        }
        // The table is passed as bytes with no particular alignment. The kernel
        // copies it in before reading it.
        ioctl(self.0.as_fd(), VHOST_SET_MEM_TABLE, table.as_mut_ptr())
    }

    /// Sets the number of descriptors in a ring.
    pub fn set_ring_size(&self, index: u32, size: u16) -> Result<()> {
        let mut state = vhost_vring_state { index, num: u32::from(size) };
        // Safety: VHOST_SET_VRING_NUM reads a vhost_vring_state.
        unsafe { ioctl(self.0.as_fd(), VHOST_SET_VRING_NUM, &raw mut state) }
    }

    /// Sets the available index that the driver starts processing a ring from.
    pub fn set_ring_base(&self, index: u32, avail_idx: u16) -> Result<()> {
        let mut state = vhost_vring_state { index, num: u32::from(avail_idx) };
        // Safety: VHOST_SET_VRING_BASE reads a vhost_vring_state.
        unsafe { ioctl(self.0.as_fd(), VHOST_SET_VRING_BASE, &raw mut state) }
    }

    /// Returns the available index that the driver has reached in a ring.
    pub fn ring_base(&self, index: u32) -> Result<u16> {
        let mut state = vhost_vring_state { index, num: 0 };
        // Safety: VHOST_GET_VRING_BASE reads and writes a vhost_vring_state.
        unsafe { ioctl(self.0.as_fd(), VHOST_GET_VRING_BASE, &raw mut state)? };
        Ok(state.num as u16)
    }

    /// Sets the addresses of a ring's descriptor table, available ring, and
    /// used ring.
    ///
    /// # Safety
    ///
    /// The addresses must be those of a virtqueue whose size is the one set
    /// with `set_ring_size`, and the virtqueue must be inside memory that was
    /// given to `set_mem_table`.
    pub unsafe fn set_ring_addrs(
        &self,
        index: u32,
        addrs: RingAddrs,
    ) -> Result<()> {
        let mut addr = vhost_vring_addr {
            index,
            flags: 0,
            desc_user_addr: addrs.desc,
            used_user_addr: addrs.used,
            avail_user_addr: addrs.avail,
            log_guest_addr: 0,
        };
        ioctl(self.0.as_fd(), VHOST_SET_VRING_ADDR, &raw mut addr)
    }

    /// Sets a ring's kick eventfd. The driver processes the ring when the
    /// eventfd is written.
    pub fn set_ring_kick(&self, index: u32, kick: &EventFd) -> Result<()> {
        let mut file = vhost_vring_file { index, fd: kick.as_raw_fd() };
        // Safety: VHOST_SET_VRING_KICK reads a vhost_vring_file.
        unsafe { ioctl(self.0.as_fd(), VHOST_SET_VRING_KICK, &raw mut file) }
    }

    /// Sets a ring's call eventfd. The driver writes it when the guest should
    /// be interrupted for the ring.
    pub fn set_ring_call(&self, index: u32, call: &EventFd) -> Result<()> {
        let mut file = vhost_vring_file { index, fd: call.as_raw_fd() };
        // Safety: VHOST_SET_VRING_CALL reads a vhost_vring_file.
        unsafe { ioctl(self.0.as_fd(), VHOST_SET_VRING_CALL, &raw mut file) }
    }

    /// Attaches a ring to a tap, which starts the ring, or detaches it if `tap`
    /// is `None`, which stops the ring.
    pub fn set_backend(&self, index: u32, tap: Option<&Tap>) -> Result<()> {
        let fd = tap.map_or(-1, |t| t.as_fd().as_raw_fd());
        let mut file = vhost_vring_file { index, fd };
        // Safety: VHOST_NET_SET_BACKEND reads a vhost_vring_file.
        unsafe { ioctl(self.0.as_fd(), VHOST_NET_SET_BACKEND, &raw mut file) }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    /// The request codes as `<linux/vhost.h>` gives them on x86-64.
    #[test]
    fn request_codes() {
        let codes = [
            (VHOST_GET_FEATURES, 0x8008_af00),
            (VHOST_SET_FEATURES, 0x4008_af00),
            (VHOST_SET_OWNER, 0x0000_af01),
            (VHOST_SET_MEM_TABLE, 0x4008_af03),
            (VHOST_SET_VRING_NUM, 0x4008_af10),
            (VHOST_SET_VRING_ADDR, 0x4028_af11),
            (VHOST_SET_VRING_BASE, 0x4008_af12),
            (VHOST_GET_VRING_BASE, 0xc008_af12),
            (VHOST_SET_VRING_KICK, 0x4008_af20),
            (VHOST_SET_VRING_CALL, 0x4008_af21),
            (VHOST_NET_SET_BACKEND, 0x4008_af30),
        ];
        for (request, code) in codes {
            assert_eq!(request.code, code, "{}", request.name);
        }
    }
}
