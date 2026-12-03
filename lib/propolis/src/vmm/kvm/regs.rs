// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Access to individual registers of a KVM vCPU by their bhyve names.
//!
//! bhyve reads and writes one named register at a time. KVM reads and writes
//! registers in groups: the general registers in one structure, the segment
//! and control registers in another, and so on. The functions in this module
//! read a register by fetching its group and returning one field. They write
//! a register by fetching the group, changing one field, and writing the
//! group back.
//!
//! Each function takes a [`VcpuGuard`]. The guard keeps the vCPU out of
//! guest context, so the group cannot change between the fetch and the
//! write.

use std::io::{Error, ErrorKind, Result};

use bhyve_api::seg_desc;
use bhyve_api::vm_reg_name::{self as Reg, *};
use kvm_api::bindings as kb;
use kvm_api::{request_error, VcpuGuard};

/// Returns the error for an access to a PDPTE register. The register groups
/// that this module reads and writes do not include the PDPTEs.
fn no_pdptes() -> Error {
    Error::new(
        ErrorKind::Unsupported,
        "access to the PDPTEs is not implemented on KVM",
    )
}

/// Returns a reference to the named register within the general register group,
/// or `None` if the register belongs to another group. The three functions that
/// follow do the same for the other groups.
fn gpr(regs: &mut kb::kvm_regs, reg: Reg) -> Option<&mut u64> {
    Some(match reg {
        VM_REG_GUEST_RAX => &mut regs.rax,
        VM_REG_GUEST_RBX => &mut regs.rbx,
        VM_REG_GUEST_RCX => &mut regs.rcx,
        VM_REG_GUEST_RDX => &mut regs.rdx,
        VM_REG_GUEST_RSI => &mut regs.rsi,
        VM_REG_GUEST_RDI => &mut regs.rdi,
        VM_REG_GUEST_RBP => &mut regs.rbp,
        VM_REG_GUEST_R8 => &mut regs.r8,
        VM_REG_GUEST_R9 => &mut regs.r9,
        VM_REG_GUEST_R10 => &mut regs.r10,
        VM_REG_GUEST_R11 => &mut regs.r11,
        VM_REG_GUEST_R12 => &mut regs.r12,
        VM_REG_GUEST_R13 => &mut regs.r13,
        VM_REG_GUEST_R14 => &mut regs.r14,
        VM_REG_GUEST_R15 => &mut regs.r15,
        VM_REG_GUEST_RSP => &mut regs.rsp,
        VM_REG_GUEST_RIP => &mut regs.rip,
        VM_REG_GUEST_RFLAGS => &mut regs.rflags,
        _ => return None,
    })
}

fn sreg(sregs: &mut kb::kvm_sregs, reg: Reg) -> Option<&mut u64> {
    Some(match reg {
        VM_REG_GUEST_CR0 => &mut sregs.cr0,
        VM_REG_GUEST_CR2 => &mut sregs.cr2,
        VM_REG_GUEST_CR3 => &mut sregs.cr3,
        VM_REG_GUEST_CR4 => &mut sregs.cr4,
        VM_REG_GUEST_EFER => &mut sregs.efer,
        _ => return None,
    })
}

fn segment(
    sregs: &mut kb::kvm_sregs,
    reg: Reg,
) -> Option<&mut kb::kvm_segment> {
    Some(match reg {
        VM_REG_GUEST_ES => &mut sregs.es,
        VM_REG_GUEST_CS => &mut sregs.cs,
        VM_REG_GUEST_SS => &mut sregs.ss,
        VM_REG_GUEST_DS => &mut sregs.ds,
        VM_REG_GUEST_FS => &mut sregs.fs,
        VM_REG_GUEST_GS => &mut sregs.gs,
        VM_REG_GUEST_LDTR => &mut sregs.ldt,
        VM_REG_GUEST_TR => &mut sregs.tr,
        _ => return None,
    })
}

