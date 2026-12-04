// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A virtio-net device whose data path is the Linux vhost-net driver.
//!
//! The device is attached to a tap or macvtap link. vhost-net moves frames
//! between the guest's virtqueues and the link inside the kernel, and the
//! frames do not pass through this process. This module implements the rest
//! of the device: the PCI and virtio registers, feature negotiation, the
//! control queue, and the calls that tell vhost-net which rings to process
//! and when.
//!
//! # Queue pairs
//!
//! A queue pair is one receive virtqueue and one transmit virtqueue. For
//! each queue pair, the device has one open queue of the link (a [`Tap`])
//! and one instance of vhost-net (a [`VhostNet`]), which processes both
//! rings of the pair. The device opens all of its pairs when it is created.
//!
//! If the link allows more than one queue, the device offers
//! `VIRTIO_NET_F_MQ` and a control queue. The guest uses the control queue
//! to set the number of pairs in use, and this module processes that queue.
//!
//! The link distributes received frames across every tap queue that is
//! attached to it. A frame that goes to a queue whose rings the guest has
//! not set up is never delivered to the guest. The device therefore keeps
//! the tap queues of unused pairs detached. One pair is in use after feature
//! negotiation.
//!
//! # Notifications
//!
//! Each ring has two eventfds:
//!
//! - The kick eventfd. When the guest notifies a queue, `queue_notify`
//!   writes to the ring's kick eventfd, and vhost-net processes the ring.
//! - The call eventfd. vhost-net writes to it when the guest should be
//!   interrupted. One task for each ring waits on the call eventfd and
//!   raises the queue's interrupt.
//!
//! Both notifications pass through this process. KVM can deliver each of
//! them in the kernel, with an ioeventfd and an irqfd. This device does not
//! use either yet.
//!
//! # Guest memory
//!
//! vhost-net reads and writes guest memory from a kernel thread, through
//! the addresses at which this process has guest memory mapped. The device
//! gives vhost-net those addresses once, when the device is created. All
//! guest memory must therefore be mapped before the device is created, and
//! the mappings must not move afterward. The device holds a reference to
//! the VM's handle, which keeps the mappings in place until every vhost-net
//! instance is closed.
//!
//! The device gives a ring to vhost-net when the guest sets the ring's
//! addresses. It does so only if the descriptor table, the available ring,
//! and the used ring are each entirely inside guest memory.
//!
//! # Pause and resume
//!
//! On pause, the device detaches each ring that it had started, reads the
//! available index that vhost-net reached, and stores it in the queue's
//! state. On resume, it starts the same rings again from those indices. The
//! device cannot be migrated.
//!
//! The device does not offer receive filtering or offloads.

use std::io::{self, Error, ErrorKind};
use std::sync::{Arc, Mutex, Weak};

use crate::common::{GuestAddr, RWOp, ReadOp};
use crate::hw::pci;
use crate::hw::virtio;
use crate::lifecycle::{self, Lifecycle};
use crate::migrate::Migrator;
use crate::vmm::{MemCtx, VmmHdl};

use super::bits::*;
use super::pci::{PciVirtio, PciVirtioState};
use super::queue::{self, Chain, VirtQueue, VirtQueues, VqSize};
use super::viona::bits::*;
use super::viona::{
    control, NetReg, CTL_QUEUE_SIZE, NET_DEV_REGS, PROPOLIS_MAX_MQ_PAIRS,
    VIRTIO_NO_MQ_CTRL_Q_INDEX,
};
use super::{LegacyFeatures, VirtioDevice, VqChange};

use slog::{error, warn};
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tokio::task::JoinHandle;
use vhost_api::{EventFd, Link, MemRegion, RingAddrs, Tap, VhostNet};

/// The default sizes of the receive and transmit queues. They are the same as
/// the viona device's.
pub const RX_QUEUE_SIZE: VqSize = VqSize::new(0x800);
pub const TX_QUEUE_SIZE: VqSize = VqSize::new(0x100);

/// The size in bytes of the `virtio_net_hdr` at the start of each frame.
const NET_HDR_LEN: u32 = 10;
/// The size in bytes of that header when it includes the `num_buffers` field.
/// The field is present if mergeable receive buffers or virtio 1.0 is
/// negotiated.
const NET_HDR_LEN_NUM_BUFFERS: u32 = 12;

