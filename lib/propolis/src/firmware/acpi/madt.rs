// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Generates a MADT/APIC ACPI table for an instance.
//!
//! The [`Madt`] struct implements the `Aml` trait of the `acpi_tables` crate
//! and can write the AML bytecode to any AmlSink, like a `Vec<u8>`.

use super::{
    AcpiVariant, IO_APIC_ADDR, LOCAL_APIC_ADDR, OEM_ID, OEM_REVISION,
    OEM_TABLE_ID, PCI_LINK_IRQS,
};
use acpi_tables::{madt, Aml, AmlSink};

const IO_APIC_ID: u8 = 0x02;
const IO_APIC_GSI_BASE: u32 = 0x0000;

const TIMER_IRQ: u8 = 0;
const TIMER_GSI: u32 = 2;

const LOCAL_APIC_INT_NUMBER: u8 = 1;

/// The xAPIC broadcast ID, which can't be assigned to a processor. APIC IDs at
/// or above this must be described with Processor Local x2APIC structures.
const XAPIC_BROADCAST_ID: u8 = 0xff;

/// UID that refers to all processors in a Local x2APIC NMI structure.
const X2APIC_BROADCAST_ID: u32 = 0xffff_ffff;

pub fn has_x2apic(ids: &[u32]) -> bool {
    ids.iter().any(|i| *i >= XAPIC_BROADCAST_ID as u32)
}

/// Configuration for generating a MADT table.
pub struct MadtConfig {
    /// The ACPI table variant to use.
    pub acpi_variant: AcpiVariant,

    /// vCPU IDs of the VM's vCPUs, in ascending order.
    pub vcpu_ids: Vec<u32>,
}

/// The MADT/APIC table describes the interrupts for the entire system.
///
/// ACPI rev. 6.6 section 5.2.12 "Multiple APIC Description Table (MADT)"
pub struct Madt {
    config: MadtConfig,
}

impl Madt {
    pub fn new(config: MadtConfig) -> Self {
        Self { config }
    }
}

// Values retained from the original EDK2 static tables.
//
// https://github.com/oxidecomputer/edk2/blob/f33871f488bfbbc080e0f7e3881e04d0db0b6367/OvmfPkg/AcpiTables/Madt.aslc
// https://github.com/oxidecomputer/edk2/blob/f33871f488bfbbc080e0f7e3881e04d0db0b6367/OvmfPkg/AcpiPlatformDxe/Qemu.c#L58
//
// fwts currently reports 3 medium failures for this table when x2APIC is not
// used:
//   - madt: LAPIC has no matching processor UID 0
//   - madt: LAPIC has no matching processor UID 1
//   - madt: LAPICNMI has no matching processor UID 255
impl Aml for Madt {
    fn to_aml_bytes(&self, sink: &mut dyn AmlSink) {
        // The original EDK2 tables used MADT revision 1, but x2APIC support
        // was added in revision 3. Bump revision only if x2APIC is used to
        // keep the table consistent.
        let has_x2apic = has_x2apic(&self.config.vcpu_ids);
        let rev = if has_x2apic { 3 } else { 1 };
        let mut table = madt::MADT::new(
            rev,
            *OEM_ID,
            *OEM_TABLE_ID,
            OEM_REVISION,
            madt::LocalInterruptController::Address(LOCAL_APIC_ADDR),
        )
        .pc_at_compat();

        // Processor Local APIC and Processor Local x2APIC.
        // ACPI rev. 6.6 section 5.2.12.2 "Processor Local APIC Structure"
        // ACPI rev. 6.6 section 5.2.12.12 "Processor Local x2APIC Structure"
        //
        // From the compatibility note in section 5.2.12.12:
        //
        // On some legacy OSes, Logical processors with APIC ID values less
        // than 255 (whether in XAPIC or X2APIC mode) must use the Processor
        // Local APIC structure to convey their APIC information to OSPM [...]
        // Logical processors with APIC ID values 255 and greater must use the
        // Processor Local x2APIC structure
        //
        // Each processor's UID is its (x2)APIC ID and it must match the
        // corresponding processor device _UID in the DSDT.
        //
        // bhyve uses a vCPU's ID as its APIC ID.
        for &vcpu_id in self.config.vcpu_ids.iter() {
            if vcpu_id < XAPIC_BROADCAST_ID as u32 {
                let vcpu_id = vcpu_id as u8;
                table.add_structure(madt::ProcessorLocalApic::new(
                    vcpu_id,
                    vcpu_id,
                    madt::EnabledStatus::Enabled,
                ));
            } else {
                table.add_structure(madt::ProcessorLocalx2Apic::new(
                    vcpu_id,
                    vcpu_id,
                    madt::EnabledStatus::Enabled,
                ));
            }
        }

        // I/O APIC.
        // ACPI rev. 6.6 section 5.2.12.3 "I/O APIC Structure"
        table.add_structure(madt::IoApic::new(
            IO_APIC_ID,
            IO_APIC_ADDR,
            IO_APIC_GSI_BASE,
        ));

        // Interrupt Source Overrides.
        // ACPI rev. 6.6 section 5.2.12.5 "Interrupt Source Override Structure"
        table.add_structure(madt::InterruptSourceOverride::new(
            TIMER_IRQ, TIMER_GSI,
        ));

        // Set level-triggered and active high for all PCI link targets.
        PCI_LINK_IRQS.iter().for_each(|&i| {
            table.add_structure(
                madt::InterruptSourceOverride::new(i, i as u32)
                    .level_triggered()
                    .active_high(),
            );
        });

        // Local APIC NMI or Local x2APIC NMI.
        // ACPI rev. 6.6 section 5.2.12.7 "Local APIC NMI Structure"
        // ACPI rev. 6.6 section 5.2.12.13 "Local x2APIC NMI Structure"
        //
        // Both apply to all processors via their "all processors" UIDs. If
        // any processor has an x2APIC ID of 255 or greater, the global LINTx
        // for every processor must be described with a Local x2APIC NMI
        // structure. Otherwise, a Local APIC NMI structure is used.
        if has_x2apic {
            table.add_structure(madt::ProcessorLocalx2ApicNmi::new(
                X2APIC_BROADCAST_ID,
                LOCAL_APIC_INT_NUMBER,
            ));
        } else {
            table.add_structure(madt::ProcessorLocalApicNmi::new(
                XAPIC_BROADCAST_ID,
                LOCAL_APIC_INT_NUMBER,
            ));
        }

        table.to_aml_bytes(sink);
    }
}
