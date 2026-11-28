// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Barrier, BarrierWaitResult, Condvar, Mutex};
use std::time::Instant;

use futures::future::BoxFuture;

use crate::accessors::*;
use crate::block::{
    self,
    test::{TestBackend, TEST_BACKEND_BLOCK_SIZE},
    Backend, DeviceAttachment, DeviceQueue,
};
use crate::common::{
    GuestAddr, GuestData, GuestRegion, RWOp, ReadOp, WriteOp, MB,
};
use crate::lifecycle::Lifecycle;
use crate::mmio::MmioBus;
use crate::pio::PioBus;
use crate::vmm::mem::PhysMap;

use super::bus::Bus;
use super::topology::{
    self, LogicalBusId, PciTopologyError, RoutedBusId, Topology,
};
use super::Endpoint;
use super::{bits, BarN, Bdf, PcieCfgDecoder};
use super::{Builder, Device, DeviceState, Ident};

// Common test prep setup

const SCAFFOLD_RAM_ADDR: usize = MB;

pub(crate) struct Scaffold {
    pub bus_mmio: Arc<MmioBus>,
    pub bus_pio: Arc<PioBus>,
    pub acc_mem: MemAccessor,
    pub acc_msi: MsiAccessor,
}
impl Scaffold {
    pub(crate) fn new() -> Self {
        let mut map = PhysMap::new_test(2 * MB);
        map.add_test_mem("test-ram".to_string(), SCAFFOLD_RAM_ADDR, MB)
            .unwrap();

        Self {
            bus_mmio: Arc::new(MmioBus::new(u32::MAX as usize)),
            bus_pio: Arc::new(PioBus::new()),
            acc_mem: map.finalize(),
            acc_msi: MsiAccessor::new_orphan(),
        }
    }

    pub(crate) fn create_bus(&self) -> Bus {
        Bus::new(
            LogicalBusId(0),
            &self.bus_pio,
            &self.bus_mmio,
            self.acc_mem.child(None),
            self.acc_msi.child(None),
        )
    }

    pub(crate) fn basic_topo(&self) -> Arc<Topology> {
        topology::Topology::new_test(self.create_bus())
    }

    pub(crate) fn read_mem(&self, addr: usize, len: usize) -> Vec<u8> {
        let mem = self.acc_mem.access().unwrap();
        let mut buf = vec![0u8; len];
        let mut guest_buf = GuestData::from(buf.as_mut_slice());
        mem.read_into(GuestAddr(addr as u64), &mut guest_buf, len);
        buf.to_vec()
    }
}

// PCI-generic tests

#[test]
fn pcie_decoder() {
    let pcie = PcieCfgDecoder::new(bits::PCIE_MAX_BUSES_PER_ECAM_REGION);
    let mut buf = [0u8; 4];
    let mut ro = ReadOp::from_buf(0, &mut buf);
    pcie.service(RWOp::Read(&mut ro), |bdf, rwo| {
        assert_eq!(*bdf, Bdf::new(0, 0, 0).unwrap());
        assert!(matches!(rwo, RWOp::Read(_)));
        assert_eq!(rwo.offset(), 0);
        assert_eq!(rwo.len(), 4);
        Some(())
    });

    let buf = [0u8; 16];
    let mut wo = WriteOp::from_buf(0x400, &buf);
    pcie.service(RWOp::Write(&mut wo), |bdf, rwo| {
        assert_eq!(*bdf, Bdf::new(0, 0, 0).unwrap());
        assert!(matches!(rwo, RWOp::Write(_)));
        assert_eq!(rwo.offset(), 0x400);
        assert_eq!(rwo.len(), 16);
        Some(())
    })
}

