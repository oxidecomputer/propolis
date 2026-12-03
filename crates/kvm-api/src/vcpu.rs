// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A KVM vCPU.
//!
//! # Ownership
//!
//! Each vCPU keeps its state in a [`State`] behind a mutex: the KVM file
//! descriptor, the `kvm_run` page that the kernel shares with this process,
//! and a record of the last exit.
//!
//! [`Vcpu::run`] holds the mutex for the whole time the vCPU is in guest
//! context. To read or write the vCPU's registers from another thread, call
//! [`Vcpu::hold`]. It locks the same mutex, and it cannot get the lock until
//! `run` has returned, so code that has a [`VcpuGuard`] can rely on the vCPU
//! being stopped.
//!
//! The `immediate_exit` byte of the run page is the one exception. Any
//! thread may set it without the mutex to ask KVM to leave guest context.
//! This module accesses that byte only as an atomic, through
//! [`ImmediateExit`].
//!
//! # Taking a vCPU out of guest context
//!
//! KVM_RUN returns only when the guest does something that KVM cannot handle
//! in the kernel. [`Vcpu::kick`] makes it return early. The vCPU thread may
//! be in the guest already or may be about to call KVM_RUN, and `kick` does
//! one thing for each case:
//!
//! 1. It sets `immediate_exit`. KVM checks the byte before it enters the
//!    guest. If the byte is set, KVM_RUN returns EINTR without entering.
//! 2. It reads `tid`, the ID of the thread that is in `run`, or 0 if there
//!    is none. If there is a thread, `kick` sends it the kick signal. A
//!    KVM_RUN that is in the guest when the signal arrives returns EINTR.
//!
//! The two sides access the two variables in opposite orders. `run` writes
//! `tid` and then calls KVM_RUN, which reads `immediate_exit`. `kick` writes
//! `immediate_exit` and then reads `tid`. All four accesses are `SeqCst`,
//! which guarantees that at least one side sees the other's write: if KVM
//! does not see the byte, then `kick` sees the thread ID and sends the
//! signal. The signal may arrive before the thread has entered the kernel.
//! That is harmless, because the byte is set by then and KVM will see it.
//!
//! `run` clears `immediate_exit` each time KVM_RUN returns. A kick that
//! arrives after KVM_RUN returns and before `run` clears the byte would be
//! erased by that clear. To prevent this, `kick` also sets the `kicked`
//! flag, and `run` sets the byte again before its next KVM_RUN if the flag
//! is set. Each kick therefore causes at least one
//! [`ExitKind::Interrupted`], and sometimes two.
//!
//! The kick signal is `SIGRTMIN + 5`. Signal handlers are process-wide, and
//! this crate installs a handler for that signal that does nothing. A
//! process that uses this crate must not use `SIGRTMIN + 5` for anything
//! else.
//!
//! # Handing a vCPU to another thread
//!
//! `std::sync::Mutex` is not fair. A thread that unlocks it can lock it
//! again before a thread that was already waiting gets it. After a kick,
//! `run` returns [`ExitKind::Interrupted`], and the caller normally calls
//! `run` again immediately. If `run` went straight to the mutex, it could
//! win every time and the thread in `hold` might never get the lock.
//!
//! The `waiting` counter prevents this. `hold` increments it before it kicks
//! the vCPU and decrements it once it has the mutex. `run` waits on the
//! `none_waiting` condition variable until the counter is zero, and only
//! then locks the mutex.
//!
//! # Finishing an instruction
//!
//! When a guest instruction does port IO or MMIO, KVM_RUN returns partway
//! through that instruction. KVM finishes it at the start of the next
//! KVM_RUN: it copies the result of a read into the guest's registers and
//! advances the instruction pointer. Between the two calls, the vCPU's
//! registers are those of a half-finished instruction, and it is not a safe
//! point to replace them.
//!
//! `need_complete` is true during that interval. [`Vcpu::reset`] checks it
//! and, if it is set, calls KVM_RUN once with `immediate_exit` set before it
//! writes any registers. That call makes KVM finish the instruction and
//! return without entering the guest again.

use std::cell::Cell;
use std::io::{Error, ErrorKind, Result};
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

use kvm_bindings as kb;
use kvm_ioctls::VcpuFd;
use vmm_sys_util::signal::{register_signal_handler, SIGRTMIN};

use crate::request_error;
use crate::vm::{Mappings, MSR_TSC};