/// The offset of the `idx` field in a used ring. It follows the 2-byte `flags`
/// field.
const USED_IDX_OFFSET: u64 = 2;

/// Features that vhost-net implements. The device offers each one only if
/// vhost-net reports that it supports it.
const VHOST_FEATURES: u64 = VIRTIO_NET_F_MGR_RXBUF
    | LegacyFeatures::NOTIFY_ON_EMPTY.bits()
    | VIRTIO_F_EVENT_IDX;

/// Features that the device passes to vhost-net when the guest negotiates them.
const VHOST_NEGOTIATED: u64 = VHOST_FEATURES
    | queue::Features::RING_INDIRECT_DESC.bits()
    | queue::Features::VERSION_1.bits();

/// Returns the address in this process of a range of guest memory. Returns an
/// error unless a single region contains the whole range.
fn host_addr(regions: &[MemRegion], gpa: u64, len: u64) -> io::Result<u64> {
    regions
        .iter()
        .find(|r| {
            gpa >= r.gpa
                && gpa.checked_add(len).is_some_and(|end| end <= r.gpa + r.len)
        })
        .map(|r| r.host_addr + (gpa - r.gpa))
        .ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("virtqueue at {gpa:#x} is not in guest memory"),
            )
        })
}

/// The eventfds are nonblocking because the relay tasks wait on the call
/// eventfds through tokio's `AsyncFd`, which requires it.
const EVENTFD_FLAGS: i32 = libc::EFD_NONBLOCK | libc::EFD_CLOEXEC;

/// The state for one queue pair: a vhost-net instance, an open queue of the
/// link, and the eventfds of the pair's two rings.
///
/// The arrays are indexed by ring: [`VhostNet::RING_RX`] and then
/// [`VhostNet::RING_TX`].
struct Pair {
    vhost: VhostNet,
    tap: Tap,
    /// Written by the device to tell vhost-net that the guest has notified a
    /// ring.
    kick: [EventFd; 2],
    /// Written by vhost-net when the guest should be interrupted for a ring.
    call: [EventFd; 2],
}

impl Pair {
    fn new(link: &Link, multi_queue: bool) -> io::Result<Self> {
        Ok(Self {
            tap: Tap::open(link, multi_queue)?,
            vhost: VhostNet::new()?,
            kick: [EventFd::new(EVENTFD_FLAGS)?, EventFd::new(EVENTFD_FLAGS)?],
            call: [EventFd::new(EVENTFD_FLAGS)?, EventFd::new(EVENTFD_FLAGS)?],
        })
    }
}

struct Inner {
    /// Indexed by queue ID. True if the guest has configured the ring and
    /// vhost-net should process it while the device is running.
    configured: Vec<bool>,
    /// The number of pairs in use. The tap queues of the first `use_pairs`
    /// pairs are attached to the link, and the rest are detached.
    use_pairs: usize,
    /// True if the driver negotiated `VIRTIO_NET_F_MQ`. Only then may it set
    /// the number of pairs in use.
    multi_queue: bool,
    relays: Vec<JoinHandle<()>>,
}

/// A virtio-net device whose data path is vhost-net. See the module
/// documentation.
pub struct PciVirtioVhostNet {
    virtio_state: PciVirtioState,
    pci_state: pci::DeviceState,
    indicator: lifecycle::Indicator,

    mac_addr: [u8; 6],
    mtu: u16,
    vhost_features: u64,
    regions: Vec<MemRegion>,
    /// Queue `i` of the device is ring `i % 2` of pair `i / 2`.
    pairs: Vec<Pair>,
    inner: Mutex<Inner>,
    log: slog::Logger,
    /// Keeps guest memory mapped while vhost-net has its addresses. This field
    /// must be declared after `pairs`, so that every vhost-net instance is
    /// closed before the handle is dropped.
    _hdl: Arc<VmmHdl>,
}

impl PciVirtioVhostNet {
    /// Creates a NIC on the named tap or macvtap, with queues of the default
    /// sizes.
    ///
    /// This must be called from within a Tokio runtime, because it spawns the
    /// tasks that relay interrupts.
    ///
    /// The guest's MAC address depends on the kind of link. A macvtap passes
    /// only frames addressed to its own MAC address, so the guest is given that
    /// address. A tap's MAC address belongs to the host's end of the link, so
    /// the guest is given that address with its lowest bit inverted.
    pub fn new(
        link_name: &str,
        vm: &Arc<VmmHdl>,
        log: slog::Logger,
    ) -> io::Result<Arc<Self>> {
        Self::new_with_queue_sizes(
            link_name,
            RX_QUEUE_SIZE,
            TX_QUEUE_SIZE,
            vm,
            log,
        )
    }

