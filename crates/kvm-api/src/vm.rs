// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A KVM virtual machine: its memory, its interrupt controllers and timer,
//! and its vCPUs.
//!
//! # Guest memory
//!
//! A [`Vm`] keeps all guest memory in one memfd. The byte at guest-physical
//! address A is at offset A in the file. The file is sparse, and the parts
//! of the address space that have no memory take no space in it.
//! [`Vm::map_region`] maps a range of the file into this process and
//! registers the mapping with KVM as a memory slot.
//!
//! [`Vm::mem`] returns the file. Callers access guest memory by mapping the
//! file themselves or by reading and writing it at an offset. [`Vm::new`]
//! seals the file against shrinking. Without the seal, a caller could
//! truncate the file, and a vCPU that then accessed a truncated page would
//! get a SIGBUS that kills the process.
//!
//! KVM keeps the host address of each mapping for as long as the VM exists
//! in the kernel. The VM exists until the VM's file descriptor and the file
//! descriptor of every vCPU are closed. The mappings must stay in place
//! until then. [`Mappings`] describes how this crate arranges that.
//!
//! # Interrupts
//!
//! KVM emulates the PIC, the IOAPIC, the local APICs, and the PIT in the
//! kernel. [`set_gsi_routing`] connects each ISA IRQ to both the PIC and the
//! IOAPIC, as on a PC. KVM does not emulate the RTC or the ACPI PM timer.
//! The caller must provide those devices.
//!
//! # Reset
//!
//! KVM has no ioctl that resets a VM. [`Vm::new`] saves the state of the
//! interrupt controllers and the PIT immediately after it creates them, and
//! [`Vm::reset_chips`] writes that state back. Each [`Vcpu`] saves and
//! restores its registers in the same way.
//!
//! # The guest TSC
//!
//! After a reset, the guest's TSC must count from zero again and must read
//! the same on every vCPU. KVM keeps a separate TSC offset for each vCPU and
//! has no ioctl that sets all of them at once. It does have a rule that
//! makes this possible: when the host writes the same TSC value to several
//! vCPUs within one second, KVM treats the writes as a single write and
//! gives those vCPUs the same offset. [`Vm::restart_tsc`] writes the TSC of
//! each vCPU in turn and checks that all of the writes finished within one
//! second.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kvm_bindings as kb;
use kvm_ioctls::{Kvm, VmFd};

use crate::request_error;
use crate::vcpu::Vcpu;

/// The guest-physical addresses that KVM is told to use for the identity map
/// page and the TSS pages it needs on Intel CPUs. They are below the boot ROM
/// and above the IOAPIC and HPET.
const IDENTITY_MAP_ADDR: u64 = 0xfeff_c000;
const TSS_ADDR: usize = 0xfeff_d000;

/// The number of interrupt pins on the IOAPIC that KVM emulates.
pub const IOAPIC_PINS: u32 = 24;

/// The number of local APIC IDs a vCPU can have while KVM's local APICs use
/// 8-bit IDs. An 8-bit ID has 256 values, and 255 is the broadcast address.
const XAPIC_IDS: usize = 255;

/// IA32_TIME_STAMP_COUNTER.
pub(crate) const MSR_TSC: u32 = 0x10;

/// If the host writes the same TSC value to several vCPUs within this interval,
/// KVM gives them the same TSC offset.
const TSC_SYNC_WINDOW: Duration = Duration::from_secs(1);

/// The number of times that `restart_tsc` tries to write every vCPU's TSC
/// within [`TSC_SYNC_WINDOW`] before it returns an error.
const TSC_RESTART_TRIES: u32 = 3;

/// A range of guest-physical memory and where it is mapped in this process.
#[derive(Clone, Copy, Debug)]
pub struct Region {
    /// The guest-physical address at which the range starts.
    pub gpa: u64,
    pub len: usize,
    /// The address in this process of the first byte of the range.
    pub host_addr: usize,
    /// True if the guest cannot write to the range. This process can write to
    /// it in either case.
    pub readonly: bool,
}