/// Why a vCPU left guest context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitKind {
    /// The guest read `bytes` bytes from an IO port. The next
    /// [`Vcpu::run`] must supply the value with [`Resume::IoIn`].
    IoIn { port: u16, bytes: u8 },
    /// The guest wrote the low `bytes` bytes of `value` to an IO port.
    IoOut { port: u16, bytes: u8, value: u32 },
    /// The guest read `bytes` bytes from an address where the VM has no memory
    /// mapped. The next [`Vcpu::run`] must supply the value with
    /// [`Resume::MmioRead`].
    MmioRead { addr: u64, bytes: u8 },
    /// The guest wrote the low `bytes` bytes of `value` to an address where the
    /// VM has no memory mapped.
    MmioWrite { addr: u64, bytes: u8, value: u64 },
    /// The guest triple faulted.
    Shutdown,
    /// [`Vcpu::kick`] was called, or [`Vcpu::run`] was called with `immediate`
    /// set.
    Interrupted,
    /// KVM returned an exit reason that this crate does not handle.
    Unhandled {
        /// The `KVM_EXIT_` reason code.
        reason: u32,
    },
}

/// One return of a vCPU from guest context.
#[derive(Clone, Copy, Debug)]
pub struct Exit {
    /// The guest's instruction pointer. After a port IO or MMIO exit, this is
    /// the address of the instruction that caused the exit, because KVM has not
    /// finished that instruction yet.
    pub rip: u64,
    pub kind: ExitKind,
}

/// The value that the caller passes to [`Vcpu::run`] in response to the
/// previous exit.
#[derive(Clone, Copy, Debug)]
pub enum Resume {
    /// The previous exit needs no value, or this is the first run.
    Continue,
    /// The value that the guest reads after an [`ExitKind::IoIn`].
    IoIn(u32),
    /// The value that the guest reads after an [`ExitKind::MmioRead`].
    MmioRead(u64),
}

/// Work that the last exit left for the next [`Vcpu::run`] to do before it
/// calls KVM_RUN.
enum Pending {
    None,
    /// A port IO instruction. Its data is `count` elements of `size` bytes
    /// each, starting at byte `off` of the run page. `count` is greater than 1
    /// only for a string instruction. `idx` is the element that the last exit
    /// reported.
    Io {
        is_in: bool,
        port: u16,
        size: u8,
        count: u32,
        idx: u32,
        off: usize,
    },
    /// An MMIO read of `len` bytes. The next run must supply the value.
    MmioRead {
        len: usize,
    },
}

/// The register state that KVM gave a vCPU when it created it. [`Vcpu::reset`]
/// restores it.
struct ResetState {
    regs: kb::kvm_regs,
    sregs: kb::kvm_sregs,
    lapic: kb::kvm_lapic_state,
    fpu: kb::kvm_fpu,
    mp_state: kb::kvm_mp_state,
    events: kb::kvm_vcpu_events,
    xcrs: kb::kvm_xcrs,
    debug: kb::kvm_debugregs,
    msrs: kb::Msrs,
}

/// The MSR indices of the MTRRs: eight variable base and mask pairs, the fixed
/// ranges, and the default type. KVM keeps these for each vCPU but does not
/// include them in its MSR index list.
const MSR_MTRRS: [std::ops::RangeInclusive<u32>; 5] =
    [0x200..=0x20f, 0x250..=0x250, 0x258..=0x259, 0x268..=0x26f, 0x2ff..=0x2ff];

/// Returns the current values of the MSRs in `listed` and in [`MSR_MTRRS`] that
/// this vCPU allows the host to both read and write.
///
/// KVM's index list includes MSRs that a particular vCPU does not have and MSRs
/// that are read-only. KVM_SET_MSRS stops at the first MSR it refuses, so
/// [`Vcpu::reset`] needs a set in which every MSR is writable. This function
/// tests each MSR by reading it and writing the same value back.
fn writable_msrs(fd: &VcpuFd, listed: &[u32]) -> Result<kb::Msrs> {
    let mut kept = Vec::new();
    for index in listed.iter().copied().chain(MSR_MTRRS.into_iter().flatten()) {
        // The TSC is not restored for each vCPU. Vm::restart_tsc sets it,
        // because it must be the same on every vCPU.
        if index == MSR_TSC {
            continue;
        }
        let entry = kb::kvm_msr_entry { index, ..Default::default() };
        let mut msr = kb::Msrs::from_entries(&[entry])
            .expect("one MSR is within the limit of a kvm_msrs");
        if fd.get_msrs(&mut msr).map_err(request_error("get_msrs"))? == 1
            && fd.set_msrs(&msr).map_err(request_error("set_msrs"))? == 1
        {
            kept.push(msr.as_slice()[0]);
        }
    }
    // The limit is the size of KVM's own list, and `kept` is a part of that
    // list and the 27 MTRRs.
    Ok(kb::Msrs::from_entries(&kept)
        .expect("the MSRs KVM lists are within the limit of a kvm_msrs"))
}