    /// Creates a NIC as [`Self::new`] does, with queues of the given sizes.
    pub fn new_with_queue_sizes(
        link_name: &str,
        rx_queue_size: VqSize,
        tx_queue_size: VqSize,
        vm: &Arc<VmmHdl>,
        log: slog::Logger,
    ) -> io::Result<Arc<Self>> {
        let link = Link::query(link_name)?;
        let mut mac_addr = link.mac;
        if !link.macvtap {
            mac_addr[5] ^= 1;
        }

        let regions = vm
            .host_mem_regions()?
            .into_iter()
            .filter(|r| !r.readonly)
            .map(|r| MemRegion {
                gpa: r.gpa,
                len: r.len as u64,
                host_addr: r.host_addr as u64,
            })
            .collect::<Vec<_>>();

        // Try to open the first queue as one of several. The kernel returns
        // EINVAL if the tap was not created as a multi-queue device, and the
        // device then has a single pair.
        let mut pairs = Vec::new();
        match Pair::new(&link, true) {
            Ok(pair) => {
                pairs.push(pair);
                for _ in 1..PROPOLIS_MAX_MQ_PAIRS {
                    let pair = Pair::new(&link, true)?;
                    pair.tap.set_attached(false)?;
                    pairs.push(pair);
                }
            }
            Err(e) if e.kind() == ErrorKind::InvalidInput => {
                pairs.push(Pair::new(&link, false)?)
            }
            Err(e) => return Err(e),
        }
        for pair in &pairs {
            // Safety: the regions are the hypervisor's mappings of guest
            // memory, and they stay mapped for as long as the VM handle exists.
            // The device holds a reference to the handle in `_hdl`, which is
            // dropped after this vhost-net instance is closed.
            unsafe { pair.vhost.set_mem_table(&regions)? };
        }
        let vhost_features = pairs[0].vhost.features()?;

        let mut queue_sizes = [rx_queue_size, tx_queue_size]
            .into_iter()
            .cycle()
            .take(pairs.len() * 2)
            .collect::<Vec<VqSize>>();
        if pairs.len() > 1 {
            queue_sizes.push(CTL_QUEUE_SIZE);
        }
        // The queue set starts with a length of 2, which is the first pair. The
        // guest puts more pairs in use through the control queue.
        let queues = VirtQueues::new_with_len(2, &queue_sizes);
        let nqueues = queues.max_capacity();
        // One vector for each queue and one for config changes.
        let msix_count = Some(1 + nqueues as u16);
        let (virtio_state, pci_state) = PciVirtioState::new(
            virtio::Mode::Transitional,
            queues,
            msix_count,
            virtio::DeviceId::Network,
            VIRTIO_NET_CFG_SIZE,
        );

        let this = Arc::new(Self {
            virtio_state,
            pci_state,
            indicator: Default::default(),
            mac_addr,
            mtu: link.mtu,
            vhost_features,
            regions,
            pairs,
            inner: Mutex::new(Inner {
                configured: vec![false; nqueues],
                use_pairs: 1,
                multi_queue: false,
                relays: Vec::new(),
            }),
            log,
            _hdl: vm.clone(),
        });

        let mut inner = this.inner.lock().unwrap();
        for (idx, pair) in this.pairs.iter().enumerate() {
            for (ring, call) in pair.call.iter().enumerate() {
                let call = AsyncFd::with_interest(
                    call.try_clone()?,
                    Interest::READABLE,
                )?;
                inner.relays.push(tokio::spawn(Self::relay_interrupts(
                    call,
                    Arc::downgrade(&this),
                    (idx * 2 + ring) as u16,
                    this.log.clone(),
                )));
            }
        }
        drop(inner);

        Ok(this)
    }