/// The mappings of guest memory in this process.
///
/// KVM's memory slots refer to these host addresses for as long as the VM
/// exists in the kernel. The VM exists until the VM's descriptor and the
/// descriptor of every vCPU are closed.
///
/// A [`Vm`] and a [`Vcpu`] each hold an `Arc<Mappings>` in a field that is
/// declared after the field that owns their descriptor. Fields are dropped in
/// declaration order. Whichever of them is dropped last therefore closes its
/// descriptor, which removes the VM from the kernel, before it drops the last
/// reference to the mappings.
#[derive(Default)]
pub(crate) struct Mappings(pub(crate) Mutex<Vec<Region>>);

impl Drop for Mappings {
    fn drop(&mut self) {
        for region in self.0.get_mut().unwrap().iter() {
            // Safety: each region records a mapping made by map_region. By the
            // ordering described on the type, the VM no longer exists in the
            // kernel, and nothing else uses the mapping.
            unsafe {
                libc::munmap(region.host_addr as *mut libc::c_void, region.len);
            }
        }
    }
}

/// The state of the in-kernel interrupt controllers and the PIT as KVM created
/// them.
struct ChipReset {
    chips: [kb::kvm_irqchip; 3],
    pit: kb::kvm_pit_state2,
}

/// A virtual machine. See the module documentation.
pub struct Vm {
    fd: VmFd,
    mem: File,
    /// This field must be declared after `fd`. See [`Mappings`].
    mappings: Arc<Mappings>,
    vcpus: Mutex<BTreeMap<u32, Arc<Vcpu>>>,
    chip_reset: ChipReset,
    /// The size in bytes of the `kvm_run` mapping that each vCPU shares with
    /// the kernel.
    run_len: usize,
    /// KVM's MSR index list: the MSRs that KVM reports as part of a vCPU's
    /// state.
    msr_indices: Vec<u32>,
    /// The number of vCPU IDs this VM accepts. See [`Vm::max_vcpus`].
    max_vcpus: u16,
}

impl Vm {
    /// Creates a VM with in-kernel PIC, IOAPIC, local APICs and PIT, and no
    /// memory or vCPUs.
    pub fn new() -> Result<Self> {
        let kvm = Kvm::new().map_err(request_error("open /dev/kvm"))?;
        let run_len = kvm
            .get_vcpu_mmap_size()
            .map_err(request_error("get_vcpu_mmap_size"))?;
        let msr_indices = kvm
            .get_msr_index_list()
            .map_err(request_error("get_msr_index_list"))?
            .as_slice()
            .to_vec();
        let max_vcpus = kvm.get_max_vcpus().min(XAPIC_IDS) as u16;
        let fd = kvm.create_vm().map_err(request_error("create_vm"))?;
        fd.set_identity_map_address(IDENTITY_MAP_ADDR)
            .map_err(request_error("set_identity_map_address"))?;
        fd.set_tss_address(TSS_ADDR)
            .map_err(request_error("set_tss_address"))?;
        fd.create_irq_chip().map_err(request_error("create_irq_chip"))?;
        fd.create_pit2(kb::kvm_pit_config {
            flags: kb::KVM_PIT_SPEAKER_DUMMY,
            ..Default::default()
        })
        .map_err(request_error("create_pit2"))?;
        set_gsi_routing(&fd)?;

        let mut chips = [kb::kvm_irqchip::default(); 3];
        for (chip_id, chip) in [
            kb::KVM_IRQCHIP_PIC_MASTER,
            kb::KVM_IRQCHIP_PIC_SLAVE,
            kb::KVM_IRQCHIP_IOAPIC,
        ]
        .into_iter()
        .zip(chips.iter_mut())
        {
            chip.chip_id = chip_id;
            fd.get_irqchip(chip).map_err(request_error("get_irqchip"))?;
        }
        let chip_reset = ChipReset {
            chips,
            pit: fd.get_pit2().map_err(request_error("get_pit2"))?,
        };

        // Safety: the name is a valid C string.
        let mem = unsafe {
            let raw = libc::memfd_create(
                c"kvm-guest".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            );
            if raw < 0 {
                return Err(Error::last_os_error());
            }
            File::from_raw_fd(raw)
        };
        // Seal the file against shrinking. Vm::mem gives the file to callers,
        // and truncating it while a vCPU runs would kill the process with
        // SIGBUS.
        // Safety: adds a seal to a descriptor that this function owns.
        let sealed = unsafe {
            libc::fcntl(mem.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK)
        };
        if sealed < 0 {
            return Err(Error::last_os_error());
        }

        Ok(Self {
            fd,
            mem,
            mappings: Default::default(),
            vcpus: Default::default(),
            chip_reset,
            run_len,
            msr_indices,
            max_vcpus,
        })
    }