struct State {
    fd: VcpuFd,
    run: RunPage,
    pending: Pending,
    /// True from a port IO or MMIO exit until the next KVM_RUN, which is when
    /// KVM finishes the instruction. See the module documentation.
    need_complete: bool,
    reset: ResetState,
}

/// KVM_RUN, which is _IO(KVMIO, 0x80). It takes no argument.
const KVM_RUN: libc::Ioctl = 0xae80;

/// Enters the guest on the calling thread.
fn kvm_run(fd: &VcpuFd) -> Result<()> {
    // Safety: KVM_RUN takes no pointers.
    if unsafe { libc::ioctl(fd.as_raw_fd(), KVM_RUN, 0) } < 0 {
        return Err(Error::last_os_error());
    }
    Ok(())
}

/// This crate's own mapping of the `kvm_run` page that a vCPU shares with
/// the kernel.
///
/// # Invariants
///
/// - `ptr` is a shared mapping of `len` bytes, made by [`RunPage::new`] and
///   removed only when the value is dropped.
/// - The methods of this type never access the `immediate_exit` byte, and
///   they are the only accesses this process makes to the rest of the
///   mapping.
/// - The kernel writes the mapping only during KVM_RUN on this vCPU.
///
/// A `RunPage` is a field of a vCPU's [`State`], and the `State` is reachable
/// only through the vCPU's mutex. Any code that calls these methods therefore
/// holds the mutex, and no other thread can be in KVM_RUN on this vCPU. With
/// the invariants above, this means that no method can race with the kernel or
/// with another thread, and that is why the methods are safe.
///
/// kvm-ioctls has its own mapping of the same page. The `VcpuFd` methods that
/// take `&mut self` create a `&mut kvm_run` from it. This crate never calls
/// those methods, and a [`VcpuGuard`] gives callers only a `&VcpuFd`, so no
/// such reference is ever created. One `&self` method, `VcpuFd::sync_regs`,
/// reads the synced registers from the page. A caller can reach it only through
/// a `VcpuGuard`. The caller then holds the vCPU's mutex, and the kernel is not
/// writing the page.
struct RunPage {
    ptr: *mut kb::kvm_run,
    len: usize,
}

// Safety: the mapping belongs to the value and not to the thread that made
// it. The type's invariants do not depend on which thread calls its methods.
unsafe impl Send for RunPage {}

