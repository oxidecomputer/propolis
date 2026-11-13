// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use acpi_tables::{aml, sdt::Sdt, Aml, AmlSink};

use crate::hw::pci::topology::{
    HotplugSlotState, HotplugTopology, LogicalBusId,
};

use super::aml::*;
use super::Gpe;

// Common names used throughout the table.
pub const BUS_NUMBER: &str = "BNUM";
pub const BUS_EJECTION: &str = "B0EJ";
pub const PCI_UP: &str = "PCIU";
pub const PCI_DOWN: &str = "PCID";
const PCI_EJECT: &str = "PCEJ";
const PCI_NOTIFY: &str = "PCNT";
const DEVICE_NOTIFY: &str = "DVNT";
const BUS_SELECTOR: &str = "BSEL";
const BUS_LOCK: &str = "BLCK";

// I/O port addresses and lengths.
pub const PCI_HOTPLUG_IO_ADDR: u16 = 0xae00;
pub const PCI_HOTPLUG_IO_LEN: u8 =
    PCI_STATUS_IO_LEN + SLOT_EJECT_IO_LEN + BUS_NUMBER_IO_LEN;

pub const PCIU_LEN: usize = 4;
pub const PCID_LEN: usize = 4;
pub const B0EJ_LEN: usize = 4;
pub const BNUM_LEN: usize = 4;

const PCI_STATUS_IO_ADDR: u16 = PCI_HOTPLUG_IO_ADDR;
const PCI_STATUS_IO_LEN: u8 = (PCIU_LEN + PCID_LEN) as u8;

const SLOT_EJECT_IO_ADDR: u16 = PCI_STATUS_IO_ADDR + PCI_STATUS_IO_LEN as u16;
const SLOT_EJECT_IO_LEN: u8 = B0EJ_LEN as u8;

const BUS_NUMBER_IO_ADDR: u16 = SLOT_EJECT_IO_ADDR + SLOT_EJECT_IO_LEN as u16;
const BUS_NUMBER_IO_LEN: u8 = BNUM_LEN as u8;

pub struct SsdtPciHotplug<'a> {
    pub pci_topology: &'a HotplugTopology,
}
impl<'a> Aml for SsdtPciHotplug<'a> {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        let mut ssdt = Vec::new();

        // Scope (\_GPE)
        aml::Scope::new(
            "\\_GPE".into(),
            vec![
                // Method (_E01)
                &methods::GpeHandler::new(
                    Gpe::PciHotplug.event(),
                    vec![
                        &aml::Acquire::new(
                            format!("\\_SB_.PCI0.{BUS_LOCK}").as_str().into(),
                            ACQUIRE_NO_TIMEOUT,
                        ),
                        &aml::MethodCall::new(
                            format!("\\_SB_.PCI0.{PCI_NOTIFY}").as_str().into(),
                            vec![],
                        ),
                        &aml::Release::new(
                            format!("\\_SB_.PCI0.{BUS_LOCK}").as_str().into(),
                        ),
                    ],
                ),
            ],
        )
        .to_aml_bytes(&mut ssdt);