    /// Raises a queue's interrupt each time vhost-net writes to the queue's
    /// call eventfd.
    ///
    /// The task ends when the device has been dropped, or when waiting on or
    /// reading the eventfd fails. After such a failure, the guest gets no more
    /// interrupts for the queue, and the task logs an error.
    async fn relay_interrupts(
        call: AsyncFd<EventFd>,
        dev: Weak<Self>,
        qid: u16,
        log: slog::Logger,
    ) {
        let failed = |e: io::Error| {
            error!(
                log,
                "failed to wait for vhost-net to signal an interrupt, and \
                 the queue gets no more of them";
                "queue" => qid,
                "error" => %e,
            );
        };
        loop {
            let mut ready = match call.readable().await {
                Ok(ready) => ready,
                Err(e) => return failed(e),
            };
            match ready.get_inner().read() {
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    ready.clear_ready();
                    continue;
                }
                Err(e) => return failed(e),
            }
            let Some(dev) = dev.upgrade() else {
                return;
            };
            if let Some(vq) = dev.virtio_state.queues.get(qid) {
                vq.send_intr();
            }
        }
    }

    /// Returns the pair that a queue belongs to, and the index of the queue's
    /// ring within that pair.
    fn ring_of(&self, vq: &VirtQueue) -> io::Result<(&Pair, usize)> {
        let id = usize::from(vq.id);
        self.pairs
            .get(id / 2)
            .map(|pair| (pair, id % 2))
            .ok_or_else(|| Error::from(ErrorKind::NotFound))
    }

    /// Gives a ring to vhost-net and attaches it to the tap, which starts the
    /// ring. The guest must have set the ring's addresses.
    fn ring_start(&self, vq: &VirtQueue) -> io::Result<()> {
        let (pair, ring) = self.ring_of(vq)?;
        let index = ring as u32;
        let size = vq.size();
        let state = vq.get_state();
        let lens = queue::RingLens::of(size);
        let regions = &self.regions;
        let addrs = RingAddrs {
            desc: host_addr(regions, state.mapping.desc_addr, lens.desc)?,
            avail: host_addr(regions, state.mapping.avail_addr, lens.avail)?,
            used: host_addr(regions, state.mapping.used_addr, lens.used)?,
        };

        pair.vhost.set_ring_size(index, size)?;
        pair.vhost.set_ring_base(index, state.avail_idx)?;
        // Safety: host_addr checked that each part of the ring, at its full
        // length for this ring size, is inside one region of the memory table.
        unsafe { pair.vhost.set_ring_addrs(index, addrs)? };
        pair.vhost.set_ring_kick(index, &pair.kick[ring])?;
        pair.vhost.set_ring_call(index, &pair.call[ring])?;
        pair.vhost.set_backend(index, Some(&pair.tap))?;

        // Kick the ring once. The guest may have added buffers and notified the
        // queue before vhost-net had the ring, and vhost-net did not see that
        // notification.
        if let Err(e) = pair.kick[ring].write(1) {
            // The caller treats a ring that failed to start as one that
            // vhost-net does not have, so take the ring back.
            pair.vhost.set_backend(index, None)?;
            return Err(e);
        }
        Ok(())
    }

    /// Detaches a ring from the tap, and then stores the available index that
    /// vhost-net reached in the queue's state. [`Self::ring_start`] resumes
    /// from that index.
    fn ring_stop(&self, vq: &VirtQueue) -> io::Result<()> {
        let (pair, ring) = self.ring_of(vq)?;
        pair.vhost.set_backend(ring as u32, None)?;
        let avail_idx = pair.vhost.ring_base(ring as u32)?;

        let state = vq.get_state();
        let used_idx_addr =
            GuestAddr(state.mapping.used_addr + USED_IDX_OFFSET);
        let used_idx = self
            .pci_state
            .acc_mem
            .access()
            .and_then(|mem| mem.read::<u16>(used_idx_addr).map(|idx| *idx))
            .ok_or_else(|| Error::other("used ring is not readable"))?;
        vq.set_state(&queue::Info {
            mapping: state.mapping,
            avail_idx,
            used_idx,
        });
        Ok(())
    }

    /// Sets the number of pairs in use to `requested`. This attaches the tap
    /// queues of the first `requested` pairs and detaches the rest.
    fn set_use_pairs(&self, requested: usize) -> Result<(), ()> {
        if requested < 1 || requested > self.pairs.len() {
            return Err(());
        }
        let mut inner = self.inner.lock().unwrap();
        // Attach or detach one pair at a time, and update `use_pairs` after
        // each one. The tap returns an error for an attach of an attached queue
        // and for a detach of a detached queue, so `use_pairs` must stay
        // accurate if a call fails partway through.
        while inner.use_pairs != requested {
            let attach = requested > inner.use_pairs;
            // To attach, take the first pair that is not in use. To detach,
            // take the last pair that is in use.
            let idx =
                if attach { inner.use_pairs } else { inner.use_pairs - 1 };
            self.pairs[idx].tap.set_attached(attach).map_err(|e| {
                error!(
                    self.log,
                    "failed to change whether a tap queue is in use";
                    "pair" => idx,
                    "attach" => attach,
                    "requested_pairs" => requested,
                    "error" => %e,
                );
            })?;
            inner.use_pairs = if attach { idx + 1 } else { idx };
        }
        self.virtio_state.queues.set_len(requested * 2).map_err(|_| ())
    }

    /// Passes the negotiated features to vhost-net, and sets the tap's
    /// virtio-net header size to match them.
    fn set_vhost_features(&self, feat: u64) -> Result<(), ()> {
        let vhost_feat = feat & self.vhost_features & VHOST_NEGOTIATED;
        let num_buffers =
            VIRTIO_NET_F_MGR_RXBUF | queue::Features::VERSION_1.bits();
        let hdr_len = if vhost_feat & num_buffers != 0 {
            NET_HDR_LEN_NUM_BUFFERS
        } else {
            NET_HDR_LEN
        };
        for pair in &self.pairs {
            pair.vhost
                .set_features(vhost_feat)
                .and_then(|()| pair.tap.set_vnet_hdr_len(hdr_len))
                .map_err(|e| {
                    error!(
                        self.log,
                        "failed to give negotiated features to vhost-net";
                        "features" => format!("{vhost_feat:#x}"),
                        "error" => %e,
                    );
                })?;
        }
        Ok(())
    }

    fn ctl_queue_notify(&self, vq: &VirtQueue) {
        let Some(mem) = self.pci_state.acc_mem.access() else {
            return;
        };
        loop {
            vq.disable_intr(&mem);
            while !vq.avail_is_empty(&mem) {
                let mut chain = Chain::with_capacity(4);
                while vq.pop_avail(&mut chain, &mem).is_some() {
                    let res = match self.ctl_msg(&mut chain, &mem) {
                        Ok(()) => control::Ack::Ok,
                        Err(()) => control::Ack::Err,
                    } as u8;
                    chain.write(&res, &mem);
                    vq.push_used(&mut chain, &mem);
                }
            }
            vq.enable_intr(&mem);
            super::membar_enter();

            // Check again now that interrupts are enabled. The guest may have
            // added a buffer after the last check and before interrupts were
            // enabled, and it would not have sent a notification for that
            // buffer.
            if vq.avail_is_empty(&mem) {
                break;
            }
        }
    }

    fn ctl_msg(&self, chain: &mut Chain, mem: &MemCtx) -> Result<(), ()> {
        let mut header = control::Header::default();
        if !chain.read(&mut header, mem) {
            return Err(());
        }
        match control::Command::try_from(header).map_err(|_| ())? {
            control::Command::Mq(control::MqCmd::SetPairs) => {
                let mut msg = control::Mq::default();
                if !chain.read(&mut msg, mem) {
                    return Err(());
                }
                // A driver that negotiated the control queue without
                // multi-queue has set up the rings of one pair only.
                if !self.inner.lock().unwrap().multi_queue {
                    return Err(());
                }
                self.set_use_pairs(usize::from(msg.npairs))
            }
            // The device offers no feature that enables any other class of
            // command.
            _ => Err(()),
        }
    }

    fn net_cfg_read(&self, id: &NetReg, ro: &mut ReadOp) {
        match id {
            NetReg::Mac => ro.write_bytes(&self.mac_addr),
            NetReg::Status => ro.write_u16(VIRTIO_NET_S_LINK_UP),
            NetReg::MaxVqPairs => ro.write_u16(self.pairs.len() as u16),
            NetReg::Mtu => ro.write_u16(self.mtu),
            NetReg::Speed
            | NetReg::Duplex
            | NetReg::RssMaxKeySize
            | NetReg::RssMaxIndirectionTableLen
            | NetReg::SupportedHashTypes => {}
        }
    }
}

