// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Raw Ethernet access to the host data links behind SoftNPU's external
//! ports.
//!
//! A `DataLink` receives every frame that arrives on its link and transmits
//! whole frames on it. It is a DLPI handle on illumos and a packet socket on
//! Linux.
//!
//! On Linux, the kernel removes the outermost 802.1Q tag from a received
//! frame before a packet socket reads it, and reports the tag in a control
//! message. `DataLink::recv` puts the tag back into the frame.

#[cfg(not(target_os = "linux"))]
pub use dlpi_link::DataLink;
#[cfg(target_os = "linux")]
pub use packet_link::DataLink;

#[cfg(not(target_os = "linux"))]
mod dlpi_link {
    use std::io::{Error, Result};

    #[derive(Clone)]
    pub struct DataLink(dlpi::DlpiHandle);

    impl DataLink {
        /// Opens the named link with a receive buffer of the given size.
        pub fn open(name: &str, rx_buffer_size: u32) -> Result<Self> {
            let h = dlpi::open(name, dlpi::sys::DLPI_RAW)?;
            set_rx_buffer_size(h, rx_buffer_size)?;

            // Although we bind to the IPv6 SAP (Ethertype), the DL_PROMISC_SAP
            // allows us to pick up everything. Binding to *something* to start
            // with appears to be required to get packets.
            dlpi::bind(h, 0x86dd)?;
            dlpi::promisc_on(h, dlpi::sys::DL_PROMISC_MULTI)?;
            dlpi::promisc_on(h, dlpi::sys::DL_PROMISC_SAP)?;
            dlpi::promisc_on(h, dlpi::sys::DL_PROMISC_PHYS)?;
            dlpi::promisc_on(h, dlpi::sys::DL_PROMISC_RX_ONLY)?;
            Ok(Self(h))
        }

        /// Waits for a frame and returns its length.
        pub fn recv(&self, frame: &mut [u8]) -> Result<usize> {
            let mut src = [0u8; dlpi::sys::DLPI_PHYSADDR_MAX];
            let mut recvinfo = dlpi::sys::dlpi_recvinfo_t::default();
            let (_, n) =
                dlpi::recv(self.0, &mut src, frame, -1, Some(&mut recvinfo))?;
            Ok(n)
        }

        pub fn send(&self, frame: &[u8]) -> Result<()> {
            dlpi::send(self.0, &[], frame, None)
        }
    }

    #[repr(C)]
    struct StrIoctl {
        ic_cmd: i32,
        ic_timout: i32,
        ic_len: i32,
        ic_dp: *mut libc::c_char,
    }

    fn strioc<T>(fd: i32, cmd: i32, arg: &mut T) -> Result<()> {
        #[cfg(target_os = "illumos")]
        let rq = libc::I_STR;
        #[cfg(not(target_os = "illumos"))]
        let rq = 0xdeadbeef;

        let mut si = StrIoctl {
            ic_cmd: cmd,
            ic_timout: -1,
            ic_len: std::mem::size_of::<T>() as i32,
            ic_dp: arg as *mut T as *mut libc::c_char,
        };
        if unsafe { libc::ioctl(fd, rq, &mut si as *mut StrIoctl) } < 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    // STREAMS uses a high water mark as a backpressure mechanism. When we hit
    // the high water mark, messages are dropped until we drain to the low water
    // mark. This essentially makes the high water mark a receive buffer size.
    //
    // For TCP on the STREAMS path (i.e. TPI consumers), it appears that the
    // high water mark is set to SO_RCVBUF that is 128000 bytes. However, for
    // DLPI the high water mark is not set and it defaults to 5120. This meaans
    // we hit the mark at the first jumbo frame and thrash from there.
    //
    // It seems the only way to influence this outside the kernel is pushing a
    // passthrough bufmod STREAMS module. So that's what we do here for the time
    // being.
    fn set_rx_buffer_size(h: dlpi::DlpiHandle, size: u32) -> Result<()> {
        // <sys/bufmod.h>
        const SBIOCSTIME: i32 = 0x4201; // ('B'<<8)|1
        const SBIOCSCHUNK: i32 = 0x4204; // ('B'<<8)|4
        const SBIOCSFLAGS: i32 = 0x4208; // ('B'<<8)|8
        const SB_NO_HEADER: u32 = 0x02;
        const SB_NO_PROTO_CVT: u32 = 0x04;
        const SB_NO_DROPS: u32 = 0x10;

        let fd = dlpi::fd(h)?;

        // bufmod calculates the high water mark as 4*chunk + 512, do the
        // inverse to get our target buffer size.
        let mut chunk: u32 = size.saturating_sub(512) / 4;
        // Put the bufmod in passthrough mode
        let mut flags: u32 = SB_NO_HEADER | SB_NO_PROTO_CVT | SB_NO_DROPS;
        // Disable chunking, still keeps the water mark that was applied for
        // the supplied chunk. Yes this is relying on implicit behavior. Good
        // motivation to get off DLPI entirely.
        let mut zero = libc::timeval { tv_sec: 0, tv_usec: 0 };

        // Push the STREAMS module
        #[cfg(target_os = "illumos")]
        let rq = libc::I_PUSH;
        #[cfg(not(target_os = "illumos"))]
        let rq = 0xdeadbeef;
        if unsafe { libc::ioctl(fd, rq, c"bufmod".as_ptr()) } < 0 {
            return Err(Error::last_os_error());
        }

        // Apply the chunk/flags/zero values described above.
        strioc(fd, SBIOCSFLAGS, &mut flags)?;
        strioc(fd, SBIOCSCHUNK, &mut chunk)?;
        strioc(fd, SBIOCSTIME, &mut zero)?;

        Ok(())
    }
}

#[cfg(target_os = "linux")]
mod packet_link {
    use std::ffi::CString;
    use std::io::{Error, ErrorKind, Result};
    use std::mem::{size_of, size_of_val};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::sync::Arc;