impl Drop for RunPage {
    fn drop(&mut self) {
        // Safety: ptr and len are the mapping made by new, and no pointer
        // into it is used after this. An ImmediateExit for this page is a
        // field of the same Vcpu and is not used once the Vcpu is dropped.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

impl RunPage {
    fn new(fd: &VcpuFd, len: usize) -> Result<Self> {
        // Safety: a new mapping at an address the kernel chooses overlaps
        // nothing this process has mapped.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }
        let run = Self { ptr: ptr.cast(), len };
        // Ask KVM to copy the general registers into the run page on each exit.
        // rip() reads them from there instead of making an ioctl.
        // Safety: the field is inside the mapping. The vCPU has never run and
        // no other thread has this value yet.
        unsafe {
            (*run.ptr).kvm_valid_regs = u64::from(kb::KVM_SYNC_X86_REGS);
        }
        Ok(run)
    }

    /// Returns a handle that any thread can use to set this page's
    /// `immediate_exit` byte.
    fn immediate_exit(&self) -> ImmediateExit {
        // Safety: the byte is inside the mapping, and taking its address
        // does not access it.
        ImmediateExit(unsafe { &raw mut (*self.ptr).immediate_exit })
    }

    /// The guest's instruction pointer as of the last exit.
    fn rip(&self) -> u64 {
        // Safety: the field is inside the mapping, and by the invariants
        // nothing else is writing it.
        unsafe { (*self.ptr).s.regs.regs.rip }
    }

    fn exit_reason(&self) -> u32 {
        // Safety: as for rip.
        unsafe { (*self.ptr).exit_reason }
    }

    /// Returns the union that holds the details of the last exit. The exit
    /// reason says which member is valid.
    ///
    /// Every member consists of plain integers. Reading a member that the exit
    /// reason did not select returns a meaningless value and has no other
    /// effect.
    fn exit_detail(&self) -> kb::kvm_run__bindgen_ty_1 {
        // Safety: as for rip.
        unsafe { (*self.ptr).__bindgen_anon_1 }
    }

    /// Returns a pointer to element `idx` of the data for the current port IO
    /// exit. `off` is the `data_offset` that KVM reported, and `size` is the
    /// size of one element in bytes.
    ///
    /// # Panics
    ///
    /// Panics if any byte of the element is outside the mapping or inside the
    /// `kvm_run` structure. KVM puts port IO data after the structure.
    fn io_elem(&self, off: usize, idx: u32, size: u8) -> *mut u8 {
        let start = off + idx as usize * usize::from(size);
        assert!(
            start >= size_of::<kb::kvm_run>()
                && start + usize::from(size) <= self.len,
            "KVM reported port IO data at {start:#x}, outside the data area \
             of its {:#x} byte run page",
            self.len,
        );
        // Safety: the assertion keeps the result inside the mapping.
        unsafe { self.ptr.cast::<u8>().add(start) }
    }

    /// Reads one element of the data a guest wrote to a port.
    fn io_read(&self, off: usize, idx: u32, size: u8) -> u32 {
        let mut val = [0u8; 4];
        let len = usize::from(size).min(val.len());
        // Safety: io_elem returns a pointer to `size` bytes that are inside the
        // mapping and after the kvm_run structure. The immediate_exit byte is
        // inside the structure, so this does not access it.
        unsafe {
            self.io_elem(off, idx, size)
                .copy_to_nonoverlapping(val.as_mut_ptr(), len);
        }
        u32::from_le_bytes(val)
    }

    /// Stores one element of the data a guest reads from a port.
    fn io_write(&mut self, off: usize, idx: u32, size: u8, val: u32) {
        let val = val.to_le_bytes();
        let len = usize::from(size).min(val.len());
        // Safety: as for io_read.
        unsafe {
            self.io_elem(off, idx, size)
                .copy_from_nonoverlapping(val.as_ptr(), len);
        }
    }

    /// Stores the data that answers the current MMIO read exit.
    fn mmio_write(&mut self, val: u64, len: usize) {
        let val = val.to_le_bytes();
        let len = len.min(val.len());
        // Safety: the destination is the 8 byte data field of the MMIO exit
        // details, inside the mapping, and `len` is at most 8.
        unsafe {
            (&raw mut (*self.ptr).__bindgen_anon_1.mmio.data)
                .cast::<u8>()
                .copy_from_nonoverlapping(val.as_ptr(), len);
        }
    }
}

/// The `immediate_exit` byte of a vCPU's run page.
///
/// While the byte is nonzero, KVM_RUN returns EINTR instead of entering the
/// guest. The kernel reads the byte and never writes it.
///
/// # Invariant
///
/// The pointer points into the mapping of a [`RunPage`] that outlives this
/// value. [`Vcpu`] upholds this. It owns both the `RunPage`, inside its
/// `State`, and the `ImmediateExit`, and it never replaces either one.
struct ImmediateExit(*mut u8);

// Safety: this type is the only code in the process that accesses the byte, and
// it does so only through an AtomicU8. Concurrent use from several threads is
// therefore not a data race.
unsafe impl Send for ImmediateExit {}
unsafe impl Sync for ImmediateExit {}

impl ImmediateExit {
    fn set(&self, on: bool) {
        // Safety: by the invariant the byte is mapped. AtomicU8 has the
        // layout of u8, and every access to the byte in this process is
        // this one.
        let flag = unsafe { AtomicU8::from_ptr(self.0) };
        // SeqCst: see "Taking a vCPU out of guest context" in the module
        // documentation. kick relies on this store being ordered before its
        // load of `tid`.
        flag.store(u8::from(on), Ordering::SeqCst);
    }
}

/// One vCPU of a [`Vm`](crate::Vm).
///
/// See the module documentation for how threads share a vCPU.
pub struct Vcpu {
    id: u32,
    state: Mutex<State>,
    immediate_exit: ImmediateExit,
    /// Mappings requires the vCPU's descriptor to be closed before it is
    /// dropped. Fields are dropped in declaration order, so this field must
    /// come after `state`, which owns the descriptor.
    mappings: Arc<Mappings>,
    /// The signal that `kick` sends to interrupt KVM_RUN.
    kick_signal: i32,
    /// ID of the thread that is in KVM_RUN, or about to be. 0 if none is.
    tid: AtomicI32,
    /// True if `kick` has been called and `run` has not yet set
    /// `immediate_exit` for that call.
    kicked: AtomicBool,
    /// The number of threads that are blocked in `lock`.
    waiting: Mutex<usize>,
    /// Notified when `waiting` returns to zero.
    none_waiting: Condvar,
}

/// Access to the KVM descriptor of a vCPU, returned by [`Vcpu::hold`].
///
/// The vCPU is out of guest context while the guard exists. [`Vcpu::run`]
/// blocks until the guard is dropped.
pub struct VcpuGuard<'a>(MutexGuard<'a, State>);
impl Deref for VcpuGuard<'_> {
    type Target = VcpuFd;
    fn deref(&self) -> &VcpuFd {
        &self.0.fd
    }
}

