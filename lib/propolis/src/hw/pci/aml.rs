// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::BTreeSet;

use acpi_tables::{aml, Aml, AmlSink};

use crate::firmware::acpi::aml::{names, paths, NOT_SERIALIZED};
use crate::firmware::acpi::ssdt_pci_hotplug::{
    BUS_NUMBER, BUS_SELECTOR, DEVICE_NOTIFY, PCI_DOWN, PCI_EJECT, PCI_NOTIFY,
    PCI_UP,
};

use super::hotplug::HotpluggableSlots;

const NOTIFY_DEVICE_CHECK: u64 = 1;
const NOTIFY_EJECT_REQUEST: u64 = 3;

pub struct Bus {
    number: u8,
    hotpluggable_slots: Vec<Slot>,
    bridges: Vec<Bridge>,
}
impl Bus {
    pub fn new<S, B>(number: u8, slots_fn: &S, bridges_fn: &B) -> Self
    where
        S: Fn(u8) -> HotpluggableSlots,
        B: Fn(u8) -> Option<BTreeSet<(u8, u8)>>,
    {
        let hotpluggable_slots: Vec<_> =
            slots_fn(number).iter().map(Slot::new).collect();

        let mut bridges = Vec::new();
        if let Some(b) = bridges_fn(number) {
            for (bdf, bus_id) in b.iter() {
                let bus = Bus::new(*bus_id, slots_fn, bridges_fn);
                bridges.push(Bridge::new(*bdf, bus));
            }
        }
        Self { number, hotpluggable_slots, bridges }
    }
}
impl Aml for Bus {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        // Name (BSEL)
        aml::Name::new(BUS_SELECTOR.into(), &self.number).to_aml_bytes(sink);

        // Devices
        self.hotpluggable_slots.iter().for_each(|s| s.to_aml_bytes(sink));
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
            vec![&DvntBody { slots: &self.hotpluggable_slots }],
        )
        .to_aml_bytes(sink);
    }
}

struct Slot {
    name: String,
    number: u8,
    addr: u64,
}
impl Slot {
    fn new(number: u8) -> Self {
        Self {
            name: format!("D{:02}0", number),
            number,
            addr: (number as u64) << 16,
        }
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
        Self { name: format!("D{:02}0", slot), addr: (slot as u64) << 16, bus }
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
            vec![&aml::Path::new(PCI_UP), &NOTIFY_DEVICE_CHECK],
        )
        .to_aml_bytes(sink);
        aml::MethodCall::new(
            DEVICE_NOTIFY.into(),
            vec![&aml::Path::new(PCI_DOWN), &NOTIFY_EJECT_REQUEST],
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