impl Drop for PciVirtioVhostNet {
    /// Aborts the relay tasks. A relay task holds only a weak reference to the
    /// device, and it would otherwise wait on its eventfd forever. `halt`
    /// aborts the tasks of a device that ran. This covers a device that is
    /// dropped without `halt`, such as one whose creation failed partway.
    fn drop(&mut self) {
        let inner = self
            .inner
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for relay in inner.relays.drain(..) {
            relay.abort();
        }
    }
}

impl VirtioDevice for PciVirtioVhostNet {
    fn rw_dev_config(&self, mut rwo: RWOp) {
        NET_DEV_REGS.process(&mut rwo, |id, rwo| match rwo {
            RWOp::Read(ro) => self.net_cfg_read(id, ro),
            RWOp::Write(_) => {}
        });
    }

    fn mode(&self) -> virtio::Mode {
        self.virtio_state.mode()
    }

    fn features(&self) -> u64 {
        let mut feat = VIRTIO_NET_F_MAC
            | VIRTIO_NET_F_STATUS
            | VIRTIO_NET_F_MTU
            | (self.vhost_features & VHOST_FEATURES);
        if self.pairs.len() > 1 {
            feat |= VIRTIO_NET_F_CTRL_VQ | VIRTIO_NET_F_MQ;
        }
        feat
    }