#[test]
fn pcie_decoder_multiple_bdfs() {
    let pcie = PcieCfgDecoder::new(bits::PCIE_MAX_BUSES_PER_ECAM_REGION);
    let mut buf = [0u8; 4];
    let mut ro = ReadOp::from_buf(1_usize << 12, &mut buf);
    pcie.service(RWOp::Read(&mut ro), |bdf, rwo| {
        assert_eq!(*bdf, Bdf::new(0, 0, 1).unwrap());
        assert_eq!(rwo.offset(), 0);
        Some(())
    });

    let mut ro =
        ReadOp::from_buf((4_usize << 15) | (3_usize << 12) | 0x123, &mut buf);
    pcie.service(RWOp::Read(&mut ro), |bdf, rwo| {
        assert_eq!(*bdf, Bdf::new(0, 4, 3).unwrap());
        assert_eq!(rwo.offset(), 0x123);
        Some(())
    });

    let mut ro = ReadOp::from_buf(
        (133_usize << 20) | (7_usize << 15) | (1_usize << 12) | 0x337,
        &mut buf,
    );
    pcie.service(RWOp::Read(&mut ro), |bdf, rwo| {
        assert_eq!(*bdf, Bdf::new(133, 7, 1).unwrap());
        assert_eq!(rwo.offset(), 0x337);
        Some(())
    });
}

#[test]
fn pcie_decoder_min_buses() {
    let pcie = PcieCfgDecoder::new(4);
    let mut buf = [0u8; 4];
    for seg_group in 0..4 {
        for bus in 0..4 {
            let mut ro =
                ReadOp::from_buf((seg_group * 4 + bus) << 20, &mut buf);
            pcie.service(RWOp::Read(&mut ro), |bdf, rwo| {
                assert_eq!(
                    *bdf,
                    Bdf::new(bus as u8, 0, 0).unwrap(),
                    "group {}, bus {}",
                    seg_group,
                    bus
                );
                assert_eq!(rwo.offset(), 0);
                Some(())
            });
        }
    }
}

#[test]
fn pcie_decoder_access_spans_multiple_devs() {
    let pcie = PcieCfgDecoder::new(bits::PCIE_MAX_BUSES_PER_ECAM_REGION);
    let mut buf = [0u8; 8];
    let mut ro = ReadOp::from_buf(0xffc, &mut buf);

    // This access spans multiple functions, so the decoder can't
    // meaningfully address a single BDF and should therefore not
    // invoke the closure.
    pcie.service(RWOp::Read(&mut ro), |_bdf, _rwo| panic!());
    assert_eq!(buf, [0xffu8; 8]);
}

// PCI device tests