/// Returns the kick signal. The first call installs the signal's handler.
fn kick_signal() -> Result<i32> {
    static SIG: OnceLock<i32> = OnceLock::new();
    if let Some(sig) = SIG.get() {
        return Ok(*sig);
    }
    extern "C" fn noop(
        _: libc::c_int,
        _: *mut libc::siginfo_t,
        _: *mut libc::c_void,
    ) {
    }
    let sig = SIGRTMIN() + 5;
    // register_signal_handler does not set SA_RESTART, and this relies on
    // that: with SA_RESTART the kernel would restart an interrupted KVM_RUN
    // instead of returning EINTR. If the handler is not installed, the
    // signal's default action ends the process.
    register_signal_handler(sig, noop)?;
    // Two threads may both reach this point on their first call. Both install
    // the same handler, which is harmless.
    Ok(*SIG.get_or_init(|| sig))
}

/// Unblocks the kick signal on the calling thread and returns the thread's ID.
/// Only the first call on a thread does any work.
///
/// A thread inherits its signal mask from the thread that spawned it, and that
/// mask may block the kick signal.
fn vcpu_thread(sig: i32) -> Result<i32> {
    thread_local! {
        /// The ID of this thread once it is prepared, and 0 before.
        static TID: Cell<i32> = const { Cell::new(0) };
    }
    if TID.get() != 0 {
        return Ok(TID.get());
    }
    // Safety: sigset_t is plain data that sigemptyset initializes, and
    // pthread_sigmask changes only the calling thread's mask.
    let err = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut())
    };
    if err != 0 {
        return Err(Error::from_raw_os_error(err));
    }
    // Safety: gettid has no preconditions.
    let tid = unsafe { libc::gettid() };
    TID.set(tid);
    Ok(tid)
}

impl Vcpu {
    pub(crate) fn new(
        id: u32,
        fd: VcpuFd,
        run_len: usize,
        mappings: Arc<Mappings>,
        msr_indices: &[u32],
    ) -> Result<Self> {
        let kick_signal = kick_signal()?;
        let run = RunPage::new(&fd, run_len)?;
        let immediate_exit = run.immediate_exit();

        let reset = ResetState {
            regs: fd.get_regs().map_err(request_error("get_regs"))?,
            sregs: fd.get_sregs().map_err(request_error("get_sregs"))?,
            lapic: fd.get_lapic().map_err(request_error("get_lapic"))?,
            fpu: fd.get_fpu().map_err(request_error("get_fpu"))?,
            mp_state: fd
                .get_mp_state()
                .map_err(request_error("get_mp_state"))?,
            events: fd
                .get_vcpu_events()
                .map_err(request_error("get_vcpu_events"))?,
            xcrs: fd.get_xcrs().map_err(request_error("get_xcrs"))?,
            debug: fd
                .get_debug_regs()
                .map_err(request_error("get_debug_regs"))?,
            msrs: writable_msrs(&fd, msr_indices)?,
        };

        Ok(Self {
            id,
            state: Mutex::new(State {
                fd,
                run,
                pending: Pending::None,
                need_complete: false,
                reset,
            }),
            immediate_exit,
            mappings,
            kick_signal,
            tid: AtomicI32::new(0),
            kicked: AtomicBool::new(false),
            waiting: Mutex::new(0),
            none_waiting: Condvar::new(),
        })
    }

