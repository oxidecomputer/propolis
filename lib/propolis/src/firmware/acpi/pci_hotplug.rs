// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

use lazy_static::lazy_static;
use thiserror::Error;
use tokio::sync::Notify;

use crate::common::{RWOp, ReadOp, WriteOp};
use crate::hw::pci::topology::{HotplugTopology, LogicalBusId};
use crate::hw::pci::Bdf;
use crate::migrate::*;
use crate::util::regmap::RegMap;

use super::ssdt_pci_hotplug::{
    B0EJ_LEN, BNUM_LEN, BUS_EJECTION, BUS_NUMBER, PCID_LEN, PCIU_LEN, PCI_DOWN,
    PCI_HOTPLUG_IO_LEN, PCI_UP,
};

const BUS_0: LogicalBusId = LogicalBusId(0);

#[derive(Debug, Error, Eq, PartialEq)]
pub enum AcpiPciHotplugError {
    #[error("ACPI PCI hotplug is not initialized")]
    NotInitialized,

    #[error("invalid bus {0}")]
    InvalidBdfBus(Bdf),

    #[error("device {0} is not hotpluggable")]
    DeviceNotHotpluggable(Bdf),

    #[error("function {0} is not hotpluggable")]
    FunctionNotHotpluggable(Bdf),
}

pub struct AcpiPciHotplug {
    eject_notify: Notify,
    inner: Mutex<PciHotplugInner>,
    hotplug_topology: OnceLock<HotplugTopology>,
}
impl AcpiPciHotplug {
    pub fn new(log: slog::Logger) -> Self {
        Self {
            eject_notify: Notify::new(),
            inner: Mutex::new(PciHotplugInner::new(log)),
            hotplug_topology: OnceLock::new(),
        }
    }

    pub fn initialize(&self, topo: HotplugTopology) {
        assert!(
            topo.logical_bus_ids().any(|b| *b == BUS_0),
            "PCI hotplug topology has bus 0"
        );
        assert!(
            self.hotplug_topology.get().is_none(),
            "PCI topology is not initialized",
        );

        self.inner.lock().unwrap().set_hotplug_topology(&topo);
        self.hotplug_topology.set(topo).unwrap();
    }

    pub fn notify_attached(&self, bdf: Bdf) -> Result<(), AcpiPciHotplugError> {
        self.validate_bdf(bdf)?;
        self.inner.lock().unwrap().notify_attached(bdf)
    }

    pub fn request_eject(&self, bdf: Bdf) -> Result<(), AcpiPciHotplugError> {
        self.validate_bdf(bdf)?;
        self.inner.lock().unwrap().request_eject(bdf)
    }

    pub async fn ejected(&self, bdf: Bdf) -> Result<(), AcpiPciHotplugError> {
        self.validate_bdf(bdf)?;
        loop {
            let notified = self.eject_notify.notified();
            {
                let inner = self.inner.lock().unwrap();
                let ejecting = inner
                    .bus_state
                    .get(&LogicalBusId(bdf.bus.get()))
                    .ok_or(AcpiPciHotplugError::InvalidBdfBus(bdf))?
                    .ejecting(bdf.location.dev.get());
                if !ejecting {
                    return Ok(());
                }
            };
            notified.await;
        }
    }

    pub fn reset(&self) {
        self.inner.lock().unwrap().reset();
    }

    pub(super) fn pio_rw(&self, _: u16, rwo: RWOp) {
        let ejected = self.inner.lock().unwrap().pio_rw(rwo);
        if ejected {
            self.eject_notify.notify_waiters();
        }
    }

    fn export(&self) -> Result<migrate::AcpiPciHotplugV1, MigrateStateError> {
        let inner = self.inner.lock().unwrap();

        let mut bus_state = BTreeMap::new();
        for (id, state) in &inner.bus_state {
            if state.ejects_pending() {
                return Err(MigrateStateError::NotReadyForExport);
            }
            bus_state.insert(
                id.0,
                migrate::AcpiPciHotplugBusStateV1 { up: state.up },
            );
        }

        Ok(migrate::AcpiPciHotplugV1 { bus_state, bus: inner.bus.map(|b| b.0) })
    }

