// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use acpi_tables::{aml, sdt::Sdt, Aml, AmlSink};

use crate::hw::pci::topology::FinishedTopology;

use super::aml::{devids, io_port, methods, name_seg, names, *};
use super::Gpe;

// Common names used throughout the table.
pub const PCI_EJECT: &str = "PCEJ";
pub const PCI_NOTIFY: &str = "PCNT";
pub const DEVICE_NOTIFY: &str = "DVNT";
pub const BUS_NUMBER: &str = "BNUM";
pub const BUS_SELECTOR: &str = "BSEL";
pub const BUS_LOCK: &str = "BLCK";
pub const BUS_EJECTION: &str = "B0EJ";
pub const PCI_UP: &str = "PCIU";
pub const PCI_DOWN: &str = "PCID";

// I/O ports addresses and lengths.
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
    pub pci_topology: &'a FinishedTopology,
}
impl<'a> Aml for SsdtPciHotplug<'a> {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        let mut ssdt = Vec::new();

        // Scope (_GPE)
        aml::Scope::new(
            "\\_GPE".into(),
            vec![
                // Method (_E01)
                &methods::GpeHandler::new(
                    Gpe::PciHotplug.event(),
                    vec![
                        &aml::Acquire::new(
                            format!("\\_SB_.PCI0.{BUS_LOCK}").as_str().into(),
                            0xFFFF,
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
                        &aml::Acquire::new(BUS_LOCK.into(), 0xffff),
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
                // PCI topology: devices and notification methods.
                self.pci_topology,
            ],
        )
        .to_aml_bytes(&mut ssdt);

        // SSDT table.
        let mut sdt = Sdt::new(*b"SSDT", 36, 1, *b"OXIDE ", *b"PCIHPLUG", 0x1);
        sdt.append_slice(ssdt.as_slice());
        sdt.to_aml_bytes(sink);
    }
}