    /// Returns the number of vCPU IDs this VM accepts. Valid vCPU IDs are
    /// `0..max_vcpus()`.
    ///
    /// The value is the smaller of two limits. The first is KVM's limit on the
    /// vCPUs of one VM. The second is 255. KVM uses a vCPU's ID as its local
    /// APIC ID, and this crate does not ask KVM for 32-bit APIC IDs. Of the
    /// 256 values of an 8-bit ID, 255 is the broadcast address.
    pub fn max_vcpus(&self) -> u16 {
        self.max_vcpus
    }

    /// Returns the file that holds guest memory. The byte at guest-physical
    /// address A is at offset A. The file is sealed against shrinking.
    pub fn mem(&self) -> &File {
        &self.mem
    }

    /// Maps a range of the memory file as guest-physical memory. The file grows
    /// if the range ends past its current size.
    ///
    /// # Errors
    ///
    /// - The error from mmap, or from KVM if it refuses the memory slot.
    pub fn map_region(
        &self,
        gpa: u64,
        len: usize,
        readonly: bool,
    ) -> Result<Region> {
        let mut regions = self.mappings.0.lock().unwrap();
        let end = gpa
            .checked_add(len as u64)
            .ok_or_else(|| Error::from(ErrorKind::InvalidInput))?;
        if regions.iter().any(|r| gpa < r.gpa + r.len as u64 && r.gpa < end) {
            return Err(Error::from(ErrorKind::AlreadyExists));
        }
        if self.mem.metadata()?.len() < end {
            self.mem.set_len(end)?;
        }

        // Safety: a new mapping at an address the kernel chooses overlaps
        // nothing this process has mapped.
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                self.mem.as_raw_fd(),
                gpa as libc::off_t,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }

        let slot = kb::kvm_userspace_memory_region {
            slot: regions.len() as u32,
            flags: if readonly { kb::KVM_MEM_READONLY } else { 0 },
            guest_phys_addr: gpa,
            memory_size: len as u64,
            userspace_addr: addr as u64,
        };
        // Safety: the mapping is recorded below in Mappings, which keeps it
        // mapped until the VM no longer exists in the kernel.
        if let Err(e) = unsafe { self.fd.set_user_memory_region(slot) } {
            // Safety: addr and len are the mapping made above.
            unsafe {
                libc::munmap(addr, len);
            }
            return Err(request_error("set_user_memory_region")(e));
        }