    fn import(
        &self,
        state: migrate::AcpiPciHotplugV1,
    ) -> Result<(), MigrateStateError> {
        let mut inner = self.inner.lock().unwrap();

        let matches = inner
            .bus_state
            .keys()
            .map(|k| k.0)
            .eq(state.bus_state.keys().copied());
        if !matches {
            return Err(MigrateStateError::ImportFailed(
                "Bus ID mismatch".to_string(),
            ));
        }

        if let Some(bus) = state.bus {
            if !inner.bus_state.contains_key(&LogicalBusId(bus)) {
                return Err(MigrateStateError::ImportFailed(
                    "Invalid BNUM".to_string(),
                ));
            }
        }

        inner.bus_state =
            BTreeMap::from_iter(state.bus_state.iter().map(|(k, v)| {
                (LogicalBusId(*k), BusState { up: v.up, down: 0 })
            }));
        inner.bus = state.bus.map(LogicalBusId);

        Ok(())
    }

    fn validate_bdf(&self, bdf: Bdf) -> Result<(), AcpiPciHotplugError> {
        if bdf.location.func.get() != 0 {
            return Err(AcpiPciHotplugError::FunctionNotHotpluggable(bdf));
        }

        let Some(topo) = self.hotplug_topology.get() else {
            return Err(AcpiPciHotplugError::NotInitialized);
        };

        let slot = topo
            .slots(LogicalBusId(bdf.bus.get()))
            .ok_or(AcpiPciHotplugError::InvalidBdfBus(bdf))?
            [bdf.location.dev.get() as usize];

        if !slot.is_hotpluggable() {
            return Err(AcpiPciHotplugError::DeviceNotHotpluggable(bdf));
        }
        Ok(())
    }
}
impl MigrateMulti for AcpiPciHotplug {
    fn export(
        &self,
        output: &mut PayloadOutputs,
        _: &MigrateCtx,
    ) -> Result<(), MigrateStateError> {
        output.push(self.export()?.into())?;
        Ok(())
    }

    fn import(
        &self,
        offer: &mut PayloadOffers,
        _: &MigrateCtx,
    ) -> Result<(), MigrateStateError> {
        self.import(offer.take()?)
    }
}

struct PciHotplugInner {
    bus_state: BTreeMap<LogicalBusId, BusState>,
    bus: Option<LogicalBusId>,
    log: slog::Logger,
}
impl PciHotplugInner {
    fn new(log: slog::Logger) -> Self {
        Self { bus_state: BTreeMap::new(), bus: None, log }
    }

    fn set_hotplug_topology(&mut self, topo: &HotplugTopology) {
        self.bus_state = BTreeMap::from_iter(
            topo.logical_bus_ids().map(|b| (*b, BusState::default())),
        );
        self.bus = Some(BUS_0);
    }

    fn notify_attached(&mut self, bdf: Bdf) -> Result<(), AcpiPciHotplugError> {
        let dev = bdf.location.dev.get();
        self.bus_state
            .get_mut(&LogicalBusId(bdf.bus.get()))
            .ok_or(AcpiPciHotplugError::InvalidBdfBus(bdf))?
            .hotplug(dev);

        probes::pci_hotplug_plug!(|| (bdf.bus.get(), dev));
        Ok(())
    }

    fn request_eject(&mut self, bdf: Bdf) -> Result<(), AcpiPciHotplugError> {
        let dev = bdf.location.dev.get();
        self.bus_state
            .get_mut(&LogicalBusId(bdf.bus.get()))
            .ok_or(AcpiPciHotplugError::InvalidBdfBus(bdf))?
            .hot_unplug(dev);

        probes::pci_hotplug_unplug!(|| (bdf.bus.get(), dev));
        Ok(())
    }

    fn reset(&mut self) {
        self.bus_state.iter_mut().for_each(|(_, s)| s.reset());
        self.bus = Some(BUS_0);
    }

    fn pio_rw(&mut self, mut rwo: RWOp) -> bool {
        let mut ejected = false;
        REGS.process(&mut rwo, |reg, rwo| match rwo {
            RWOp::Read(ro) => self.pio_read(reg, ro),
            RWOp::Write(wo) => ejected |= self.pio_write(reg, wo),
        });
        ejected
    }