        // Scope (\_SB.PCI0)
        aml::Scope::new(
            "\\_SB_.PCI0".into(),
            vec![
                // Device (PHPR)
                &aml::Device::new(
                    "PHPR".into(),
                    vec![
                        &names::hid(&devids::GENERIC_CONTAINER),
                        &names::uid(&"PCI Hotplug resources"),
                        &names::sta(
                            DeviceStatus::PRESENT
                                | DeviceStatus::ENABLED
                                | DeviceStatus::FUNCTIONING,
                        ),
                        &names::crs(&aml::ResourceTemplate::new(vec![
                            &io_port(
                                PCI_HOTPLUG_IO_ADDR,
                                0x01,
                                PCI_HOTPLUG_IO_LEN,
                            ),
                        ])),
                    ],
                ),
                // OperationRegion (PCST)
                &aml::OpRegion::new(
                    "PCST".into(),
                    aml::OpRegionSpace::SystemIO,
                    &PCI_STATUS_IO_ADDR,
                    &PCI_STATUS_IO_LEN,
                ),
                &aml::Field::new(
                    "PCST".into(),
                    aml::FieldAccessType::DWord,
                    aml::FieldLockRule::NoLock,
                    aml::FieldUpdateRule::WriteAsZeroes,
                    vec![
                        aml::FieldEntry::Named(name_seg(PCI_UP), PCIU_LEN * 8),
                        aml::FieldEntry::Named(
                            name_seg(PCI_DOWN),
                            PCID_LEN * 8,
                        ),
                    ],
                ),
                // OperationRegion (SEJ)
                &aml::OpRegion::new(
                    "SEJ_".into(),
                    aml::OpRegionSpace::SystemIO,
                    &SLOT_EJECT_IO_ADDR,
                    &SLOT_EJECT_IO_LEN,
                ),
                &aml::Field::new(
                    "SEJ_".into(),
                    aml::FieldAccessType::DWord,
                    aml::FieldLockRule::NoLock,
                    aml::FieldUpdateRule::WriteAsZeroes,
                    vec![aml::FieldEntry::Named(
                        name_seg(BUS_EJECTION),
                        B0EJ_LEN * 8,
                    )],
                ),
                // OperationRegion (BNMR)
                &aml::OpRegion::new(
                    "BNMR".into(),
                    aml::OpRegionSpace::SystemIO,
                    &BUS_NUMBER_IO_ADDR,
                    &BUS_NUMBER_IO_LEN,
                ),
                &aml::Field::new(
                    "BNMR".into(),
                    aml::FieldAccessType::DWord,
                    aml::FieldLockRule::NoLock,
                    aml::FieldUpdateRule::WriteAsZeroes,
                    vec![aml::FieldEntry::Named(
                        name_seg(BUS_NUMBER),
                        BNUM_LEN * 8,
                    )],
                ),
                // Mutex (BLCK)
                &aml::Mutex::new(BUS_LOCK.into(), 0x0),
                // Method (PCEJ)
                &aml::Method::new(
                    PCI_EJECT.into(),
                    2,
                    NOT_SERIALIZED,
                    vec![
                        &aml::Acquire::new(BUS_LOCK.into(), ACQUIRE_NO_TIMEOUT),
                        &aml::Store::new(
                            &aml::Path::new(BUS_NUMBER),
                            &aml::Arg(0),
                        ),
                        &aml::Store::new(
                            &aml::Path::new(BUS_EJECTION),
                            &aml::ShiftLeft::new(
                                &aml::ZERO,
                                &aml::ONE,
                                &aml::Arg(1),
                            ),
                        ),
                        &aml::Release::new(BUS_LOCK.into()),
                        &aml::Return::new(&aml::ZERO),
                    ],
                ),
                // Devices and methods representing PCI slots, bridges and
                // buses. Bus 0 should always be present.
                &Bus::new(LogicalBusId(0), self.pci_topology),
            ],
        )
        .to_aml_bytes(&mut ssdt);

        // SSDT table.
        let mut sdt = Sdt::new(*b"SSDT", 36, 1, *b"OXIDE ", *b"PCIHPLUG", 0x1);
        sdt.append_slice(ssdt.as_slice());
        sdt.to_aml_bytes(sink);
    }
}

struct Bus {
    number: u8,
    slots: Vec<Slot>,
    bridges: Vec<Bridge>,
}
impl Bus {
    fn new(bus_id: LogicalBusId, topo: &HotplugTopology) -> Self {
        let mut slots = Vec::new();
        let mut bridges = Vec::new();

        for (i, s) in topo.slots(bus_id).unwrap().iter().enumerate() {
            match *s {
                HotplugSlotState::Hotpluggable => {
                    slots.push(Slot::new(i as u8));
                }
                HotplugSlotState::Bridge { downstream_bus_id } => {
                    bridges.push(Bridge::new(
                        i as u8,
                        Bus::new(downstream_bus_id, topo),
                    ));
                }
                HotplugSlotState::NotHotpluggable => {}
            }
        }
        Self { number: bus_id.0, slots, bridges }
    }
}
impl Aml for Bus {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        // Name (BSEL)
        aml::Name::new(BUS_SELECTOR.into(), &self.number).to_aml_bytes(sink);

        // Devices
        self.slots.iter().for_each(|s| s.to_aml_bytes(sink));
        self.bridges.iter().for_each(|s| s.to_aml_bytes(sink));

        // Method (PCNT)
        aml::Method::new(
            PCI_NOTIFY.into(),
            0,
            NOT_SERIALIZED,
            vec![&PcntBody { number: self.number, bridges: &self.bridges }],
        )
        .to_aml_bytes(sink);

