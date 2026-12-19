// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Collection of AML helpers and wrappers.

use super::AcpiVariant;
use acpi_tables::{aml, Aml, AmlSink};
use std::collections::HashSet;

// Flags used to defined ACPI methods concurrency control.
//
// See ACPI section 19.6.84 "Method (Declare Control Method)" for authoritative
// information about these flags.

/// Declare the ASL method marked as "Serialized", meaning it is not safe for
/// use by multiple concurrent threads.
pub const SERIALIZED: bool = true;

/// Declare the ASL method marked as "NotSerialized", meaning it is safe for
/// concurrent access (does not declare objects internally, etc)
pub const NOT_SERIALIZED: bool = false;

/// Timeout value for the `Acquire` operator that indicates no timeout.
///
/// ACPI rev. 6.6 section 19.6.2 "Acquire (Acquire a Mutex)"
pub const ACQUIRE_NO_TIMEOUT: u16 = 0xffff;

/// Common notification values used in calls to the `Notify` operator.
///
/// ACPI rev. 6.6 table 5.226 "Device Object Notification Values"
#[repr(u16)]
#[derive(Copy, Clone)]
pub enum CommonNotification {
    DeviceCheck = 1,
    EjectRequest = 3,
}
impl Aml for CommonNotification {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        (*self as u16).to_aml_bytes(sink);
    }
}

/// Creates an IO port with a fixed port number.
///
/// The AML IO operation takes a min and max range of acceptable port numbers.
/// To create a fixed IO port allocation, min and max must be set to the same
/// value, which can look confusing.
///
/// Relocatable IO ports should be created using a similar wrapper.
///
/// The value for alignment is irrelevant when min and max are the same, but is
/// kept here to keep the ACPI tables consistent with the original EDK2 values.
///
/// ACPI rev. 6.6 section 6.4.2.5 "I/O Port Descriptor"
pub fn io_port(port: u16, alignment: u8, length: u8) -> aml::IO {
    aml::IO::new(port, port, alignment, length)
}

/// Turns a string into a array of four bytes, as expected by some AML
/// functions.
pub const fn name_seg(s: &str) -> [u8; 4] {
    match s.as_bytes().first_chunk::<4>() {
        Some(seg) if s.len() == 4 => *seg,
        _ => panic!("AML name segment must be exactly 4 bytes"),
    }
}

/// Wrapper for an `Aml` that only writes the AML bytecode to the sink if the
/// target [`AcpiVariant`] is present in the filter.
pub struct AcpiVariantFilter<'a> {
    target: AcpiVariant,
    filter: HashSet<AcpiVariant>,
    inner: &'a dyn Aml,
}
impl<'a> AcpiVariantFilter<'a> {
    pub fn new(
        target: AcpiVariant,
        filter: Vec<AcpiVariant>,
        inner: &'a dyn Aml,
    ) -> Self {
        Self { target, filter: HashSet::from_iter(filter), inner }
    }
}
impl<'a> Aml for AcpiVariantFilter<'a> {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        if !self.filter.contains(&self.target) {
            return;
        }
        self.inner.to_aml_bytes(sink);
    }
}

/// Constructors for ACPI paths defined in the ACPI specification.
///
/// ACPI rev. 6.6 section 5.3 "ACPI Namespace" describes the (limited) syntax
/// for names; you may want to read before adding or editing items in this
/// module.
pub mod paths {
    use acpi_tables::aml;

    macro_rules! path {
        ($fn:ident, $name:expr) => {
            pub fn $fn() -> aml::Path {
                aml::Path::new($name)
            }
        };
    }

    // Object that evaluates to a device's address on its parent bus.
    //
    // ACPI rev. 6.6 section 6.1.1 "_ADR (Address)"
    path!(adr, "_ADR");

    // PCI bus number set up by the platform boot firmware.
    //
    // ACPI rev. 6.6 section 6.5.5 "_BBN (Base Bus Number)"
    path!(bbn, "_BBN");