#[tokio::test(flavor = "multi_thread")]
async fn pci_device_dma() {
    // Setup PCI bus scaffolding.
    let scaffold = Scaffold::new();
    let topo = scaffold.basic_topo();

    // Setup test device.
    let bdf = Bdf::new(0, 3, 0).unwrap();
    let dev = TestDevice::create(bdf, scaffold.bus_mmio.clone(), topo.clone());

    // Setup test device backend.
    let be = dev.backend_attach().unwrap();
    be.start().await.unwrap();

    // Send I/O requests.
    dev.dma(1).unwrap();
    dev.dma(2).unwrap();
    assert_eq!(dev.queue.wait_done(2), [(1, true), (2, true)]);
    assert_eq!(scaffold.read_mem(SCAFFOLD_RAM_ADDR, 4), [0, 1, 2, 0]);

    // Enable backend blocking.
    be.block(true);

    // Backend operations are blocked until we release them.
    dev.dma(3).unwrap();
    be.dma_wait();
    be.dma_release();
    assert_eq!(dev.queue.wait_done(3), [(1, true), (2, true), (3, true)]);
    assert_eq!(scaffold.read_mem(SCAFFOLD_RAM_ADDR, 4), [0, 1, 2, 3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn pci_device_mmio() {
    // Setup PCI bus scaffolding.
    let scaffold = Scaffold::new();
    let topo = scaffold.basic_topo();

    // Setup test device.
    let bdf = Bdf::new(0, 3, 0).unwrap();
    let dev = TestDevice::create(bdf, scaffold.bus_mmio.clone(), topo.clone());

    // Read MMIO data without blocking.
    dev.mmio_write(2).unwrap();
    let data = dev.mmio_read().unwrap();
    assert_eq!(data, 2);

    // Read MMIO data with blocking.
    dev.mmio_write(3).unwrap();
    let req1 = dev.mmio_read_blocked();
    dev.mmio_wait();
    dev.mmio_release();
    let data = req1.join().unwrap();
    assert_eq!(data, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn pci_hot_unplug() {
    // Setup PCI bus scaffolding.
    let scaffold = Scaffold::new();
    let topo = scaffold.basic_topo();

    // Setup test device.
    let bdf = Bdf::new(0, 3, 0).unwrap();
    let dev = TestDevice::create(bdf, scaffold.bus_mmio.clone(), topo.clone());

    // Set expected MMIO test data.
    dev.mmio_write(2).unwrap();

    // Setup device backend.
    let be = dev.backend_attach().unwrap();
    be.block(true);
    be.start().await.unwrap();

    // Prepare I/O requests.
    // One DMA request blocked in the backend.
    dev.dma(1).unwrap();
    be.dma_wait();
    // One MMIO request blocked in the device.
    let mmio_req1 = dev.mmio_read_blocked();
    dev.mmio_wait();

    // Hot-unplug device.
    // 1. Pause the device to prevent the guest from sending new I/O.
    dev.pause();

    // MMIO fails with the device paused.
    assert_eq!(dev.mmio_read().unwrap(), 0xff);
    // DMA request is ignored (asserted later).
    dev.dma(2).unwrap();

    // 2. Wait for device to be paused.
    // Device is still pausing because it has pending I/O.
    let mut paused = dev.paused();
    assert!(futures::poll!(&mut paused).is_pending());

    // Release pending DMA. Device still paused.
    be.dma_release();
    assert!(futures::poll!(&mut paused).is_pending());

    // Release pending MMIO. Device is now paused.
    dev.mmio_release();
    paused.await;

    // Pending MMIO completed.
    assert_eq!(mmio_req1.join().unwrap(), 2);

    // Pending DMA completed and DMA after device pause was dropped.
    assert_eq!(dev.queue.wait_done(1), vec![(1, true)]);
    assert_eq!(scaffold.read_mem(SCAFFOLD_RAM_ADDR, 4), [0, 1, 0, 0]);

    // 3. Detach device from the PCI bus.
    // Device memory is dropped and BARs unregistered.
    assert!(dev.pci_detach().unwrap().is_some());
    assert!(dev.pci_state.acc_mem.access().is_none());
    assert!(dev.dma(3).is_err());

    // 4. Stop device backend and detach it from the disk.
    be.stop().await;
    be.attachment().detach();
}

const TEST_DEV_BAR_BASE: usize = 0x1000;
const TEST_DEV_BAR_SIZE: usize = 32;

const fn bar_addr(n: BarN) -> usize {
    TEST_DEV_BAR_BASE + (n as usize) * TEST_DEV_BAR_SIZE
}

/// Test PCI device that allows controlled MMIO and DMA operations.
///
/// It registers three BARs.
///
/// - BAR0 is used for MMIO that is blocked in the device. Use
/// [Self::mmio_wait] to wait until the MMIO is blocked and
/// [Self::mmio_release] to proceed with the MMIO. Returns [Self::mmio_data]
/// when read.
/// - BAR1 is used for non-blocking MMIO. Return [Self::mmio_data] when read.
/// - BAR2 is used to trigger a DMA to guest memory using a [TestBackend]. The
/// number used in the DMA request is the memory offset and also the value
/// written to memory.
struct TestDevice {
    bdf: Bdf,
    bus_mmio: Arc<MmioBus>,
    topo: Arc<Topology>,
    pci_state: DeviceState,

    /// Block attachment point.
    block_attach: DeviceAttachment,

    /// Queue for submitting block device requests.
    queue: Arc<TestQueue>,

    /// Value returned from MMIO to BAR0 or BAR1.
    mmio_data: AtomicU8,

    /// Blocks until a MMIO to BAR0 reaches the device.
    mmio_started: Barrier,

    /// Unblocks MMIO to BAR0.
    mmio_release: Barrier,
}
impl TestDevice {
    fn create(
        bdf: Bdf,
        bus_mmio: Arc<MmioBus>,
        topo: Arc<Topology>,
    ) -> Arc<Self> {
        let pci_state = Builder::new(Ident { ..Default::default() })
            .add_bar_mmio(BarN::BAR0, 32)
            .add_bar_mmio(BarN::BAR1, 32)
            .add_bar_mmio(BarN::BAR2, 32)
            .hotpluggable()
            .finish();

        let block_attach = DeviceAttachment::new(
            NonZeroUsize::new(1).unwrap(),
            pci_state.acc_mem.child(Some("block".to_string())),
        );
        let queue = Arc::new(TestQueue::default());
        block_attach
            .queue_associate(block::QueueId::from(0usize), queue.clone());

        let dev = Arc::new(Self {
            bdf,
            topo,
            bus_mmio,
            pci_state,
            block_attach,
            queue,
            mmio_data: 0.into(),
            mmio_started: Barrier::new(2),
            mmio_release: Barrier::new(2),
        });
        dev.pci_attach();

        dev
    }

    /// Attaches the device to the PCI bus.
    fn pci_attach(self: &Arc<Self>) {
        self.topo
            .pci_attach(
                LogicalBusId(self.bdf.bus.get()),
                self.bdf.location,
                self.clone(),
                None,
            )
            .unwrap();

        self.bar_register(BarN::BAR0, bar_addr(BarN::BAR0));
        self.bar_register(BarN::BAR1, bar_addr(BarN::BAR1));
        self.bar_register(BarN::BAR2, bar_addr(BarN::BAR2));
        self.enable_mmio();
    }

    /// Detaches the device from the PCI bus.
    fn pci_detach(
        &self,
    ) -> Result<Option<Arc<dyn Endpoint>>, PciTopologyError> {
        self.topo
            .pci_detach(LogicalBusId(self.bdf.bus.get()), self.bdf.location)
    }

    /// Attaches the device to a [TestBackend].
    fn backend_attach(&self) -> Result<Arc<TestBackend>, block::AttachError> {
        let be = TestBackend::create();
        block::attach(&self.block_attach, be.attachment())?;
        Ok(be)
    }

    /// Simulates a guest doing a MMIO write.
    fn mmio_write(&self, val: u64) -> crate::mmio::Result<()> {
        let addr = bar_addr(BarN::BAR1);
        self.bus_mmio.handle_write(addr, 1, val)
    }

    /// Simulates a guest doing a MMIO read. This function does not block the
    /// MMIO in the device.
    fn mmio_read(&self) -> crate::mmio::Result<u8> {
        let addr = bar_addr(BarN::BAR1);
        Ok(self.bus_mmio.handle_read(addr, 1)?.to_le_bytes()[0])
    }

    /// Simulates a guest doing a MMIO read. This function does block the MMIO
    /// in the device. Call [Self::mmio_wait] and [Self::mmio_release] after
    /// calling this function to proceed with the operation.
    ///
    /// Blocked MMIOs are currently held in a [Barrier] of 2, so only one
    /// operation can be left pending at a time.
    fn mmio_read_blocked(&self) -> std::thread::JoinHandle<u8> {
        let bus_mmio = self.bus_mmio.clone();
        let addr = bar_addr(BarN::BAR0);
        std::thread::spawn(move || {
            bus_mmio.handle_read(addr, 1).unwrap().to_le_bytes()[0]
        })
    }

    /// Blocks until a call to [Self::mmio_read_blocked] is ready to proceed.
    fn mmio_wait(&self) -> BarrierWaitResult {
        self.mmio_started.wait()
    }

    /// Releases a call to [Self::mmio_read_blocked].
    fn mmio_release(&self) -> BarrierWaitResult {
        self.mmio_release.wait()
    }

    /// Simulates a guest reading data from a block device using DMA.
    fn dma(&self, val: u64) -> crate::mmio::Result<()> {
        let addr = bar_addr(BarN::BAR2);
        self.bus_mmio.handle_write(addr, 1, val)
    }

    fn pio_rw(&self, rwo: RWOp, data: &AtomicU8) {
        match rwo {
            RWOp::Read(ro) => ro.write_u8(data.load(Ordering::Acquire)),
            RWOp::Write(wo) => data.store(wo.read_u8(), Ordering::Release),
        }
    }

    fn enable_mmio(&self) {
        let offset = 4; // StdCfgReg::Command offset
        let mut buf = bits::RegCmd::MMIO_EN.bits().to_le_bytes();
        let mut wo = WriteOp::from_buf(offset, &mut buf);
        self.topo
            .pci_cfg_rw(
                RoutedBusId(self.bdf.bus.get()),
                self.bdf.location,
                RWOp::Write(&mut wo),
            )
            .unwrap();
    }

    fn bar_register(&self, bar: BarN, addr: usize) {
        let offset = 16 + 4 * (bar as usize); // StdCfgReg::Bar(BarN) offset
        let mut buf = (addr as u32).to_le_bytes();
        let mut wo = WriteOp::from_buf(offset, &mut buf);
        self.topo
            .pci_cfg_rw(
                RoutedBusId(self.bdf.bus.get()),
                self.bdf.location,
                RWOp::Write(&mut wo),
            )
            .unwrap();
    }
}
impl Device for TestDevice {
    fn device_state(&self) -> &DeviceState {
        &self.pci_state
    }
    fn bar_rw(&self, bar: BarN, rwo: RWOp) {
        match bar {
            BarN::BAR0 => {
                // Wait to exit the device.
                self.mmio_started.wait();
                self.mmio_release.wait();
                self.pio_rw(rwo, &self.mmio_data);
            }
            BarN::BAR1 => {
                self.pio_rw(rwo, &self.mmio_data);
            }
            BarN::BAR2 => {
                if let RWOp::Write(wo) = rwo {
                    self.queue.pending.lock().unwrap().push_back(wo.read_u8());
                    self.block_attach
                        .notify(block::QueueId::from(0usize), None);
                }
            }
            _ => panic!("{bar:?} not supported"),
        }
    }
}
impl block::Device for TestDevice {
    fn attachment(&self) -> &DeviceAttachment {
        &self.block_attach
    }
}
impl Lifecycle for TestDevice {
    fn type_name(&self) -> &'static str {
        "pci-test-dev"
    }
    fn pause(&self) {
        self.pci_state.pause();
        self.block_attach.pause();
    }
    fn paused(&self) -> BoxFuture<'static, ()> {
        let pending_io = self.pci_state.paused();
        let backend_io = self.block_attach.none_processing();
        Box::pin(async move {
            pending_io.await;
            backend_io.await;
        })
    }
    fn resume(&self) {
        self.block_attach.resume();
        self.pci_state.resume();
    }
}

/// Block device queue used to attach a [TestDevice] to a [TestBackend].
#[derive(Default)]
struct TestQueue {
    /// Operations waiting to be picked-up by the backend.
    pending: Mutex<VecDeque<u8>>,
    /// Operations completed.
    done: Mutex<Vec<(u8, bool)>>,
    /// Notifies [Self::wait_done] every time a request completes.
    done_cv: Condvar,
}
impl TestQueue {
    /// Blocks until [Self::done] has at least `n` elements.
    fn wait_done(&self, n: usize) -> Vec<(u8, bool)> {
        let guard = self.done.lock().unwrap();
        self.done_cv.wait_while(guard, |done| done.len() < n).unwrap().clone()
    }
}
impl DeviceQueue for TestQueue {
    type Token = u8;
    fn next_req(&self) -> Option<(block::Request, u8, Option<Instant>)> {
        let next = self.pending.lock().unwrap().pop_front()?;
        // Write value x on offset x of guest memory.
        let offset = next as u64;
        let req = block::Request::new_read(
            next as usize,
            TEST_BACKEND_BLOCK_SIZE as usize,
            vec![GuestRegion(GuestAddr(SCAFFOLD_RAM_ADDR as u64 + offset), 1)],
        );

        Some((req, next, None))
    }

    fn complete(&self, _: block::Operation, res: block::Result, value: u8) {
        let ok = matches!(res, block::Result::Success);
        self.done.lock().unwrap().push((value, ok));
        self.done_cv.notify_all();
    }

    fn abandon(&self, _: u8) {}
}