    fn pio_read(&mut self, reg: &Register, ro: &mut ReadOp) {
        match reg {
            Register::PciUp => {
                let Some(bus) = self.bus else {
                    slog::debug!(
                        self.log,
                        "ignoring PCIU read after invalid bus update"
                    );
                    ro.fill(0);
                    probes::pci_hotplug_io_read_ignored!(|| reg.name());
                    return;
                };

                let bus_state = self.bus_state.get_mut(&bus).unwrap();
                let bits = bus_state.up;
                ro.write_u32(bits);

                // Clear PCIU on read.
                bus_state.up = 0;

                probes::pci_hotplug_io_read!(|| (reg.name(), bits));
            }
            Register::PciDown => {
                let Some(bus) = self.bus else {
                    slog::debug!(
                        self.log,
                        "ignoring PCID read after invalid bus update"
                    );
                    ro.fill(0);
                    probes::pci_hotplug_io_read_ignored!(|| reg.name());
                    return;
                };

                let bus_state = self.bus_state.get_mut(&bus).unwrap();
                let bits = bus_state.down;
                ro.write_u32(bits);

                probes::pci_hotplug_io_read!(|| (reg.name(), bits));
            }
            Register::Eject | Register::BusNumber => {
                // Guests never read BNUM or B0EJ.
                ro.fill(0);
                probes::pci_hotplug_io_read_ignored!(|| reg.name());
            }
        };
    }

    fn pio_write(&mut self, reg: &Register, wo: &mut WriteOp) -> bool {
        match reg {
            Register::PciUp | Register::PciDown => {
                // Guests should not write to PCIU or PCID.
                let bits = wo.read_u32();
                probes::pci_hotplug_io_write_ignored!(|| (reg.name(), bits));
                false
            }
            Register::Eject => {
                let bits = wo.read_u32();

                if !bits.is_power_of_two() {
                    slog::debug!(self.log, "invalid eject write {bits}");
                    probes::pci_hotplug_io_write_ignored!(|| (
                        reg.name(),
                        bits
                    ));
                    return false;
                }

                let Some(bus) = self.bus else {
                    slog::debug!(
                        self.log,
                        "ignoring eject write after invalid bus update"
                    );
                    probes::pci_hotplug_io_write_ignored!(|| (
                        reg.name(),
                        bits
                    ));
                    return false;
                };

                probes::pci_hotplug_io_write!(|| (reg.name(), bits));

                // Checked via is_power_of_two().
                let dev = bits.trailing_zeros() as u8;
                self.eject(bus, dev)
            }
            Register::BusNumber => {
                let bits = wo.read_u32();

                self.bus = u8::try_from(bits)
                    .ok()
                    .map(LogicalBusId)
                    .filter(|b| self.bus_state.contains_key(b));

                if self.bus.is_none() {
                    slog::debug!(self.log, "invalid bus write {bits}");
                    probes::pci_hotplug_io_write_ignored!(|| (
                        reg.name(),
                        bits
                    ));
                    return false;
                }

                probes::pci_hotplug_io_write!(|| (reg.name(), bits));
                false
            }
        }
    }

    fn eject(&mut self, bus: LogicalBusId, dev: u8) -> bool {
        let bus_state = self.bus_state.get_mut(&bus).unwrap();
        let ejecting = bus_state.ejecting(dev);
        if ejecting {
            bus_state.ejected(dev);
        } else {
            slog::info!(
                self.log,
                "Ignoring PCI device ejection for BDF {}.{dev}.0",
                bus.0,
            );
        }

        probes::pci_hotplug_eject!(|| (bus.0, dev));
        ejecting
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Register {
    PciUp,
    PciDown,
    Eject,
    BusNumber,
}
impl Register {
    const fn name(&self) -> &'static str {
        match self {
            Self::PciUp => PCI_UP,
            Self::PciDown => PCI_DOWN,
            Self::Eject => BUS_EJECTION,
            Self::BusNumber => BUS_NUMBER,
        }
    }
}

lazy_static! {
    static ref REGS: RegMap<Register> = {
        let layout = [
            (Register::PciUp, PCIU_LEN),
            (Register::PciDown, PCID_LEN),
            (Register::Eject, B0EJ_LEN),
            (Register::BusNumber, BNUM_LEN),
        ];
        RegMap::create_packed(PCI_HOTPLUG_IO_LEN.into(), &layout, None)
    };
}

#[derive(Default)]
struct BusState {
    up: u32,
    down: u32,
}
impl BusState {
    fn hotplug(&mut self, dev: u8) {
        self.up |= 1 << dev;
    }
    fn hot_unplug(&mut self, dev: u8) {
        self.down |= 1 << dev;
    }
    fn ejecting(&self, dev: u8) -> bool {
        self.down & (1 << dev) > 0
    }
    fn ejected(&mut self, dev: u8) {
        self.up &= !(1 << dev);
        self.down &= !(1 << dev);
    }
    fn ejects_pending(&self) -> bool {
        self.down != 0
    }
    fn reset(&mut self) {
        self.up = 0;
        // Keep `down` state so that any active pending ejection retries when
        // the guest resumes.
    }
}

pub mod migrate {
    use crate::migrate::*;
    use serde::{Deserialize, Serialize};
    use std::collections::BTreeMap;