    // Object that evaluates to a device's Plug and Play-compatible ID list.
    //
    // ACPI rev. 6.6 section 6.1.2 "_CID (Compatible ID)"
    path!(cid, "_CID");

    // Object that specifies a device's current resource settings, or a control
    // method that generates such an object.
    //
    // ACPI rev. 6.6 section 6.2.2 "_CRS (Current Resource Settings)"
    path!(crs, "_CRS");

    // Object that associates a logical software name (for example, COM1) with
    // a device.
    //
    // ACPI rev. 6.6 section 6.1.4 "_DDN (DOS Device Name)"
    path!(ddn, "_DDN");

    // Control method that disables a device.
    //
    // ACPI rev. 6.6 section 6.2.3 "_DIS (Disable)"
    path!(dis, "_DIS");

    // Scope for general-purpose events.
    //
    // ACPI rev. 6.6 section 5.6.8 "Predefined ACPI Names for Objects, Methods,
    // and Resources".
    path!(gpe, "_GPE");

    // Object that evaluates to a device's Plug and Play hardware ID.
    //
    // ACPI rev. 6.6 section 6.1.5 "_HID (Hardware ID)"
    path!(hid, "_HID");

    // An object that specifies a device's possible resource settings, or a
    // control method that generates such an object.
    //
    // ACPI rev. 6.6 section 6.2.13 "_PRS (Possible Resource Settings)"
    path!(prs, "_PRS");

    // Object that specifies the PCI interrupt routing table.
    //
    // ACPI rev. 6.6 section 6.2.14 "_PRT (PCI Routing Table)"
    path!(prt, "_PRT");

    // Control method that sets a device's settings.
    //
    // ACPI rev. 6.6 section 6.2.17 "_SRS (Set Resource Settings)"
    path!(srs, "_SRS");

    // Control method that returns a device's status.
    //
    // ACPI rev. 6.6 section 6.3.7 "_STA (Device Status)"
    path!(sta, "_STA");

    // Object that evaluates to a slot-unique ID number for a slot.
    //
    // ACPI rev. 6.6 section 6.1.11 "_SUN (Slot User Number)"
    path!(sun, "_SUN");

    // Object that specifies a device's unique persistent ID, or a control
    // method that generates it.
    //
    // ACPI rev. 6.6 section 6.1.12 "_UID (Unique ID)"
    path!(uid, "_UID");
}

/// Constructors for ACPI names defined in the ACPI specification.
///
/// Refer to [paths] for more information.
pub mod names {
    use super::paths;
    use acpi_tables::{aml, Aml, AmlSink};

    macro_rules! name {
        ($fn:ident) => {
            pub fn $fn(inner: &dyn Aml) -> aml::Name {
                aml::Name::new(paths::$fn(), inner)
            }
        };
    }

    name!(adr);
    name!(bbn);
    name!(cid);
    name!(crs);
    name!(ddn);
    name!(hid);
    name!(prs);
    name!(sun);
    name!(uid);

    pub fn sta(sta: StaDeviceStatus) -> aml::Name {
        aml::Name::new(paths::sta(), &sta)
    }

    bitflags! {
        /// Return value for `_STA` method.
        ///
        /// ACPI rev. 6.6 section 6.3.7 "_STA (Device Status)"
        #[derive(Copy, Clone)]
        pub struct StaDeviceStatus: u32 {
            const PRESENT = 1;
            const ENABLED = 1 << 1;
            const SHOW_IN_UI = 1 << 2;
            const FUNCTIONING = 1 << 3;
            const BATTERY_PRESENT = 1 << 4;
        }
    }
    impl Aml for StaDeviceStatus {
        fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
            self.bits().to_aml_bytes(sink);
        }
    }
}