    // <linux/if_packet.h>
    const PACKET_IGNORE_OUTGOING: libc::c_int = 23;

    /// The offset of an 802.1Q tag in a frame. The tag follows the two 6-byte
    /// MAC addresses.
    const VLAN_TAG_OFFSET: usize = 12;
    const VLAN_TAG_LEN: usize = 4;

    /// A packet socket that is bound to one link and is in promiscuous mode.
    /// Clones share the socket.
    #[derive(Clone)]
    pub struct DataLink(Arc<OwnedFd>);

    /// Inserts an 802.1Q tag into a frame. On entry, the first `len` bytes of
    /// `frame` are the frame without its tag. Returns the length of the frame
    /// with the tag.
    pub(super) fn restore_vlan_tag(
        frame: &mut [u8],
        len: usize,
        tpid: u16,
        tci: u16,
    ) -> Result<usize> {
        let tagged_len = len + VLAN_TAG_LEN;
        if len < VLAN_TAG_OFFSET {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("tagged frame of {len} bytes has no room for a tag"),
            ));
        }
        if tagged_len > frame.len() {
            return Err(too_long(tagged_len, frame.len()));
        }
        let payload = VLAN_TAG_OFFSET + VLAN_TAG_LEN;
        frame.copy_within(VLAN_TAG_OFFSET..len, payload);
        frame[VLAN_TAG_OFFSET..][..2].copy_from_slice(&tpid.to_be_bytes());
        frame[VLAN_TAG_OFFSET + 2..][..2].copy_from_slice(&tci.to_be_bytes());
        Ok(tagged_len)
    }

    fn too_long(frame_len: usize, buf_len: usize) -> Error {
        Error::new(
            ErrorKind::InvalidData,
            format!(
                "received frame of {frame_len} bytes is longer than the \
                 {buf_len} byte buffer"
            ),
        )
    }

    /// Sets a socket option whose value has type `T`.
    fn setsockopt<T>(
        sock: &OwnedFd,
        level: libc::c_int,
        name: libc::c_int,
        value: &T,
    ) -> Result<()> {
        // Safety: the value is valid for the length given.
        let res = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                level,
                name,
                (value as *const T).cast(),
                size_of::<T>() as libc::socklen_t,
            )
        };
        if res < 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    /// Sets the size of the socket's receive buffer. Returns an error if the
    /// kernel grants less than `size`.
    fn set_rx_buffer_size(sock: &OwnedFd, size: u32) -> Result<()> {
        let want = size as libc::c_int;
        // Try SO_RCVBUFFORCE first. It is not limited by net.core.rmem_max, but
        // it needs CAP_NET_ADMIN. Without that capability, fall back to
        // SO_RCVBUF.
        let forced =
            setsockopt(sock, libc::SOL_SOCKET, libc::SO_RCVBUFFORCE, &want);
        match forced {
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
                setsockopt(sock, libc::SOL_SOCKET, libc::SO_RCVBUF, &want)?;
            }
            other => other?,
        }

        let mut got: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>() as libc::socklen_t;
        // Safety: got and len are valid for the length given.
        let res = unsafe {
            libc::getsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                (&raw mut got).cast(),
                &raw mut len,
            )
        };
        if res < 0 {
            return Err(Error::last_os_error());
        }
        // The kernel doubles the requested size and reports the doubled value.
        if got / 2 < want {
            return Err(Error::other(format!(
                "receive buffer limited to {} of {want} bytes; \
                 raise net.core.rmem_max",
                got / 2,
            )));
        }
        Ok(())
    }

    impl DataLink {
        /// Opens the named link with a receive buffer of the given size.
        ///
        /// The socket receives every frame that arrives on the link. It does
        /// not receive the frames that it sends.
        pub fn open(name: &str, rx_buffer_size: u32) -> Result<Self> {
            let cname = CString::new(name)
                .map_err(|_| Error::from(ErrorKind::InvalidInput))?;
            // Safety: cname is a valid C string.
            let ifindex = unsafe { libc::if_nametoindex(cname.as_ptr()) };
            if ifindex == 0 {
                return Err(Error::last_os_error());
            }

            // Create the socket with protocol 0. A packet socket that is
            // created with a protocol receives frames from every link on the
            // host until it is bound. With protocol 0 it receives nothing, and
            // the bind below sets the link and the protocol together.
            // Safety: socket takes no pointers.
            let fd = unsafe {
                libc::socket(
                    libc::AF_PACKET,
                    libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                    0,
                )
            };
            if fd < 0 {
                return Err(Error::last_os_error());
            }
            // Safety: fd was just returned by socket and has no other owner.
            let sock = unsafe { OwnedFd::from_raw_fd(fd) };

            // Do not deliver the frames that this socket sends back to it.
            setsockopt(&sock, libc::SOL_PACKET, PACKET_IGNORE_OUTGOING, &1i32)?;
            set_rx_buffer_size(&sock, rx_buffer_size)?;
            // Ask for a PACKET_AUXDATA control message with each frame. It has
            // the VLAN tag that the kernel removed from the frame.
            setsockopt(&sock, libc::SOL_PACKET, libc::PACKET_AUXDATA, &1i32)?;

            // Safety: sockaddr_ll is plain data for which all zeroes is a
            // valid value.
            let mut addr: libc::sockaddr_ll = unsafe { std::mem::zeroed() };
            addr.sll_family = libc::AF_PACKET as u16;
            addr.sll_protocol = (libc::ETH_P_ALL as u16).to_be();
            addr.sll_ifindex = ifindex as i32;
            // Safety: addr is a sockaddr_ll of the length given.
            let res = unsafe {
                libc::bind(
                    sock.as_raw_fd(),
                    (&raw const addr).cast(),
                    size_of::<libc::sockaddr_ll>() as libc::socklen_t,
                )
            };
            if res < 0 {
                return Err(Error::last_os_error());
            }

            // Safety: packet_mreq is plain data for which all zeroes is a
            // valid value.
            let mut mreq: libc::packet_mreq = unsafe { std::mem::zeroed() };
            mreq.mr_ifindex = ifindex as i32;
            mreq.mr_type = libc::PACKET_MR_PROMISC as u16;
            setsockopt(
                &sock,
                libc::SOL_PACKET,
                libc::PACKET_ADD_MEMBERSHIP,
                &mreq,
            )?;

            Ok(Self(Arc::new(sock)))
        }

        /// Waits for a frame, copies it into `frame`, and returns its length.
        ///
        /// # Errors
        ///
        /// Returns `InvalidData` if the frame is longer than `frame`. The frame
        /// is lost in that case.
        pub fn recv(&self, frame: &mut [u8]) -> Result<usize> {
            let mut iov = libc::iovec {
                iov_base: frame.as_mut_ptr().cast(),
                iov_len: frame.len(),
            };
            // A buffer for the auxdata control message. The message needs 40
            // bytes, and the u64 elements give the buffer the alignment of a
            // cmsghdr.
            let mut control = [0u64; 8];
            // Safety: msghdr is plain data for which all zeroes is a valid
            // value.
            let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = size_of_val(&control);
            // Safety: msg describes one buffer valid for writes of
            // frame.len() bytes and a control buffer valid for writes of its
            // size. All three outlive the call.
            let n = unsafe {
                libc::recvmsg(self.0.as_raw_fd(), &raw mut msg, libc::MSG_TRUNC)
            };
            if n < 0 {
                return Err(Error::last_os_error());
            }
            // Because of MSG_TRUNC, recvmsg returns the length of the whole
            // frame, even if the frame did not fit in the buffer.
            let n = n as usize;
            if n > frame.len() {
                return Err(too_long(n, frame.len()));
            }
            if msg.msg_flags & libc::MSG_CTRUNC != 0 {
                return Err(Error::other(
                    "control data of a received frame was truncated",
                ));
            }

            // Safety: recvmsg left msg_controllen as the bytes of control
            // it wrote, which the CMSG macros stay within.
            let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
            while !cmsg.is_null() {
                // Safety: CMSG_FIRSTHDR and CMSG_NXTHDR return null or a
                // whole header inside control, which is aligned for one.
                let hdr = unsafe { &*cmsg };
                if hdr.cmsg_level == libc::SOL_PACKET
                    && hdr.cmsg_type == libc::PACKET_AUXDATA
                {
                    // Safety: the kernel wrote a tpacket_auxdata as the data
                    // of a message with this level and type.
                    let aux = unsafe {
                        libc::CMSG_DATA(cmsg)
                            .cast::<libc::tpacket_auxdata>()
                            .read_unaligned()
                    };
                    if aux.tp_status & libc::TP_STATUS_VLAN_VALID == 0 {
                        break;
                    }
                    let has_tpid =
                        aux.tp_status & libc::TP_STATUS_VLAN_TPID_VALID != 0;
                    let tpid = if has_tpid {
                        aux.tp_vlan_tpid
                    } else {
                        libc::ETH_P_8021Q as u16
                    };
                    return restore_vlan_tag(frame, n, tpid, aux.tp_vlan_tci);
                }
                // Safety: cmsg is a header that CMSG_FIRSTHDR or
                // CMSG_NXTHDR returned for msg.
                cmsg = unsafe { libc::CMSG_NXTHDR(&raw const msg, cmsg) };
            }
            Ok(n)
        }

        /// Transmits one whole frame.
        pub fn send(&self, frame: &[u8]) -> Result<()> {
            // Safety: frame is valid for reads of its length.
            let n = unsafe {
                libc::send(
                    self.0.as_raw_fd(),
                    frame.as_ptr().cast(),
                    frame.len(),
                    0,
                )
            };
            if n < 0 {
                return Err(Error::last_os_error());
            }
            Ok(())
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod test {
    use super::packet_link::restore_vlan_tag;
    use super::DataLink;

    #[test]
    fn restore_vlan_tag_reinserts_after_addresses() {
        let untagged: Vec<u8> = (0u8..20).collect();
        let mut frame = [0u8; 24];
        frame[..20].copy_from_slice(&untagged);

        let len = restore_vlan_tag(&mut frame, 20, 0x8100, 0x207b).unwrap();
        assert_eq!(len, 24);
        assert_eq!(frame[..12], untagged[..12]);
        assert_eq!(frame[12..16], [0x81, 0x00, 0x20, 0x7b]);
        assert_eq!(frame[16..], untagged[12..]);
    }

    #[test]
    fn restore_vlan_tag_needs_room() {
        let mut frame = [0u8; 23];
        assert!(restore_vlan_tag(&mut frame, 20, 0x8100, 1).is_err());
        assert!(restore_vlan_tag(&mut frame, 11, 0x8100, 1).is_err());
    }

    /// This test needs CAP_NET_RAW. It also needs PROPOLIS_TEST_VETH to be set
    /// to the names of the two ends of a veth pair that is up, in the form
    /// "a,b".
    #[test]
    #[ignore]
    fn frames_cross_a_veth_pair() {
        let names = std::env::var("PROPOLIS_TEST_VETH").unwrap();
        let (a, b) = names.split_once(',').unwrap();
        let a = DataLink::open(a, 0x10000).unwrap();
        let b = DataLink::open(b, 0x10000).unwrap();

        // A broadcast frame of an experimental ethertype.
        let mut sent = vec![0xffu8; 6];
        sent.extend([0x02, 0, 0, 0, 0, 1, 0x88, 0xb5]);
        sent.extend([0x5a; 100]);
        a.send(&sent).unwrap();

        // The same frame with an 802.1Q tag. The receiver must get the tag back
        // in the frame.
        let mut tagged = sent[..12].to_vec();
        tagged.extend([0x81, 0x00, 0x20, 0x7b]);
        tagged.extend(&sent[12..]);
        a.send(&tagged).unwrap();

        // Skip frames that are not the ones sent. The kernel may send frames of
        // its own on the link.
        let mut frame = [0u8; 2048];
        let mut expect = [&sent, &tagged].into_iter().peekable();
        for _ in 0..100 {
            let n = b.recv(&mut frame).unwrap();
            if expect.next_if(|want| frame[..n] == want[..]).is_some()
                && expect.peek().is_none()
            {
                return;
            }
        }
        panic!("frames did not arrive");
    }
}