    fn set_features(&self, feat: u64) -> Result<(), ()> {
        self.set_vhost_features(feat)?;

        // Set the flag whether or not the feature was negotiated. A previous
        // driver may have negotiated it, and this driver may not have.
        let queues = &self.virtio_state.queues;
        queues.set_f_event_idx(feat & VIRTIO_F_EVENT_IDX != 0);

        // Return to one pair in use. A previous driver may have left more pairs
        // in use. The tap distributes frames across every attached queue, and
        // vhost-net reads only from queues whose rings this driver has set up.
        self.set_use_pairs(1)?;
        self.inner.lock().unwrap().multi_queue = feat & VIRTIO_NET_F_MQ != 0;

        // The control queue is the queue after the last data queue that the
        // guest may use.
        let ctl_queue = if feat & VIRTIO_NET_F_CTRL_VQ == 0 {
            None
        } else if feat & VIRTIO_NET_F_MQ != 0 {
            // With multi-queue negotiated, the guest may set up the rings of
            // every pair before it puts those pairs in use.
            queues.set_len(self.pairs.len() * 2).map_err(|_| ())?;
            Some(queues.max_capacity() - 1)
        } else {
            Some(VIRTIO_NO_MQ_CTRL_Q_INDEX)
        };
        let ctl_queue = ctl_queue.map(|idx| idx as u16);
        queues.set_ctl_queues(ctl_queue.as_slice())
    }

    fn queue_notify(&self, vq: &VirtQueue) {
        if vq.is_control() {
            self.ctl_queue_notify(vq);
        } else if let Ok((pair, ring)) = self.ring_of(vq) {
            if let Err(e) = pair.kick[ring].write(1) {
                error!(
                    self.log,
                    "failed to pass a guest notification to vhost-net";
                    "queue" => vq.id,
                    "error" => %e,
                );
            }
        }
    }

    fn queue_change(&self, vq: &VirtQueue, change: VqChange) -> Result<(), ()> {
        // This module processes the control queue itself. vhost-net is not told
        // about it.
        if vq.is_control() {
            return Ok(());
        }
        let mut inner = self.inner.lock().unwrap();
        let configured = &mut inner.configured[usize::from(vq.id)];
        let detach = || {
            // Detaching a ring from the tap stops it.
            self.ring_of(vq)
                .and_then(|(pair, ring)| {
                    pair.vhost.set_backend(ring as u32, None)
                })
                .map_err(|e| {
                    error!(
                        self.log,
                        "failed to detach a ring from the tap";
                        "queue" => vq.id,
                        "error" => %e,
                    );
                })
        };
        match change {
            VqChange::Reset => {
                *configured = false;
                detach()
            }
            VqChange::Address => {
                if std::mem::take(configured) {
                    detach()?;
                }
                // If vhost-net refuses the ring, the guest gave bad addresses.
                // This is not a device error, and the guest may set valid
                // addresses later.
                if vq.is_mapped() {
                    match self.ring_start(vq) {
                        Ok(()) => *configured = true,
                        Err(e) => warn!(
                            self.log,
                            "vhost-net refused a ring from the guest";
                            "queue" => vq.id,
                            "error" => %e,
                        ),
                    }
                }
                Ok(())
            }
            // Nothing to do. The relay task raises whichever interrupt the
            // queue has at the time.
            VqChange::IntrCfg => Ok(()),
        }
    }
}