        let region = Region { gpa, len, host_addr: addr as usize, readonly };
        regions.push(region);
        Ok(region)
    }

    /// Returns every range mapped so far.
    pub fn regions(&self) -> Vec<Region> {
        self.mappings.0.lock().unwrap().clone()
    }

    /// Returns the vCPU with the given ID. The first call for an ID creates the
    /// vCPU.
    pub fn vcpu(&self, id: u32) -> Result<Arc<Vcpu>> {
        let mut vcpus = self.vcpus.lock().unwrap();
        if let Some(vcpu) = vcpus.get(&id) {
            return Ok(vcpu.clone());
        }
        let fd = self
            .fd
            .create_vcpu(u64::from(id))
            .map_err(request_error("create_vcpu"))?;
        let vcpu = Arc::new(Vcpu::new(
            id,
            fd,
            self.run_len,
            self.mappings.clone(),
            &self.msr_indices,
        )?);
        vcpus.insert(id, vcpu.clone());
        Ok(vcpu)
    }

    /// Calls [`Vcpu::kick`] on every vCPU.
    pub fn kick_all(&self) {
        for vcpu in self.vcpus.lock().unwrap().values() {
            vcpu.kick();
        }
    }

    /// Sets the level of an interrupt line into the PIC and IOAPIC.
    ///
    /// `gsi` is an ISA IRQ number. KVM delivers it to the PIC input of that
    /// number and to the IOAPIC pin of that number, except for IRQ 0, the
    /// timer, which goes to IOAPIC pin 2.
    pub fn set_irq_line(&self, gsi: u32, level: bool) -> Result<()> {
        if gsi >= IOAPIC_PINS {
            return Err(Error::from(ErrorKind::InvalidInput));
        }
        self.fd.set_irq_line(gsi, level).map_err(request_error("set_irq_line"))
    }

    /// Delivers an MSI. `addr` and `data` are the address and value that a
    /// device would write to signal it.
    pub fn signal_msi(&self, addr: u64, data: u32) -> Result<()> {
        let msi = kb::kvm_msi {
            address_lo: addr as u32,
            address_hi: (addr >> 32) as u32,
            data,
            ..Default::default()
        };
        self.fd.signal_msi(msi).map(|_| ()).map_err(request_error("signal_msi"))
    }

    /// Restores the interrupt controllers and the PIT to the state that KVM
    /// created them in.
    pub fn reset_chips(&self) -> Result<()> {
        for chip in &self.chip_reset.chips {
            self.fd.set_irqchip(chip).map_err(request_error("set_irqchip"))?;
        }
        self.fd
            .set_pit2(&self.chip_reset.pit)
            .map_err(request_error("set_pit2"))
    }

    /// Restarts the guest TSC from zero on every vCPU and keeps the vCPUs
    /// synchronized with each other.
    ///
    /// If this is called within one second of a previous call, KVM treats the
    /// two as one write, and the TSC keeps counting from the earlier call.
    pub fn restart_tsc(&self) -> Result<()> {
        // The value written is 1 and not 0. KVM treats a host write of 0 as a
        // request to keep the current offset.
        let tsc =
            kb::kvm_msr_entry { index: MSR_TSC, data: 1, ..Default::default() };
        let msrs = kb::Msrs::from_entries(&[tsc])
            .expect("one MSR is within the limit of a kvm_msrs");

        let vcpus = self.vcpus.lock().unwrap();
        let mut elapsed = Duration::ZERO;
        for _ in 0..TSC_RESTART_TRIES {
            let start = Instant::now();
            for (id, vcpu) in vcpus.iter() {
                if vcpu
                    .hold()
                    .set_msrs(&msrs)
                    .map_err(request_error("set_msrs"))?
                    != 1
                {
                    return Err(Error::other(format!(
                        "KVM did not set the TSC of vCPU {id}"
                    )));
                }
            }
            elapsed = start.elapsed();
            if elapsed < TSC_SYNC_WINDOW {
                return Ok(());
            }
            // This pass took longer than the window. KVM may have given the
            // vCPUs that were written late a different offset from those
            // written early. Try again: a pass that finishes within the window
            // gives every vCPU the same offset.
        }
        Err(Error::other(format!(
            "setting the vCPU TSCs took {elapsed:?} on each of \
             {TSC_RESTART_TRIES} tries, too long for KVM to keep them \
             synchronized"
        )))
    }
}

/// Routes each ISA IRQ to the PIC input and the IOAPIC pin of the same number,
/// with two exceptions.
///
/// IRQ 0, the PIT, goes to IOAPIC pin 2. PC hardware is wired this way, and the
/// MADT describes it with an interrupt source override. IRQ 2 is the PIC's
/// cascade input and has no route.
fn set_gsi_routing(vm: &VmFd) -> Result<()> {
    let mut entries = Vec::new();
    let mut push = |gsi: u32, irqchip: u32, pin: u32| {
        let mut ent = kb::kvm_irq_routing_entry {
            gsi,
            type_: kb::KVM_IRQ_ROUTING_IRQCHIP,
            ..Default::default()
        };
        ent.u.irqchip = kb::kvm_irq_routing_irqchip { irqchip, pin };
        entries.push(ent);
    };
    for gsi in (0..16u32).filter(|gsi| *gsi != 2) {
        let chip = if gsi < 8 {
            kb::KVM_IRQCHIP_PIC_MASTER
        } else {
            kb::KVM_IRQCHIP_PIC_SLAVE
        };
        push(gsi, chip, gsi % 8);
    }
    for gsi in 0..IOAPIC_PINS {
        match gsi {
            0 => push(0, kb::KVM_IRQCHIP_IOAPIC, 2),
            2 => {}
            n => push(n, kb::KVM_IRQCHIP_IOAPIC, n),
        }
    }

    let routing = kb::KvmIrqRouting::from_entries(&entries).expect(
        "one route for each ISA IRQ and IOAPIC pin is within the limit",
    );
    vm.set_gsi_routing(&routing).map_err(request_error("set_gsi_routing"))
}