    #[derive(Debug, Serialize, Deserialize)]
    pub struct AcpiPciHotplugBusStateV1 {
        pub up: u32,
    }

    #[derive(Debug, Serialize, Deserialize)]
    pub struct AcpiPciHotplugV1 {
        pub bus_state: BTreeMap<u8, AcpiPciHotplugBusStateV1>,
        pub bus: Option<u8>,
    }
    impl Schema<'_> for AcpiPciHotplugV1 {
        fn id() -> SchemaId {
            ("acpi-pci-hotplug", 1)
        }
    }
}

#[cfg(test)]
pub mod test {
    use super::*;
    use crate::hw::pci::topology::test::new_hotplug_topology;

    fn test_logger() -> slog::Logger {
        slog::Logger::root(slog::Discard, slog::o!())
    }

    pub fn read_pciu(hp: &AcpiPciHotplug) -> u32 {
        let mut buf = [0, 0, 0, 0];
        let offset = 0;
        let mut ro = ReadOp::from_buf(offset, &mut buf);
        hp.pio_rw(0, RWOp::Read(&mut ro));
        u32::from_le_bytes(buf)
    }

    pub fn read_pcid(hp: &AcpiPciHotplug) -> u32 {
        let mut buf = [0, 0, 0, 0];
        let offset = 4;
        let mut ro = ReadOp::from_buf(offset, &mut buf);
        hp.pio_rw(0, RWOp::Read(&mut ro));
        u32::from_le_bytes(buf)
    }

    fn write_eject(hp: &AcpiPciHotplug, dev: u8) {
        let buf = (1u32 << dev).to_le_bytes();
        let offset = 8;
        let mut wo = WriteOp::from_buf(offset, &buf);
        hp.pio_rw(0, RWOp::Write(&mut wo));
    }

    pub fn write_bnum(hp: &AcpiPciHotplug, bus: u32) {
        let buf = bus.to_le_bytes();
        let offset = 12;
        let mut wo = WriteOp::from_buf(offset, &buf);
        hp.pio_rw(0, RWOp::Write(&mut wo));
    }