fn debug_reg(dbg: &mut kb::kvm_debugregs, reg: Reg) -> Option<&mut u64> {
    Some(match reg {
        VM_REG_GUEST_DR0 => &mut dbg.db[0],
        VM_REG_GUEST_DR1 => &mut dbg.db[1],
        VM_REG_GUEST_DR2 => &mut dbg.db[2],
        VM_REG_GUEST_DR3 => &mut dbg.db[3],
        VM_REG_GUEST_DR6 => &mut dbg.dr6,
        VM_REG_GUEST_DR7 => &mut dbg.dr7,
        _ => return None,
    })
}

/// Reads a register. For a segment register, this returns the selector.
pub(super) fn get(fd: &VcpuGuard<'_>, reg: Reg) -> Result<u64> {
    let mut regs = fd.get_regs().map_err(request_error("get_regs"))?;
    if let Some(val) = gpr(&mut regs, reg) {
        return Ok(*val);
    }
    let mut sregs = fd.get_sregs().map_err(request_error("get_sregs"))?;
    if let Some(val) = sreg(&mut sregs, reg) {
        return Ok(*val);
    }
    if let Some(seg) = segment(&mut sregs, reg) {
        return Ok(u64::from(seg.selector));
    }
    let mut dbg =
        fd.get_debug_regs().map_err(request_error("get_debug_regs"))?;
    if let Some(val) = debug_reg(&mut dbg, reg) {
        return Ok(*val);
    }
    match reg {
        VM_REG_GUEST_XCR0 => {
            Ok(fd.get_xcrs().map_err(request_error("get_xcrs"))?.xcrs[0].value)
        }
        VM_REG_GUEST_INTR_SHADOW => {
            let events = fd
                .get_vcpu_events()
                .map_err(request_error("get_vcpu_events"))?;
            Ok(u64::from(events.interrupt.shadow != 0))
        }
        VM_REG_GUEST_PDPTE0 | VM_REG_GUEST_PDPTE1 | VM_REG_GUEST_PDPTE2
        | VM_REG_GUEST_PDPTE3 => Err(no_pdptes()),
        _ => Err(Error::from(ErrorKind::InvalidInput)),
    }
}

/// Writes a register. For a segment register, this writes only the selector.
/// [`set_seg`] writes the rest of the descriptor.
pub(super) fn set(fd: &VcpuGuard<'_>, reg: Reg, val: u64) -> Result<()> {
    let mut regs = fd.get_regs().map_err(request_error("get_regs"))?;
    if let Some(dst) = gpr(&mut regs, reg) {
        *dst = val;
        return fd.set_regs(&regs).map_err(request_error("set_regs"));
    }
    let mut sregs = fd.get_sregs().map_err(request_error("get_sregs"))?;
    if let Some(dst) = sreg(&mut sregs, reg) {
        *dst = val;
        return fd.set_sregs(&sregs).map_err(request_error("set_sregs"));
    }
    if let Some(seg) = segment(&mut sregs, reg) {
        seg.selector = val as u16;
        return fd.set_sregs(&sregs).map_err(request_error("set_sregs"));
    }
    let mut dbg =
        fd.get_debug_regs().map_err(request_error("get_debug_regs"))?;
    if let Some(dst) = debug_reg(&mut dbg, reg) {
        *dst = val;
        return fd
            .set_debug_regs(&dbg)
            .map_err(request_error("set_debug_regs"));
    }
    match reg {
        VM_REG_GUEST_XCR0 => {
            let mut xcrs = fd.get_xcrs().map_err(request_error("get_xcrs"))?;
            xcrs.nr_xcrs = 1;
            xcrs.xcrs[0].xcr = 0;
            xcrs.xcrs[0].value = val;
            fd.set_xcrs(&xcrs).map_err(request_error("set_xcrs"))
        }
        VM_REG_GUEST_INTR_SHADOW => {
            let mut events = fd
                .get_vcpu_events()
                .map_err(request_error("get_vcpu_events"))?;
            events.interrupt.shadow = u8::from(val != 0);
            events.flags |= kb::KVM_VCPUEVENT_VALID_SHADOW;
            fd.set_vcpu_events(&events)
                .map_err(request_error("set_vcpu_events"))
        }
        VM_REG_GUEST_PDPTE0 | VM_REG_GUEST_PDPTE1 | VM_REG_GUEST_PDPTE2
        | VM_REG_GUEST_PDPTE3 => Err(no_pdptes()),
        _ => Err(Error::from(ErrorKind::InvalidInput)),
    }
}