        // Method (DVNT)
        aml::Method::new(
            DEVICE_NOTIFY.into(),
            2,
            NOT_SERIALIZED,
            vec![&DvntBody { slots: &self.slots }],
        )
        .to_aml_bytes(sink);
    }
}

struct PcntBody<'a> {
    number: u8,
    bridges: &'a [Bridge],
}
impl<'a> Aml for PcntBody<'a> {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        aml::Store::new(&aml::Path::new(BUS_NUMBER), &self.number)
            .to_aml_bytes(sink);

        aml::MethodCall::new(
            DEVICE_NOTIFY.into(),
            vec![&aml::Path::new(PCI_UP), &CommonNotification::DeviceCheck],
        )
        .to_aml_bytes(sink);
        aml::MethodCall::new(
            DEVICE_NOTIFY.into(),
            vec![&aml::Path::new(PCI_DOWN), &CommonNotification::EjectRequest],
        )
        .to_aml_bytes(sink);

        for bridge in self.bridges {
            aml::MethodCall::new(
                format!("^{}.{PCI_NOTIFY}", bridge.name).as_str().into(),
                vec![],
            )
            .to_aml_bytes(sink);
        }
    }
}

struct DvntBody<'a> {
    slots: &'a [Slot],
}
impl<'a> Aml for DvntBody<'a> {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        for slot in self.slots {
            aml::If::new(
                &aml::And::new(
                    &aml::ZERO,
                    &aml::Arg(0),
                    &(1_u64 << slot.number),
                ),
                vec![&aml::Notify::new(
                    &aml::Path::new(&slot.name),
                    &aml::Arg(1),
                )],
            )
            .to_aml_bytes(sink)
        }
    }
}

struct Slot {
    number: u8,
    name: String,
    addr: u64,
}
impl Slot {
    fn new(number: u8) -> Self {
        Self {
            number,
            name: Self::device_name(number),
            addr: Self::device_addr(number),
        }
    }

    fn device_name(dev: u8) -> String {
        format!("D{:02}0", dev)
    }

    const fn device_addr(dev: u8) -> u64 {
        (dev as u64) << 16
    }
}
impl Aml for Slot {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        aml::Device::new(
            self.name.as_str().into(),
            vec![
                &names::adr(&self.addr),
                &names::sun(&self.number),
                &aml::Method::new(
                    "_EJ0".into(),
                    1,
                    NOT_SERIALIZED,
                    vec![&aml::MethodCall::new(
                        PCI_EJECT.into(),
                        vec![&aml::Path::new(BUS_SELECTOR), &paths::sun()],
                    )],
                ),
            ],
        )
        .to_aml_bytes(sink);
    }
}

struct Bridge {
    name: String,
    addr: u64,
    bus: Bus,
}
impl Bridge {
    fn new(slot: u8, bus: Bus) -> Self {
        Self {
            name: Slot::device_name(slot),
            addr: Slot::device_addr(slot),
            bus,
        }
    }
}
impl Aml for Bridge {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        aml::Device::new(
            self.name.as_str().into(),
            vec![&names::adr(&self.addr), &self.bus],
        )
        .to_aml_bytes(sink);
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::firmware::acpi::test::*;

    #[test]
    fn ssdt() {
        let mut bus0 = [HotplugSlotState::Hotpluggable; 32];
        bus0[0] = HotplugSlotState::NotHotpluggable;
        bus0[1] = HotplugSlotState::NotHotpluggable;
        bus0[3] = HotplugSlotState::NotHotpluggable;
        bus0[5] = HotplugSlotState::NotHotpluggable;
        bus0[6] =
            HotplugSlotState::Bridge { downstream_bus_id: LogicalBusId(1) };

        let mut bus1 = [HotplugSlotState::Hotpluggable; 32];
        bus1[4] =
            HotplugSlotState::Bridge { downstream_bus_id: LogicalBusId(3) };

        let bus3 = [HotplugSlotState::Hotpluggable; 32];

        let mut pci_topology = HotplugTopology::new();
        pci_topology.add_bus(LogicalBusId(0), bus0);
        pci_topology.add_bus(LogicalBusId(1), bus1);
        pci_topology.add_bus(LogicalBusId(3), bus3);

        let ssdt = SsdtPciHotplug { pci_topology: &pci_topology };
        let mut sink = Vec::new();
        ssdt.to_aml_bytes(&mut sink);

        assert_acpi_table(
            include_bytes!("./testdata/ssdt_pci_hotplug.dat"),
            &sink,
        );
    }
}