impl Lifecycle for PciVirtioVhostNet {
    fn type_name(&self) -> &'static str {
        "pci-virtio-vhost-net"
    }
    fn reset(&self) {
        self.virtio_state.reset(self);
        self.set_use_pairs(1).expect("can return to one queue pair");
        self.inner.lock().unwrap().multi_queue = false;
        self.virtio_state.queues.reset_peak();
        // Clear the features in vhost-net. If the next driver negotiates no
        // features, it must not inherit those of the previous driver.
        self.set_vhost_features(0).expect("vhost-net accepts no features");
        self.virtio_state.queues.set_f_event_idx(false);
    }
    fn start(&self) -> anyhow::Result<()> {
        self.indicator.start();
        Ok(())
    }
    fn pause(&self) {
        let mut inner = self.inner.lock().unwrap();
        // Iterate over every queue, not only those of the pairs in use. The
        // guest may have configured the rings of a pair and then taken the pair
        // out of use.
        for vq in self.virtio_state.queues.iter_all() {
            let configured = &mut inner.configured[usize::from(vq.id)];
            if !*configured {
                continue;
            }
            if let Err(e) = self.ring_stop(vq) {
                // The index that vhost-net reached in the ring is unknown, so
                // the ring cannot be restarted. Clearing `configured` makes
                // resume skip it.
                error!(
                    self.log,
                    "failed to stop a ring for pause, and it stays stopped";
                    "queue" => vq.id,
                    "error" => %e,
                );
                *configured = false;
            }
        }
        drop(inner);
        self.indicator.pause();
    }
    fn resume(&self) {
        let mut inner = self.inner.lock().unwrap();
        for vq in self.virtio_state.queues.iter_all() {
            let configured = &mut inner.configured[usize::from(vq.id)];
            if !*configured {
                continue;
            }
            if let Err(e) = self.ring_start(vq) {
                error!(
                    self.log,
                    "failed to restart a ring on resume, and it stays stopped";
                    "queue" => vq.id,
                    "error" => %e,
                );
                *configured = false;
            }
        }
        drop(inner);
        self.indicator.resume();
    }
    fn halt(&self) {
        let mut inner = self.inner.lock().unwrap();
        for (idx, pair) in self.pairs.iter().enumerate() {
            for ring in 0..2 {
                if let Err(e) = pair.vhost.set_backend(ring, None) {
                    warn!(
                        self.log,
                        "failed to detach a ring from the tap at halt";
                        "pair" => idx,
                        "ring" => ring,
                        "error" => %e,
                    );
                }
            }
        }
        for relay in inner.relays.drain(..) {
            relay.abort();
        }
        drop(inner);
        self.indicator.halt();
    }
    fn migrate(&self) -> Migrator<'_> {
        Migrator::NonMigratable
    }
}