    #[test]
    fn hotplug() {
        let dev1 = Bdf::new_unchecked(0, 2, 0);
        let dev2 = Bdf::new_unchecked(0, 3, 0);
        let dev3 = Bdf::new_unchecked(1, 1, 0);

        let hp = AcpiPciHotplug::new(test_logger());
        let topo = new_hotplug_topology(&[dev1, dev2, dev3]);
        hp.initialize(topo);

        hp.notify_attached(dev1).unwrap();
        hp.notify_attached(dev2).unwrap();
        hp.notify_attached(dev3).unwrap();

        // Guest reads PCIU and PCID for bus 0;
        write_bnum(&hp, 0);
        assert_eq!(read_pciu(&hp), 0b1100);
        assert_eq!(read_pcid(&hp), 0b0000);

        // Guest reads PCIU and PCID for bus 1;
        write_bnum(&hp, 1);
        assert_eq!(read_pciu(&hp), 0b0010);
        assert_eq!(read_pcid(&hp), 0b0000);

        // Hotplug invalid BDF function.
        let non_zero_fn_bdf = Bdf::new_unchecked(0, 2, 1);
        let e = hp.notify_attached(non_zero_fn_bdf);
        assert!(matches!(
            e,
            Err(AcpiPciHotplugError::FunctionNotHotpluggable(_))
        ));

        let invalid_bus_bdf = Bdf::new_unchecked(3, 2, 0);
        let e = hp.notify_attached(invalid_bus_bdf);
        assert!(matches!(e, Err(AcpiPciHotplugError::InvalidBdfBus(_))));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hot_unplug() {
        let dev1 = Bdf::new_unchecked(0, 1, 0);
        let dev2 = Bdf::new_unchecked(0, 2, 0);
        let dev3 = Bdf::new_unchecked(1, 3, 0);

        let hp = AcpiPciHotplug::new(test_logger());
        let topo = new_hotplug_topology(&[dev1, dev2, dev3]);
        hp.initialize(topo);

        hp.request_eject(dev1).unwrap();
        hp.request_eject(dev2).unwrap();
        hp.request_eject(dev3).unwrap();

        // Ejected futures are pending.
        let dev1_ejected = hp.ejected(dev1);
        tokio::pin!(dev1_ejected);
        assert!(futures::poll!(dev1_ejected).is_pending());

        let dev2_ejected = hp.ejected(dev2);
        tokio::pin!(dev2_ejected);
        assert!(futures::poll!(dev2_ejected).is_pending());

        let dev3_ejected = hp.ejected(dev3);
        tokio::pin!(dev3_ejected);
        assert!(futures::poll!(dev3_ejected).is_pending());

        // Guest reads PCIU and PCID for bus 0;
        write_bnum(&hp, 0);
        assert_eq!(read_pciu(&hp), 0b0000);
        assert_eq!(read_pcid(&hp), 0b0110);

        // Guest executes _EJ0 for each ejected slot.
        write_bnum(&hp, 0);
        write_eject(&hp, 1);
        assert_eq!(read_pciu(&hp), 0b0000);
        assert_eq!(read_pcid(&hp), 0b0100);
        hp.ejected(dev1).await.unwrap();

        write_bnum(&hp, 0);
        write_eject(&hp, 2);
        assert_eq!(read_pciu(&hp), 0b0000);
        assert_eq!(read_pcid(&hp), 0b0000);
        hp.ejected(dev2).await.unwrap();

        write_bnum(&hp, 1);
        write_eject(&hp, 3);
        assert_eq!(read_pciu(&hp), 0b0000);
        assert_eq!(read_pcid(&hp), 0b0000);
        hp.ejected(dev3).await.unwrap();

        // Hot-unplug invalid BDF function.
        let non_zero_fn_bdf = Bdf::new_unchecked(0, 2, 1);
        let e = hp.request_eject(non_zero_fn_bdf);
        assert!(matches!(
            e,
            Err(AcpiPciHotplugError::FunctionNotHotpluggable(_))
        ));

        let invalid_bus_bdf = Bdf::new_unchecked(3, 2, 0);
        let e = hp.request_eject(invalid_bus_bdf);
        assert!(matches!(e, Err(AcpiPciHotplugError::InvalidBdfBus(_))));

        // Write invalid BNUM. Eject is no-op.
        hp.request_eject(dev1).unwrap();
        write_bnum(&hp, 3);
        write_eject(&hp, 1);
        // Write correct BNUM. Eject works.
        write_bnum(&hp, 0);
        write_eject(&hp, 1);
        hp.ejected(dev1).await.unwrap();
    }

    #[test]
    fn bnum_update() {
        let dev0 = Bdf::new_unchecked(0, 1, 0);
        let dev1 = Bdf::new_unchecked(1, 1, 0);

        let hp = AcpiPciHotplug::new(test_logger());
        let topo = new_hotplug_topology(&[dev0, dev1]);
        hp.initialize(topo);

        write_bnum(&hp, 0);
        assert_eq!(hp.inner.lock().unwrap().bus.unwrap(), LogicalBusId(0));
        write_bnum(&hp, 1);
        assert_eq!(hp.inner.lock().unwrap().bus.unwrap(), LogicalBusId(1));

        // Guest can't set BNUM to more buses than exist.
        write_bnum(&hp, 2);
        assert!(hp.inner.lock().unwrap().bus.is_none());

        // Guest can't set BNUM to than u8.
        write_bnum(&hp, 300);
        assert!(hp.inner.lock().unwrap().bus.is_none());

        // Reading values with an invalid BNUM returns 0.
        assert_eq!(read_pciu(&hp), 0);
        assert_eq!(read_pcid(&hp), 0);
    }
}

#[usdt::provider(provider = "propolis")]
mod probes {
    fn pci_hotplug_plug(bus: u8, dev: u8) {}
    fn pci_hotplug_unplug(bus: u8, dev: u8) {}
    fn pci_hotplug_eject(bus: u8, dev: u8) {}
    fn pci_hotplug_io_read(reg: &str, value: u32) {}
    fn pci_hotplug_io_write(reg: &str, value: u32) {}
    fn pci_hotplug_io_read_ignored(reg: &str) {}
    fn pci_hotplug_io_write_ignored(reg: &str, value: u32) {}
}