/// Constructors for ACPI methods defined in the ACPI specification.
///
/// Refer to [paths] for more information.
pub mod methods {
    use super::paths;
    use crate::firmware::acpi::gpe::Event;
    use acpi_tables::{aml, Aml, AmlSink};

    macro_rules! method {
        ($fn:ident) => {
            pub fn $fn<'a>(
                args: u8,
                serialized: bool,
                children: Vec<&'a dyn Aml>,
            ) -> aml::Method<'a> {
                aml::Method::new(paths::$fn(), args, serialized, children)
            }
        };
    }

    method!(crs);
    method!(dis);
    method!(prs);
    method!(prt);
    method!(srs);
    method!(sta);

    /// Generates AML code for an ACPI method to handle a general-purpose event
    /// (GPE). The method is named `_Exx` or `_Lxx` depending on the event
    /// details.
    pub struct GpeHandler<'a> {
        gpe: Event,
        body: Vec<&'a dyn Aml>,
    }
    impl<'a> GpeHandler<'a> {
        pub fn new(gpe: Event, body: Vec<&'a dyn Aml>) -> Self {
            Self { gpe, body }
        }
    }
    impl Aml for GpeHandler<'_> {
        fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
            let name = format!(
                "_{}{:02X}",
                self.gpe.trigger().to_char(),
                self.gpe.number(),
            );
            aml::Method::new(name.as_str().into(), 0, false, self.body.clone())
                .to_aml_bytes(sink);
        }
    }

    #[cfg(test)]
    mod test {
        use super::*;
        use crate::firmware::acpi::gpe;

        #[test]
        fn gpe_handler() {
            let e_01 = GpeHandler::new(
                gpe::Event::new(0x01, gpe::Trigger::Edge),
                vec![],
            );
            let l_0c = GpeHandler::new(
                gpe::Event::new(0x0c, gpe::Trigger::Level),
                vec![],
            );

            let mut aml = Vec::new();
            e_01.to_aml_bytes(&mut aml);
            l_0c.to_aml_bytes(&mut aml);

            assert!(aml.windows(4).any(|w| w == b"_E01"));
            assert!(aml.windows(4).any(|w| w == b"_L0C"));
        }
    }
}

/// Device ID and Plug and Play (`PNP`) device codes used throughout ACPI
/// tables.  UEFI and ACPI use standardized IDs as described in
/// <https://uefi.org/PNP_ACPI_Registry>, which itself points to reserved device
/// IDs at <https://uefi.org/sites/default/files/resources/devids%20%285%29.txt>
pub mod devids {
    // --Interrupt Controllers--
    pub const AT_INT_CONTROLLER: &'static str = "PNP0000";

    // --Timers--
    pub const AT_TIMER: &'static str = "PNP0100";

    // --DMA--
    pub const AT_DMA_CONTROLLER: &'static str = "PNP0200";

    // --Keyboards--
    pub const IBM_ENHANCED_KEYBOARD: &'static str = "PNP0303";
    pub const MICROSOFT_RESERVED_KEYBOARD: &'static str = "PNP030B";

    // --Serial Devices--
    pub const COM_PORT_16550A: &'static str = "PNP0501";

    // --Peripheral Buses--
    pub const PCI_BUS: &'static str = "PNP0A03";

    // --Generic Devices--
    pub const GENERIC_CONTAINER: &'static str = "PNP0A06";

    // --Real Time Clock, BIOS, System board devices--
    pub const AT_SPEAKER_SOUND: &'static str = "PNP0800";
    pub const AT_REAL_TIME_CLOCK: &'static str = "PNP0B00";
    pub const GENERAL_ID: &'static str = "PNP0C02";
    pub const MATH_COPROCESSOR: &'static str = "PNP0C04";
    pub const PCI_INT_LINK: &'static str = "PNP0C0F";

    // --QEMU---
    // https://www.qemu.org/docs/master/specs/pvpanic.html
    pub const QEMU_PVPANIC: &'static str = "QEMU0001";
}
