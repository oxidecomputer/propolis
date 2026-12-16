// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The KVM implementation of a machine's hypervisor.
//!
//! [`VmmHdl`](super::VmmHdl) and [`Vcpu`](crate::vcpu::Vcpu) were written
//! for bhyve, and their callers use bhyve's concepts: memory segments,
//! register names, run states, and exit kinds. A [`KvmMachine`] implements
//! the same operations on KVM. This module translates between bhyve's
//! concepts and KVM's.
//!
//! # Memory segments
//!
//! On bhyve, a caller allocates a memory segment and then maps it into the
//! guest. The segment's device memory offset is its position in the VM's
//! file descriptor, which is where a process maps it.
//!
//! On KVM, all guest memory is one file, and a byte's offset in the file is
//! its guest-physical address (see [`kvm_api::Vm`]). `create_memseg`
//! therefore records only the length of the segment. `map_memseg` maps the
//! range of the file at the segment's guest-physical address, and
//! `devmem_offset` returns that address. A segment can be mapped only whole
//! and only at one address.
//!
//! # Run states
//!
//! bhyve represents a vCPU that is waiting for INIT or SIPI with its `VRS_`
//! flags. KVM represents it with a multiprocessing state. `set_run_state`
//! and `get_run_state` convert between the two.
//!
//! # Suspension
//!
//! On bhyve, a suspension is state in the kernel. After `VM_SUSPEND`, every
//! vCPU exits with the suspension as the reason until the VM is
//! reinitialized. KVM has no equivalent, and [`KvmMachine`] implements it:
//!
//! - `suspend` records the kind of suspension, unless one is already
//!   recorded, and kicks every vCPU.
//! - While a suspension is recorded, `run` returns it as the exit and does
//!   not enter the guest.
//! - `reinit` clears the record.
//!
//! # Exits
//!
//! - `inst_len` is zero in every exit from this module. bhyve reports the
//!   length of an instruction that did port IO or MMIO. KVM finishes such
//!   an instruction itself when the vCPU next runs, and the caller does not
//!   need the length.
//! - `run` returns `Bogus` for a vCPU that was kicked. `Bogus` is bhyve's
//!   exit for having nothing to report. It is also one of the exits at
//!   which a vCPU's state is consistent, and that is the condition a caller
//!   waits for after it kicks a vCPU.
//! - A triple fault suspends the VM, as it does on bhyve.
//! - `run` returns `Unknown`, with KVM's reason code, for an exit reason
//!   that [`kvm_api`] does not handle.
//!
//! # What is not implemented
//!
//! KVM emulates the interrupt controllers and the PIT in the kernel. It does
//! not emulate the RTC or the ACPI PM timer, and the chipset provides those
//! two as userspace devices. Migration, dirty page tracking, and exits for
//! MSR accesses are not implemented. Each returns an error when requested.

use std::collections::BTreeMap;
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bhyve_api::{seg_desc, vm_reg_name, vm_run_state, vm_suspend_how};
use cpuid_utils::bits::Leaf1Ecx;
use cpuid_utils::{CpuidIdent, CpuidSet};
use kvm_api::bindings as kb;
use kvm_api::{request_error, ExitKind, Resume};

use crate::exits::*;
use crate::vmm::mem::Prot;

mod regs;

/// Vector of the general protection fault.
const IDT_GP: u8 = 0xd;

/// IA32_APIC_BASE bit 10, which selects x2APIC mode.
const APIC_BASE_X2APIC: u64 = 1 << 10;

struct Seg {
    len: usize,
    gpa: Option<u64>,
}

pub(crate) struct KvmMachine {
    vm: kvm_api::Vm,
    segs: Mutex<BTreeMap<i32, Seg>>,
    suspend: Mutex<Option<SuspendDetail>>,
    boot: Instant,
    /// The CPUID set that `set_cpuid` gave each vCPU. `run` returns an error
    /// for a vCPU that has none.
    cpuid: Mutex<BTreeMap<i32, CpuidSet>>,
}