    /// Returns the ID that the vCPU was created with.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Forces the vCPU out of guest context.
    ///
    /// If a thread is in [`Vcpu::run`], that call returns
    /// [`ExitKind::Interrupted`]. If no thread is, the next call does. `kick`
    /// does not wait for either.
    pub fn kick(&self) {
        // SeqCst: `kicked` is stored before immediate_exit. If run clears the
        // byte after this function sets it, run's next swap of `kicked` still
        // sees the kick.
        self.kicked.store(true, Ordering::SeqCst);
        self.immediate_exit.set(true);
        // SeqCst: see "Taking a vCPU out of guest context" in the module
        // documentation. This load must be ordered after the store of
        // immediate_exit.
        let tid = self.tid.load(Ordering::SeqCst);
        if tid != 0 {
            // The result is not checked. tgkill fails here only if the thread
            // has exited, and a thread that has exited is not in KVM_RUN.
            // Safety: tgkill takes no pointers. The signal has a handler that
            // does nothing, so delivering it to any thread of this process is
            // harmless.
            unsafe {
                libc::syscall(
                    libc::SYS_tgkill,
                    libc::getpid(),
                    tid,
                    self.kick_signal,
                );
            }
        }
    }

    /// Locks the vCPU's state. If a thread is running the vCPU, this kicks it
    /// out of guest context and waits for that thread to release the lock.
    fn lock(&self) -> MutexGuard<'_, State> {
        if let Ok(guard) = self.state.try_lock() {
            return guard;
        }
        // `waiting` is incremented before the kick. The vCPU thread may call
        // run again as soon as the kick interrupts it, and run must see a
        // nonzero count when it does.
        *self.waiting.lock().unwrap() += 1;
        self.kick();
        let guard = self.state.lock().unwrap();
        let mut waiting = self.waiting.lock().unwrap();
        *waiting -= 1;
        if *waiting == 0 {
            self.none_waiting.notify_all();
        }
        guard
    }

    /// Stops the vCPU and returns a guard that gives access to its KVM
    /// descriptor.
    ///
    /// If a thread is in [`Vcpu::run`], this kicks the vCPU, and that call
    /// returns [`ExitKind::Interrupted`]. Any later call to `run` blocks until
    /// the guard is dropped.
    pub fn hold(&self) -> VcpuGuard<'_> {
        VcpuGuard(self.lock())
    }

    /// Restores the state KVM gave the vCPU at creation: general, segment and
    /// control registers, x87 and SSE, XCR0, debug registers, MSRs, pending
    /// events, the local APIC, and run state.
    ///
    /// The MSRs restored are the MTRRs and those in KVM's MSR index list,
    /// except the TSC, which [`Vm::restart_tsc`](crate::Vm::restart_tsc) sets.
    /// This does not restore AVX or later extended state. Those registers keep
    /// the values the guest last gave them.
    pub fn reset(&self) -> Result<()> {
        let mut state = self.lock();
        // If the last exit was port IO or MMIO, KVM has not finished that
        // instruction, and it must finish before the registers are replaced.
        // See "Finishing an instruction" in the module documentation.
        self.complete(&mut state)?;
        state.pending = Pending::None;
        let State { fd, reset, .. } = &*state;
        fd.set_regs(&reset.regs).map_err(request_error("set_regs"))?;
        fd.set_sregs(&reset.sregs).map_err(request_error("set_sregs"))?;
        fd.set_fpu(&reset.fpu).map_err(request_error("set_fpu"))?;
        fd.set_xcrs(&reset.xcrs).map_err(request_error("set_xcrs"))?;
        fd.set_debug_regs(&reset.debug)
            .map_err(request_error("set_debug_regs"))?;
        let msrs = reset.msrs.as_slice();
        let written =
            fd.set_msrs(&reset.msrs).map_err(request_error("set_msrs"))?;
        if let Some(refused) = msrs.get(written) {
            return Err(Error::other(format!(
                "KVM did not reset MSR {:#x} of vCPU {}",
                refused.index, self.id
            )));
        }
        fd.set_vcpu_events(&reset.events)
            .map_err(request_error("set_vcpu_events"))?;
        fd.set_lapic(&reset.lapic).map_err(request_error("set_lapic"))?;
        fd.set_mp_state(reset.mp_state).map_err(request_error("set_mp_state"))
    }

    /// If the last exit left an instruction unfinished, calls KVM_RUN with
    /// `immediate_exit` set. KVM finishes the instruction and returns without
    /// entering the guest.
    fn complete(&self, state: &mut State) -> Result<()> {
        if !state.need_complete {
            return Ok(());
        }
        self.immediate_exit.set(true);
        let res = kvm_run(&state.fd);
        self.immediate_exit.set(false);
        state.need_complete = false;
        match res {
            // EINTR is the expected result when immediate_exit is set.
            Err(e) if e.raw_os_error() != Some(libc::EINTR) => Err(e),
            _ => Ok(()),
        }
    }

    /// Returns the exit that reports one element of a port IO instruction.
    fn io_exit(
        run: &RunPage,
        is_in: bool,
        port: u16,
        size: u8,
        idx: u32,
        off: usize,
    ) -> Exit {
        let kind = if is_in {
            ExitKind::IoIn { port, bytes: size }
        } else {
            let value = run.io_read(off, idx, size);
            ExitKind::IoOut { port, bytes: size, value }
        };
        Exit { rip: run.rip(), kind }
    }

    fn wrong_resume(&self, resume: Resume, needs: &str) -> Error {
        Error::new(
            ErrorKind::InvalidInput,
            format!(
                "vCPU {} was resumed with {resume:?}, and its last exit \
                 needs {needs}",
                self.id
            ),
        )
    }

    /// Runs the vCPU on the calling thread until it exits.
    ///
    /// `resume` must match the previous exit. After an [`ExitKind::IoIn`] or an
    /// [`ExitKind::MmioRead`], it is the value that the guest reads. After any
    /// other exit, and on the first call, it is [`Resume::Continue`].
    ///
    /// If `immediate` is true, KVM finishes the instruction that caused the
    /// previous exit, if there is one, and this returns
    /// [`ExitKind::Interrupted`] without entering the guest.
    ///
    /// A string port IO instruction produces one exit for each element. The
    /// calls that answer all but the last element return the next element's
    /// exit without calling KVM_RUN.
    ///
    /// # Errors
    ///
    /// - `InvalidInput` if the previous exit was a read and `resume` is not its
    ///   value. The vCPU is left as it was.
    /// - Any error from KVM_RUN other than EINTR and EAGAIN, which are reported
    ///   as [`ExitKind::Interrupted`].
    /// - An error with a description of the failure, if KVM reports
    ///   `KVM_EXIT_FAIL_ENTRY` or `KVM_EXIT_INTERNAL_ERROR`.
    pub fn run(&self, resume: Resume, immediate: bool) -> Result<Exit> {
        // Wait until no thread is blocked in lock. See "Handing a vCPU to
        // another thread" in the module documentation.
        {
            let mut waiting = self.waiting.lock().unwrap();
            while *waiting > 0 {
                waiting = self.none_waiting.wait(waiting).unwrap();
            }
        }
        let tid = vcpu_thread(self.kick_signal)?;
        let mut guard = self.state.lock().unwrap();
        let state = &mut *guard;

        match state.pending {
            Pending::Io { is_in, port, size, count, ref mut idx, off } => {
                if is_in {
                    let Resume::IoIn(val) = resume else {
                        return Err(
                            self.wrong_resume(resume, "the value of a port")
                        );
                    };
                    state.run.io_write(off, *idx, size, val);
                }
                *idx += 1;
                if *idx < count {
                    let run = &state.run;
                    return Ok(Self::io_exit(
                        run, is_in, port, size, *idx, off,
                    ));
                }
            }
            Pending::MmioRead { len } => {
                let Resume::MmioRead(val) = resume else {
                    return Err(self.wrong_resume(resume, "the value read"));
                };
                state.run.mmio_write(val, len);
            }
            Pending::None => {}
        }
        state.pending = Pending::None;

        loop {
            // SeqCst: see kick. If a kick is recorded, set the byte again,
            // because an earlier KVM_RUN may have returned and had the byte
            // cleared after the kick set it.
            if immediate || self.kicked.swap(false, Ordering::SeqCst) {
                self.immediate_exit.set(true);
            }
            // SeqCst: see "Taking a vCPU out of guest context" in the module
            // documentation. This store must be ordered before the kernel's
            // read of immediate_exit in KVM_RUN.
            self.tid.store(tid, Ordering::SeqCst);
            let res = kvm_run(&state.fd);
            // SeqCst: a kick that loads `tid` after this store sees 0 and does
            // not signal a thread that has left KVM_RUN.
            self.tid.store(0, Ordering::SeqCst);
            self.immediate_exit.set(false);
            state.need_complete = false;
            let rip = state.run.rip();

            if let Err(e) = res {
                return match e.raw_os_error() {
                    // A signal or immediate_exit ended the run.
                    Some(libc::EINTR | libc::EAGAIN) => {
                        Ok(Exit { rip, kind: ExitKind::Interrupted })
                    }
                    _ => Err(e),
                };
            }

            let detail = state.run.exit_detail();
            match state.run.exit_reason() {
                kb::KVM_EXIT_IO => {
                    // Safety: the exit reason selects this union member.
                    let io = unsafe { detail.io };
                    let is_in = u32::from(io.direction) == kb::KVM_EXIT_IO_IN;
                    let off = io.data_offset as usize;
                    state.need_complete = true;
                    state.pending = Pending::Io {
                        is_in,
                        port: io.port,
                        size: io.size,
                        count: io.count,
                        idx: 0,
                        off,
                    };
                    let run = &state.run;
                    return Ok(Self::io_exit(
                        run, is_in, io.port, io.size, 0, off,
                    ));
                }
                kb::KVM_EXIT_MMIO => {
                    // Safety: the exit reason selects this union member.
                    let mmio = unsafe { detail.mmio };
                    // KVM reports at most the 8 bytes its data field holds.
                    let len = (mmio.len as usize).min(mmio.data.len());
                    let addr = mmio.phys_addr;
                    state.need_complete = true;

                    if mmio.is_write == 0 {
                        state.pending = Pending::MmioRead { len };
                        let kind =
                            ExitKind::MmioRead { addr, bytes: len as u8 };
                        return Ok(Exit { rip, kind });
                    }
                    if self.is_readonly(addr) {
                        // KVM reports a guest write to a read-only memory
                        // region, such as the boot ROM, as an MMIO write. Real
                        // hardware ignores such a write. Do the same and enter
                        // the guest again.
                        continue;
                    }
                    let mut bytes = [0u8; 8];
                    bytes[..len].copy_from_slice(&mmio.data[..len]);
                    let kind = ExitKind::MmioWrite {
                        addr,
                        bytes: len as u8,
                        value: u64::from_le_bytes(bytes),
                    };
                    return Ok(Exit { rip, kind });
                }
                kb::KVM_EXIT_SHUTDOWN => {
                    return Ok(Exit { rip, kind: ExitKind::Shutdown });
                }
                // KVM does not return these two exits when the local APICs are
                // in the kernel, which is how Vm creates every VM. If KVM
                // returns one anyway, it needs no handling, and the loop enters
                // the guest again.
                kb::KVM_EXIT_HLT | kb::KVM_EXIT_IRQ_WINDOW_OPEN => {}
                kb::KVM_EXIT_INTR => {
                    return Ok(Exit { rip, kind: ExitKind::Interrupted });
                }
                kb::KVM_EXIT_FAIL_ENTRY => {
                    // Safety: the exit reason selects this union member.
                    let fail = unsafe { detail.fail_entry };
                    return Err(Error::other(format!(
                        "the CPU refused to enter the guest on vCPU {}, with \
                         hardware reason {:#x}",
                        self.id, fail.hardware_entry_failure_reason
                    )));
                }
                kb::KVM_EXIT_INTERNAL_ERROR => {
                    // Safety: the exit reason selects this union member.
                    let internal = unsafe { detail.internal };
                    return Err(Error::other(format!(
                        "KVM reported internal error {} on vCPU {}",
                        internal.suberror, self.id
                    )));
                }
                reason => {
                    let kind = ExitKind::Unhandled { reason };
                    return Ok(Exit { rip, kind });
                }
            }
        }
    }

    /// Whether a guest-physical address is in a region mapped read-only.
    fn is_readonly(&self, gpa: u64) -> bool {
        self.mappings
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.readonly && gpa >= r.gpa && gpa < r.gpa + r.len as u64)
    }
}