impl PciVirtio for PciVirtioVhostNet {
    fn virtio_state(&self) -> &PciVirtioState {
        &self.virtio_state
    }
    fn pci_state(&self) -> &pci::DeviceState {
        &self.pci_state
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const REGIONS: [MemRegion; 2] = [
        MemRegion { gpa: 0, len: 0x1000, host_addr: 0x7000_0000 },
        MemRegion { gpa: 0x1_0000_0000, len: 0x2000, host_addr: 0x8000_0000 },
    ];

    #[test]
    fn host_addr_inside_region() {
        assert_eq!(host_addr(&REGIONS, 0x10, 0x20).unwrap(), 0x7000_0010);
        assert_eq!(host_addr(&REGIONS, 0, 0x1000).unwrap(), 0x7000_0000);
        assert_eq!(
            host_addr(&REGIONS, 0x1_0000_1000, 0x1000).unwrap(),
            0x8000_1000
        );
    }

    #[test]
    fn host_addr_outside_region() {
        // Ends past the region it starts in.
        assert!(host_addr(&REGIONS, 0xff0, 0x20).is_err());
        // Starts in the gap between regions.
        assert!(host_addr(&REGIONS, 0x2000, 1).is_err());
        assert!(host_addr(&REGIONS, u64::MAX, 2).is_err());
    }

    #[test]
    fn ring_lens_split_layout() {
        assert_eq!(
            queue::RingLens::of(256),
            queue::RingLens { desc: 4096, avail: 518, used: 2054 }
        );
    }

    /// A persistent tap, created the way falcon creates one. Dropping this
    /// deletes the tap.
    struct TestTap(&'static str);

    impl TestTap {
        fn new(name: &'static str, multi_queue: bool) -> Self {
            let mut cmd = std::process::Command::new("ip");
            cmd.args(["tuntap", "add", "dev", name, "mode", "tap"]);
            if multi_queue {
                cmd.arg("multi_queue");
            }
            assert!(cmd.status().expect("can run ip").success());
            Self(name)
        }
    }

    impl Drop for TestTap {
        fn drop(&mut self) {
            let _ = std::process::Command::new("ip")
                .args(["link", "del", self.0])
                .status();
        }
    }

    fn device(link: &str) -> Arc<PciVirtioVhostNet> {
        let opts = crate::vmm::CreateOpts {
            force: false,
            use_reservoir: false,
            track_dirty: false,
        };
        let hdl = crate::vmm::hdl::create_vm("vhost-net-test", opts)
            .expect("KVM is available");
        let log = slog::Logger::root(slog::Discard, slog::o!());
        PciVirtioVhostNet::new(link, &Arc::new(hdl), log)
            .expect("vhost-net is available")
    }

    fn use_pairs(dev: &PciVirtioVhostNet) -> usize {
        dev.inner.lock().unwrap().use_pairs
    }

    // The tap returns an error for an attach of an attached queue and for a
    // detach of a detached queue. Each successful change of pairs below
    // therefore also shows that `use_pairs` matched the state of the tap.
    #[tokio::test]
    #[ignore = "needs root, /dev/kvm and /dev/vhost-net"]
    async fn pairs_in_use_follow_the_driver() {
        let _tap = TestTap::new("pvhnettest0", true);
        let dev = device("pvhnettest0");
        let all = usize::from(PROPOLIS_MAX_MQ_PAIRS);
        assert_eq!(dev.pairs.len(), all);
        let queues = &dev.virtio_state.queues;

        let feat = dev.features();
        assert_ne!(feat & VIRTIO_NET_F_MQ, 0);
        assert_ne!(feat & VIRTIO_NET_F_CTRL_VQ, 0);

        // Negotiating multi-queue makes every queue available for the guest to
        // set up. It does not put more pairs in use.
        dev.set_features(feat).unwrap();
        assert_eq!(use_pairs(&dev), 1);
        assert_eq!(queues.len(), all * 2);
        assert!(dev.inner.lock().unwrap().multi_queue);

        dev.set_use_pairs(4).unwrap();
        assert_eq!(use_pairs(&dev), 4);
        assert_eq!(queues.len(), 8);
        dev.set_use_pairs(2).unwrap();
        assert_eq!(use_pairs(&dev), 2);
        assert!(dev.set_use_pairs(0).is_err());
        assert!(dev.set_use_pairs(all + 1).is_err());
        assert_eq!(use_pairs(&dev), 2);

        // set_features returns the device to one pair, whatever the features
        // are.
        dev.set_use_pairs(all).unwrap();
        dev.set_features(feat & !VIRTIO_NET_F_MQ).unwrap();
        assert_eq!(use_pairs(&dev), 1);
        assert_eq!(queues.len(), 2);
        assert!(!dev.inner.lock().unwrap().multi_queue);
    }

    #[tokio::test]
    #[ignore = "needs root, /dev/kvm and /dev/vhost-net"]
    async fn single_queue_tap_offers_no_multi_queue() {
        let _tap = TestTap::new("pvhnettest2", false);
        let dev = device("pvhnettest2");
        assert_eq!(dev.pairs.len(), 1);
        assert_eq!(dev.features() & VIRTIO_NET_F_MQ, 0);
        assert_eq!(dev.features() & VIRTIO_NET_F_CTRL_VQ, 0);
        assert!(dev.set_use_pairs(2).is_err());
    }
}