// Bit positions of the segment attributes in the access field of bhyve's
// seg_desc. The low four bits are the segment type. KVM has a field of its
// own for each attribute.
const ACC_S: u32 = 4;
const ACC_DPL: u32 = 5;
const ACC_P: u32 = 7;
const ACC_AVL: u32 = 12;
const ACC_L: u32 = 13;
const ACC_DB: u32 = 14;
const ACC_G: u32 = 15;
const ACC_UNUSABLE: u32 = 16;

/// Reads the descriptor of a segment register, or the base and limit of a
/// descriptor table register.
pub(super) fn get_seg(fd: &VcpuGuard<'_>, reg: Reg) -> Result<seg_desc> {
    let mut sregs = fd.get_sregs().map_err(request_error("get_sregs"))?;
    let table = match reg {
        VM_REG_GUEST_GDTR => Some(sregs.gdt),
        VM_REG_GUEST_IDTR => Some(sregs.idt),
        _ => None,
    };
    if let Some(table) = table {
        return Ok(seg_desc {
            base: table.base,
            limit: u32::from(table.limit),
            access: 0,
        });
    }
    let seg =
        segment(&mut sregs, reg).ok_or(Error::from(ErrorKind::InvalidInput))?;
    let access = u32::from(seg.type_ & 0xf)
        | u32::from(seg.s & 1) << ACC_S
        | u32::from(seg.dpl & 3) << ACC_DPL
        | u32::from(seg.present & 1) << ACC_P
        | u32::from(seg.avl & 1) << ACC_AVL
        | u32::from(seg.l & 1) << ACC_L
        | u32::from(seg.db & 1) << ACC_DB
        | u32::from(seg.g & 1) << ACC_G
        | u32::from(seg.unusable & 1) << ACC_UNUSABLE;
    Ok(seg_desc { base: seg.base, limit: seg.limit, access })
}

/// Writes the descriptor of a segment register, or the base and limit of a
/// descriptor table register.
pub(super) fn set_seg(
    fd: &VcpuGuard<'_>,
    reg: Reg,
    desc: &seg_desc,
) -> Result<()> {
    let mut sregs = fd.get_sregs().map_err(request_error("get_sregs"))?;
    match reg {
        VM_REG_GUEST_GDTR => {
            sregs.gdt.base = desc.base;
            sregs.gdt.limit = desc.limit as u16;
        }
        VM_REG_GUEST_IDTR => {
            sregs.idt.base = desc.base;
            sregs.idt.limit = desc.limit as u16;
        }
        _ => {
            let seg = segment(&mut sregs, reg)
                .ok_or(Error::from(ErrorKind::InvalidInput))?;
            let bit = |shift: u32| ((desc.access >> shift) & 1) as u8;
            seg.base = desc.base;
            seg.limit = desc.limit;
            seg.type_ = (desc.access & 0xf) as u8;
            seg.s = bit(ACC_S);
            seg.dpl = ((desc.access >> ACC_DPL) & 3) as u8;
            seg.present = bit(ACC_P);
            seg.avl = bit(ACC_AVL);
            seg.l = bit(ACC_L);
            seg.db = bit(ACC_DB);
            seg.g = bit(ACC_G);
            seg.unusable = bit(ACC_UNUSABLE);
        }
    }
    fd.set_sregs(&sregs).map_err(request_error("set_sregs"))
}