impl KvmMachine {
    pub fn new() -> Result<Self> {
        Ok(Self {
            vm: kvm_api::Vm::new()?,
            segs: Default::default(),
            suspend: Mutex::new(None),
            boot: Instant::now(),
            cpuid: Default::default(),
        })
    }

    /// Returns the number of vCPU IDs the VM accepts. See
    /// [`kvm_api::Vm::max_vcpus`].
    pub fn max_vcpus(&self) -> u16 {
        self.vm.max_vcpus()
    }

    /// Returns each range of guest memory and its address in this process.
    pub fn regions(&self) -> Vec<kvm_api::Region> {
        self.vm.regions()
    }

    /// Returns the descriptor of the file that holds guest memory. A byte's
    /// offset in the file is its guest-physical address.
    pub fn mem_fd(&self) -> RawFd {
        self.vm.mem().as_raw_fd()
    }

    pub fn create_memseg(&self, segid: i32, len: usize) -> Result<()> {
        let mut segs = self.segs.lock().unwrap();
        if segs.contains_key(&segid) {
            return Err(Error::from(ErrorKind::AlreadyExists));
        }
        segs.insert(segid, Seg { len, gpa: None });
        Ok(())
    }

    /// Maps a whole segment at a guest-physical address. The mapping stays in
    /// place across `reinit`. Mapping a segment again at the same address
    /// succeeds and does nothing. Mapping it at a different address fails with
    /// `ResourceBusy`.
    pub fn map_memseg(
        &self,
        segid: i32,
        gpa: usize,
        len: usize,
        segoff: usize,
        prot: Prot,
    ) -> Result<()> {
        let mut segs = self.segs.lock().unwrap();
        let seg = segs
            .get_mut(&segid)
            .ok_or_else(|| Error::from(ErrorKind::NotFound))?;
        let gpa = gpa as u64;
        if let Some(mapped) = seg.gpa {
            return if mapped == gpa {
                Ok(())
            } else {
                Err(Error::from(ErrorKind::ResourceBusy))
            };
        }
        if segoff != 0 || len != seg.len {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "KVM memory segments are mapped whole",
            ));
        }
        self.vm.map_region(gpa, len, !prot.contains(Prot::WRITE))?;
        seg.gpa = Some(gpa);
        Ok(())
    }

    /// Returns the offset of a mapped segment in the memory file, which is its
    /// guest-physical address.
    pub fn devmem_offset(&self, segid: i32) -> Result<usize> {
        self.segs
            .lock()
            .unwrap()
            .get(&segid)
            .and_then(|seg| seg.gpa)
            .map(|gpa| gpa as usize)
            .ok_or_else(|| Error::from(ErrorKind::NotFound))
    }

    /// Returns the interrupt line for an ISA interrupt that the caller names
    /// by its PIC pin and its IOAPIC pin. The line is the PIC pin number.
    ///
    /// [`kvm_api::Vm`] routes each line to the PIC and to the IOAPIC pin of
    /// the same number. IRQ 0 and IRQ 2 are exceptions, and no device in this
    /// process raises either: they are the PIT, which KVM emulates, and the
    /// PIC's cascade input.
    ///
    /// A caller that names an IOAPIC pin different from the PIC pin asks for
    /// a route that does not exist, and this returns `InvalidInput`. An
    /// interrupt with no IOAPIC pin is delivered to the IOAPIC as well as to
    /// the PIC.
    pub fn isa_gsi(pic_irq: u8, ioapic_irq: Option<u8>) -> Result<u8> {
        match ioapic_irq {
            Some(ioapic_irq) if ioapic_irq != pic_irq => Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "ISA interrupt has PIC pin {pic_irq} and IOAPIC pin \
                     {ioapic_irq}, and KVM routes one line to the same pin \
                     of both"
                ),
            )),
            _ => Ok(pic_irq),
        }
    }

    pub fn irq_line(&self, gsi: u8, level: bool) -> Result<()> {
        self.vm.set_irq_line(u32::from(gsi), level)
    }
    pub fn irq_pulse(&self, gsi: u8) -> Result<()> {
        self.irq_line(gsi, true)?;
        self.irq_line(gsi, false)
    }
    pub fn lapic_msi(&self, addr: u64, msg: u64) -> Result<()> {
        self.vm.signal_msi(addr, msg as u32)
    }

    fn set_suspend(&self, kind: Suspend) {
        let mut suspend = self.suspend.lock().unwrap();
        if suspend.is_none() {
            *suspend = Some(SuspendDetail { kind, when: self.boot.elapsed() });
        }
        drop(suspend);
        self.vm.kick_all();
    }

    /// Suspends the VM. This kicks every vCPU, and `run` then returns a
    /// suspended exit on every vCPU until the next `reinit`. If the VM is
    /// already suspended, the earlier suspension stays in effect and is the one
    /// that `run` reports.
    pub fn suspend(
        &self,
        how: vm_suspend_how,
        source: Option<i32>,
    ) -> Result<()> {
        let kind = match how {
            vm_suspend_how::VM_SUSPEND_RESET => Suspend::Reset,
            vm_suspend_how::VM_SUSPEND_POWEROFF
            | vm_suspend_how::VM_SUSPEND_HALT => Suspend::Halt,
            vm_suspend_how::VM_SUSPEND_TRIPLEFAULT => {
                Suspend::TripleFault(source.unwrap_or(-1))
            }
            vm_suspend_how::VM_SUSPEND_NONE => {
                return Err(Error::from(ErrorKind::InvalidInput))
            }
        };
        self.set_suspend(kind);
        Ok(())
    }

    pub fn reinit(&self) -> Result<()> {
        self.vm.reset_chips()?;
        self.vm.restart_tsc()?;
        *self.suspend.lock().unwrap() = None;
        Ok(())
    }

    pub fn kick_all(&self) {
        self.vm.kick_all();
    }

    fn vcpu(&self, id: i32) -> Result<Arc<kvm_api::Vcpu>> {
        self.vm.vcpu(
            u32::try_from(id)
                .map_err(|_| Error::from(ErrorKind::InvalidInput))?,
        )
    }

    /// Creates the vCPU if it does not exist yet.
    pub fn activate(&self, id: i32) -> Result<()> {
        self.vcpu(id).map(|_| ())
    }

    /// Sets the CPUID that a vCPU presents to the guest.
    ///
    /// An empty set is an error. On bhyve, an empty set selects the
    /// hypervisor's default CPUID. KVM has no default that is suitable for a VM
    /// with more than one vCPU.
    pub fn set_cpuid(&self, id: i32, values: CpuidSet) -> Result<()> {
        if values.is_empty() {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "KVM has no default CPUID for a vCPU",
            ));
        }
        let entries: Vec<_> = values
            .iter()
            .map(|(ident, val)| kb::kvm_cpuid_entry2 {
                function: ident.leaf,
                index: ident.subleaf.unwrap_or(0),
                flags: match ident.subleaf {
                    Some(_) => kb::KVM_CPUID_FLAG_SIGNIFCANT_INDEX,
                    None => 0,
                },
                eax: val.eax,
                ebx: val.ebx,
                ecx: val.ecx,
                edx: val.edx,
                ..Default::default()
            })
            .collect();
        let cpuid = kb::CpuId::from_entries(&entries).map_err(|_| {
            Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "a CPUID of {} entries exceeds the {} that KVM \
                     accepts",
                    entries.len(),
                    kb::KVM_MAX_CPUID_ENTRIES,
                ),
            )
        })?;
        self.vcpu(id)?
            .hold()
            .set_cpuid2(&cpuid)
            .map_err(request_error("set_cpuid2"))?;
        self.cpuid.lock().unwrap().insert(id, values);
        Ok(())
    }

    /// Returns the CPUID set that `set_cpuid` gave a vCPU, if any.
    pub fn get_cpuid(&self, id: i32) -> Option<CpuidSet> {
        self.cpuid.lock().unwrap().get(&id).cloned()
    }

    pub fn set_reg(&self, id: i32, reg: vm_reg_name, val: u64) -> Result<()> {
        regs::set(&self.vcpu(id)?.hold(), reg, val)
    }
    pub fn get_reg(&self, id: i32, reg: vm_reg_name) -> Result<u64> {
        regs::get(&self.vcpu(id)?.hold(), reg)
    }
    pub fn set_segreg(
        &self,
        id: i32,
        reg: vm_reg_name,
        seg: &seg_desc,
    ) -> Result<()> {
        regs::set_seg(&self.vcpu(id)?.hold(), reg, seg)
    }
    pub fn get_segreg(&self, id: i32, reg: vm_reg_name) -> Result<seg_desc> {
        regs::get_seg(&self.vcpu(id)?.hold(), reg)
    }

    /// Restores a vCPU to its state at creation. If the vCPU's CPUID offers
    /// x2APIC, this then puts the vCPU's local APIC in x2APIC mode.
    pub fn reset(&self, id: i32) -> Result<()> {
        let vcpu = self.vcpu(id)?;
        vcpu.reset()?;

        // KVM creates a vCPU with its local APIC in xAPIC mode. In xAPIC mode
        // the guest reads and writes the APIC through a page of memory. Each
        // access is a fault. KVM decodes and emulates the instruction that
        // faulted. In x2APIC mode the guest uses MSRs, and KVM handles an MSR
        // access without decoding an instruction.
        //
        // The mode is set here because illumos does not set it. illumos
        // changes to x2APIC only when it has interrupt remapping. Interrupt
        // remapping needs an IOMMU, and propolis does not emulate one.
        // illumos does stay in x2APIC mode when its APIC starts in that mode.
        let offers_x2apic =
            self.cpuid.lock().unwrap().get(&id).is_some_and(|cpuid| {
                cpuid
                    .get(CpuidIdent::leaf(1))
                    .is_some_and(|leaf| leaf.ecx & Leaf1Ecx::X2APIC.bits() != 0)
            });
        if !offers_x2apic {
            return Ok(());
        }
        let fd = vcpu.hold();
        let mut sregs = fd.get_sregs().map_err(request_error("get_sregs"))?;
        sregs.apic_base |= APIC_BASE_X2APIC;
        fd.set_sregs(&sregs).map_err(request_error("set_sregs"))
    }

    pub fn set_run_state(&self, id: i32, state: u32) -> Result<()> {
        let mp_state = if state & bhyve_api::VRS_RUN != 0 {
            kb::KVM_MP_STATE_RUNNABLE
        } else if state & bhyve_api::VRS_INIT != 0 {
            kb::KVM_MP_STATE_INIT_RECEIVED
        } else {
            kb::KVM_MP_STATE_UNINITIALIZED
        };
        self.vcpu(id)?
            .hold()
            .set_mp_state(kb::kvm_mp_state { mp_state })
            .map_err(request_error("set_mp_state"))
    }

    pub fn get_run_state(&self, id: i32) -> Result<vm_run_state> {
        let mp = self
            .vcpu(id)?
            .hold()
            .get_mp_state()
            .map_err(request_error("get_mp_state"))?
            .mp_state;
        let state = match mp {
            kb::KVM_MP_STATE_UNINITIALIZED => bhyve_api::VRS_HALT,
            kb::KVM_MP_STATE_INIT_RECEIVED => bhyve_api::VRS_INIT,
            kb::KVM_MP_STATE_SIPI_RECEIVED => {
                bhyve_api::VRS_INIT | bhyve_api::VRS_PEND_SIPI
            }
            _ => bhyve_api::VRS_INIT | bhyve_api::VRS_RUN,
        };
        Ok(vm_run_state { vcpuid: id, state, ..Default::default() })
    }

    pub fn barrier(&self, id: i32) -> Result<()> {
        self.vcpu(id)?.kick();
        Ok(())
    }

    pub fn inject_nmi(&self, id: i32) -> Result<()> {
        self.vcpu(id)?.hold().nmi().map_err(request_error("nmi"))
    }

    pub fn inject_gp(&self, id: i32) -> Result<()> {
        let vcpu = self.vcpu(id)?;
        let fd = vcpu.hold();
        let mut events =
            fd.get_vcpu_events().map_err(request_error("get_vcpu_events"))?;
        events.exception.injected = 1;
        events.exception.nr = IDT_GP;
        events.exception.has_error_code = 1;
        events.exception.error_code = 0;
        fd.set_vcpu_events(&events).map_err(request_error("set_vcpu_events"))
    }

    /// Runs a vCPU until it has an exit that the caller must handle.
    pub fn run(
        &self,
        id: i32,
        entry: &VmEntry,
        exit_when_consistent: bool,
    ) -> Result<VmExit> {
        let vcpu = self.vcpu(id)?;
        // KVM will run a vCPU that has no CPUID set, and the guest then sees a
        // processor with no features. Return an error instead. This is
        // consistent with set_cpuid, which refuses an empty set.
        if !self.cpuid.lock().unwrap().contains_key(&id) {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!("vCPU {id} was given no CPUID, and KVM has no default"),
            ));
        }
        let mut resume = match entry {
            VmEntry::InoutFulfill(InoutRes::In(_, val)) => Resume::IoIn(*val),
            VmEntry::MmioFulfill(MmioRes::Read(read)) => {
                Resume::MmioRead(read.data)
            }
            _ => Resume::Continue,
        };

        loop {
            let suspended = *self.suspend.lock().unwrap();
            if let Some(detail) = suspended {
                // The VM is suspended. Run with `immediate` set, which lets KVM
                // finish the instruction that caused the last exit without
                // entering the guest.
                let exit = vcpu.run(resume, true)?;
                let kind = VmExitKind::Suspended(detail);
                return Ok(VmExit { rip: exit.rip, inst_len: 0, kind });
            }

            let exit = vcpu.run(resume, exit_when_consistent)?;
            resume = Resume::Continue;
            let kind = match exit.kind {
                ExitKind::IoIn { port, bytes } => {
                    VmExitKind::Inout(InoutReq::In(IoPort { port, bytes }))
                }
                ExitKind::IoOut { port, bytes, value } => VmExitKind::Inout(
                    InoutReq::Out(IoPort { port, bytes }, value),
                ),
                ExitKind::MmioRead { addr, bytes } => {
                    VmExitKind::Mmio(MmioReq::Read(MmioReadReq { addr, bytes }))
                }
                ExitKind::MmioWrite { addr, bytes, value } => {
                    VmExitKind::Mmio(MmioReq::Write(MmioWriteReq {
                        addr,
                        bytes,
                        data: value,
                    }))
                }
                ExitKind::Shutdown => {
                    self.set_suspend(Suspend::TripleFault(id));
                    continue;
                }
                ExitKind::Interrupted => VmExitKind::Bogus,
                ExitKind::Unhandled { reason } => {
                    VmExitKind::Unknown(reason as i32)
                }
            };
            return Ok(VmExit { rip: exit.rip, inst_len: 0, kind });
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn isa_gsi_requires_matching_pins() {
        assert_eq!(KvmMachine::isa_gsi(4, Some(4)).unwrap(), 4);
        assert_eq!(KvmMachine::isa_gsi(4, None).unwrap(), 4);
        let err = KvmMachine::isa_gsi(4, Some(5)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
    }
}
