// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs::File;
use std::io::{Error, ErrorKind, IsTerminal, Result};
use std::num::NonZeroU16;
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use clap::Parser;
use futures::future::BoxFuture;
use propolis::hw::qemu::pvpanic::QemuPvpanic;
use propolis::vsock::GuestCid;
use propolis_types::{CpuidIdent, CpuidValues, CpuidVendor};
use slog::{o, Drain};
use strum::IntoEnumIterator;
use tokio::runtime;

use propolis::chardev::{BlockingSource, Sink, Source, UDSock};
use propolis::common::{DeviceMetadataMap, VcpuId, GB, MB};
use propolis::enlightenment::{bhyve, hyperv, Enlightenment};
use propolis::firmware::{acpi, smbios};
use propolis::hw::chipset::{i440fx, Chipset};
use propolis::hw::ps2::ctrl::PS2Ctrl;
use propolis::hw::qemu::fwcfg;
use propolis::hw::uart::{LpcUart, LpcUartMetadata};
use propolis::hw::{ibmpc, qemu};
use propolis::intr_pins::FuncPin;
use propolis::topology::{ApicIdLayout, Smt};
use propolis::usdt::register_probes;
use propolis::vcpu::Vcpu;
use propolis::vmm::{Builder, Machine};
use propolis::*;

mod cidata;
mod config;
mod snapshot;

const PAGE_OFFSET: u64 = 0xfff;
// Arbitrary ROM limit for now
const MAX_ROM_SIZE: usize = 0x20_0000;

/// End address of the 32-bit PCI MMIO window.
///
// Value inherited from the original EDK2 static tables.
// https://github.com/oxidecomputer/edk2/blob/f33871f488bfbbc080e0f7e3881e04d0db0b6367/OvmfPkg/PlatformPei/Platform.c#L180-L192
//
// It should be updated to match the actual memory regions registered in the
// instance.
const PCI_MMIO32_END: usize = 0xfeef_ffff;

const MIN_RT_THREADS: usize = 8;
const BASE_RT_THREADS: usize = 4;

#[derive(Copy, Clone, Debug)]
enum InstEvent {
    Halt,
    ReqHalt,

    Reset,
    TripleFault,

    ReqSave,

    ReqStart,
}
impl InstEvent {
    fn priority(&self) -> u8 {
        match self {
            InstEvent::Halt | InstEvent::ReqHalt => 3,

            InstEvent::Reset | InstEvent::TripleFault => 2,

            InstEvent::ReqSave => 1,

            InstEvent::ReqStart => 0,
        }
    }
    fn supersedes(&self, comp: &Self) -> bool {
        self.priority() >= comp.priority()
    }
}
impl From<propolis::exits::Suspend> for InstEvent {
    fn from(value: propolis::exits::Suspend) -> Self {
        match value {
            exits::Suspend::Halt => Self::Halt,
            exits::Suspend::Reset => Self::Reset,
            exits::Suspend::TripleFault(_) => Self::TripleFault,
        }
    }
}

#[derive(Clone, Debug)]
// Silence the lint about detail fields being unused, since rustc ignores the
// derived Debug impl which does read those bits.
#[allow(dead_code)]
enum EventCtx {
    Vcpu(VcpuId),
    Pin(String),
    User(String),
    Other(String),
}

#[derive(Default)]
struct EQInner {
    events: VecDeque<(InstEvent, EventCtx)>,
}
#[derive(Default)]
struct EventQueue {
    inner: Mutex<EQInner>,
    cv: Condvar,
}
impl EventQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }
    fn push(&self, ev: InstEvent, ctx: EventCtx) {
        let mut inner = self.inner.lock().unwrap();
        inner.events.push_back((ev, ctx));
        self.cv.notify_one();
    }
    fn pop_superseding(
        &self,
        cur: Option<&InstEvent>,
    ) -> Option<(InstEvent, EventCtx)> {
        let mut inner = self.inner.lock().unwrap();
        while let Some((ev, ctx)) = inner.events.pop_front() {
            match cur {
                Some(cur_ev) if cur_ev.supersedes(&ev) => {
                    // queued event is superseded by current one, so discard
                    // it and look for another which may be relevant.
                    continue;
                }
                Some(_) => {
                    return Some((ev, ctx));
                }
                None => return Some((ev, ctx)),
            }
        }
        None
    }
    fn wait(&self) {
        let guard = self.inner.lock().unwrap();
        let _guard = self.cv.wait_while(guard, |g| g.events.is_empty());
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum State {
    /// Initial state.
    Initialize,
    /// The instance is actively running.
    Run,
    /// The instance is in a paused state such that it may
    /// later be booted or maintained.
    Quiesce,
    /// The instance state is being exported
    Save,
    /// The instance is no longer running
    Halt,
    /// The instance is rebooting, and should transition back
    /// to the "Run" state.
    Reset,
    /// Terminal state in which the instance is torn down.
    Destroy,
}
impl State {
    fn next(&self, ev: InstEvent) -> (Self, Option<InstEvent>) {
        match self {
            State::Initialize => {
                if matches!(ev, InstEvent::ReqStart) {
                    (State::Run, None)
                } else {
                    // All other events require a quiesce first
                    (State::Quiesce, Some(ev))
                }
            }
            State::Run => {
                if matches!(ev, InstEvent::ReqStart) {
                    // Discard any duplicate start requests when running
                    (State::Run, None)
                } else {
                    // All other events require a quiesce first
                    (State::Quiesce, Some(ev))
                }
            }
            State::Quiesce => match ev {
                InstEvent::Halt | InstEvent::ReqHalt => (State::Halt, Some(ev)),
                InstEvent::Reset | InstEvent::TripleFault => {
                    (State::Reset, Some(ev))
                }
                InstEvent::ReqSave => (State::Save, Some(ev)),
                InstEvent::ReqStart => {
                    // Reaching quiesce with a "start" event would be odd
                    panic!("unexpected ReqStart");
                }
            },
            State::Save => (State::Halt, Some(ev)),
            State::Halt => (State::Destroy, None),
            State::Reset => match ev {
                InstEvent::Halt | InstEvent::ReqHalt => (State::Halt, Some(ev)),
                InstEvent::Reset | InstEvent::TripleFault => (State::Run, None),
                _ => (State::Run, Some(ev)),
            },
            State::Destroy => (State::Destroy, None),
        }
    }
}

#[derive(Default)]
struct Inventory {
    devs: BTreeMap<String, Arc<dyn propolis::common::Lifecycle>>,
    block: BTreeMap<String, Arc<dyn propolis::block::Backend>>,
}
impl Inventory {
    fn register_dyn(&mut self, dev: Arc<dyn propolis::common::Lifecycle>) {
        self.devs.insert(dev.type_name().into(), dev);
    }
    fn register<D: propolis::common::Lifecycle>(&mut self, dev: &Arc<D>) {
        self.devs.insert(
            dev.type_name().into(),
            dev.clone() as Arc<dyn propolis::common::Lifecycle>,
        );
    }
    fn register_instance<D: propolis::common::Lifecycle>(
        &mut self,
        dev: &Arc<D>,
        name: &str,
    ) {
        self.devs.insert(
            format!("{}-{name}", dev.type_name()),
            dev.clone() as Arc<dyn propolis::common::Lifecycle>,
        );
    }
    fn register_block(
        &mut self,
        be: &Arc<dyn propolis::block::Backend>,
        name: String,
    ) {
        self.block.insert(name, be.clone());
    }
    fn destroy(&mut self) {
        // Detach all block backends from their devices
        for backend in self.block.values() {
            backend.attachment().detach();
        }

        // Drop all refs in the hopes that things can clean up after themselves
        self.devs.clear();
        self.block.clear();
    }
}

struct InstState {
    machine: Option<propolis::Machine>,
    inventory: Inventory,
    state: State,
    vcpu_tasks: Vec<propolis::tasks::TaskCtrl>,
    exit_code: Option<u8>,
}

struct InstInner {
    state: Mutex<InstState>,
    boot_gen: AtomicUsize,
    eq: Arc<EventQueue>,
    cv: Condvar,
    config: config::Config,
    com1_sock: Arc<UDSock>,
}

struct Instance(Arc<InstInner>);
impl Instance {
    fn new(
        machine: propolis::Machine,
        config: config::Config,
        from_restore: bool,
        log: slog::Logger,
        com1_sock: Arc<UDSock>,
    ) -> Self {
        let this = Self(Arc::new(InstInner {
            state: Mutex::new(InstState {
                machine: Some(machine),
                inventory: Inventory::default(),
                state: State::Initialize,
                vcpu_tasks: Vec::new(),
                exit_code: None,
            }),
            boot_gen: AtomicUsize::new(0),
            eq: EventQueue::new(),
            cv: Condvar::new(),
            config,
            com1_sock,
        }));

        // Some gymnastics required for the split borrow through the MutexGuard
        let mut state_guard = this.0.state.lock().unwrap();
        let state = &mut *state_guard;
        let machine = state.machine.as_ref().unwrap();

        state.inventory.register_dyn(enlightenment::as_lifecycle(Arc::clone(
            &machine.guest_hv_interface,
        )));

        let bind_cpus = match this.0.config.main.cpu_binding {
            Some(config::BindingStrategy::UpperHalf) => {
                let total_cpus =
                    pbind::online_cpus().expect("can get processor count");
                let vcpu_count: i32 = machine
                    .num_vcpus()
                    .try_into()
                    .expect("vCPU count <= MAXCPU < i32::MAX");

                let first_bound_cpu = total_cpus - vcpu_count;
                let bind_cpus =
                    (first_bound_cpu..total_cpus).map(Some).collect();
                slog::info!(
                    &log,
                    "Explicit CPU binding requested";
                    "last_cpu" => total_cpus,
                    "first_cpu" => first_bound_cpu,
                    "vcpu_count" => vcpu_count,
                );
                bind_cpus
            }
            Some(config::BindingStrategy::Any) | None => {
                vec![None; machine.num_vcpus()]
            }
        };

        for (vcpu, bind_cpu) in
            machine.vcpus().into_iter().cloned().zip(bind_cpus)
        {
            let (task, ctrl) =
                propolis::tasks::TaskHdl::new_held(Some(vcpu.barrier_fn()));

            let inner = this.0.clone();
            let task_log = log.new(slog::o!("vcpu" => vcpu.id));
            let _ = std::thread::Builder::new()
                .name(format!("vcpu-{}", vcpu.id))
                .spawn(move || {
                    if bind_cpu.is_some() {
                        pbind::bind_lwp(bind_cpu).expect("can bind vcpu");
                    }
                    Instance::vcpu_loop(inner, vcpu.as_ref(), &task, task_log)
                })
                .unwrap();
            state.vcpu_tasks.push(ctrl);
        }
        drop(state_guard);

        let rt_hdl = runtime::Handle::current();
        let inner = this.0.clone();
        let state_log = log.clone();
        let _ = std::thread::Builder::new()
            .name("state loop".to_string())
            .spawn(move || {
                // Make sure the instance state driver has access to tokio
                let _rt_guard = rt_hdl.enter();
                Instance::state_loop(inner, from_restore, state_log)
            })
            .unwrap();

        this
    }

    fn device_state_transition(
        state: State,
        guard: &MutexGuard<InstState>,
        first_boot: bool,
        _log: &slog::Logger,
    ) {
        for (name, device) in guard.inventory.devs.iter() {
            match state {
                State::Run => {
                    if first_boot {
                        device.start().unwrap_or_else(|_| {
                            panic!("device {name} failed to start")
                        });
                    } else {
                        device.resume();
                    }
                }
                State::Quiesce => device.pause(),
                State::Halt => device.halt(),
                State::Reset => device.reset(),
                _ => panic!("invalid device state transition {state:?}"),
            }
        }
        if matches!(state, State::Quiesce) {
            let tasks: futures::stream::FuturesUnordered<
                BoxFuture<'static, ()>,
            > = guard
                .inventory
                .devs
                .values()
                .map(|device| device.paused())
                .collect();

            // Wait for all of the pause futures to complete
            tokio::runtime::Handle::current().block_on(async move {
                use futures::stream::StreamExt;
                let _: Vec<()> = tasks.collect().await;
            });
        }

        // Drive block backends through their necessary states too
        match state {
            State::Run if first_boot => {
                tokio::runtime::Handle::current().block_on(async {
                    for be in guard.inventory.block.values() {
                        be.start().await.expect("blockdev start succeeds");
                    }
                });
            }
            State::Halt => {
                tokio::runtime::Handle::current().block_on(async {
                    for be in guard.inventory.block.values() {
                        be.stop().await;
                        be.attachment().detach();
                    }
                });
            }
            _ => {}
        }
    }

    fn state_loop(
        inner: Arc<InstInner>,
        from_restore: bool,
        log: slog::Logger,
    ) {
        let mut guard = inner.state.lock().unwrap();
        let mut cur_ev = None;

        if !from_restore {
            // Initialized vCPUs to standard x86 state, unless this instance is
            // being restored from a snapshot, in which case the snapshot state
            // will be injected prior to start-up.
            let machine = guard.machine.as_ref().unwrap();
            machine.vcpu_x86_setup().unwrap();
        }

        // If instance was restored from previously-saved state, the kernel VMM
        // portion will be paused so it could be consistently loaded.  Issue the
        // necessary resume before attempting to run.
        let mut needs_resume = from_restore;

        assert!(matches!(guard.state, State::Initialize));
        loop {
            if let Some((next_ev, ctx)) =
                inner.eq.pop_superseding(cur_ev.as_ref())
            {
                slog::info!(&log, "Instance event {:?} ({:?})", next_ev, ctx);
                cur_ev = Some(next_ev);
            }

            if cur_ev.is_none() {
                drop(guard);
                inner.eq.wait();
                guard = inner.state.lock().unwrap();
                continue;
            }

            let (next_state, resid_ev) = guard.state.next(cur_ev.unwrap());
            if guard.state == next_state {
                continue;
            }

            slog::info!(
                &log,
                "State transition {:?} -> {:?}",
                guard.state,
                next_state
            );
            match next_state {
                State::Initialize => {
                    panic!("initialize state should not be visited again")
                }
                State::Run => {
                    // start device emulation and vCPUs
                    Self::device_state_transition(
                        State::Run,
                        &guard,
                        inner.boot_gen.load(Ordering::Acquire) == 0,
                        &log,
                    );
                    if needs_resume {
                        let machine = guard.machine.as_ref().unwrap();
                        machine
                            .hdl
                            .resume()
                            .expect("restored instance can resume running");
                        needs_resume = false;
                    }

                    // TODO: bail if any vCPU tasks have exited already
                    for vcpu_task in guard.vcpu_tasks.iter_mut() {
                        let _ = vcpu_task.run();
                    }
                }
                State::Quiesce => {
                    // Stop device emulation and vCPUs. Note that the device
                    // lifecycle trait requires vCPUs to be paused before any
                    // devices pause.
                    for vcpu_task in guard.vcpu_tasks.iter_mut() {
                        let _ = vcpu_task.hold();
                    }
                    Self::device_state_transition(
                        State::Quiesce,
                        &guard,
                        false,
                        &log,
                    );
                    let machine = guard.machine.as_ref().unwrap();
                    machine.hdl.pause().expect("pause should complete");
                }
                State::Save => {
                    let guard = &mut *guard;
                    let save_res = snapshot::save(guard, &inner.config, &log);
                    if let Err(err) = save_res {
                        slog::error!(log, "Snapshot error {:?}", err);
                    }
                }
                State::Halt => {
                    Self::device_state_transition(
                        State::Halt,
                        &guard,
                        false,
                        &log,
                    );
                    for mut vcpu_ctrl in guard.vcpu_tasks.drain(..) {
                        vcpu_ctrl.exit();
                    }
                    if guard.exit_code.is_none() {
                        guard.exit_code = Some(inner.config.main.exit_on_halt);
                    }
                }
                State::Reset => {
                    if let (None, Some(code)) =
                        (guard.exit_code, inner.config.main.exit_on_reboot)
                    {
                        // Emit the configured exit-on-reboot code if one is
                        // configured an no existing code would already
                        // supersede it.
                        guard.exit_code = Some(code);
                        guard.state = State::Halt;
                        cur_ev = Some(InstEvent::ReqHalt);
                        continue;
                    }
                    Self::device_state_transition(
                        State::Reset,
                        &guard,
                        false,
                        &log,
                    );
                    let machine = guard.machine.as_ref().unwrap();
                    machine.reinitialize().unwrap();
                    machine.vcpu_x86_setup().unwrap();
                    inner.boot_gen.fetch_add(1, Ordering::Release);
                    machine.hdl.resume().expect("resume should complete");
                }
                State::Destroy => {
                    // Drop the machine
                    let _ = guard.machine.take().unwrap();

                    // Abort any pending serial connection
                    inner.com1_sock.shutdown();

                    // Clean up the inventory as well
                    guard.inventory.destroy();

                    // Communicate that destruction is complete
                    slog::info!(&log, "Instance destroyed");
                    guard.state = State::Destroy;
                    inner.cv.notify_all();
                    return;
                }
            }
            guard.state = next_state;
            cur_ev = resid_ev;
        }
    }

    fn wait_destroyed(&self) -> ExitCode {
        let guard = self.0.state.lock().unwrap();
        let mut guard = self
            .0
            .cv
            .wait_while(guard, |g| !matches!(g.state, State::Destroy))
            .unwrap();
        ExitCode::from(guard.exit_code.take().unwrap_or(0))
    }

    fn vcpu_loop(
        inner: Arc<InstInner>,
        vcpu: &Vcpu,
        task: &propolis::tasks::TaskHdl,
        log: slog::Logger,
    ) {
        use propolis::exits::{SuspendDetail, VmExitKind};
        use propolis::tasks::Event;

        let mut entry = VmEntry::Run;
        let mut exit = VmExit::default();
        let mut local_gen = 0;
        loop {
            let mut exit_when_consistent = false;
            match task.pending_event() {
                Some(Event::Hold) => {
                    if !exit.kind.is_consistent() {
                        // Before the vCPU task can enter the held state, its
                        // associated in-kernel state must be driven to a point
                        // where it is consistent.
                        exit_when_consistent = true;
                    } else {
                        task.hold();

                        // Check if the instance was reinitialized while task was held.
                        let cur_gen = inner.boot_gen.load(Ordering::Acquire);
                        if local_gen != cur_gen {
                            // Reset occurred, discard any existing entry details.
                            entry = VmEntry::Run;
                            local_gen = cur_gen;
                        }
                        continue;
                    }
                }
                Some(Event::Exit) => {
                    return;
                }
                None => {}
            }

            exit = match vcpu.run(&entry, exit_when_consistent) {
                Err(e) => {
                    slog::error!(&log, "VM entry error {:?}", e);

                    inner.eq.push(
                        InstEvent::Halt,
                        EventCtx::Other(format!(
                            "error {:?} on vcpu {}",
                            e.raw_os_error().unwrap_or(0),
                            vcpu.id
                        )),
                    );
                    task.force_hold();

                    entry = VmEntry::Run;
                    continue;
                }
                Ok(exit) => exit,
            };

            entry = vcpu.process_vmexit(&exit).unwrap_or_else(|| {
                match exit.kind {
                    VmExitKind::Inout(pio) => {
                        slog::error!(
                            &log,
                            "Unhandled pio {:x?}", pio; "rip" => exit.rip
                        );
                        VmEntry::InoutFulfill(exits::InoutRes::emulate_failed(
                            &pio,
                        ))
                    }
                    VmExitKind::Mmio(mmio) => {
                        slog::error!(
                            &log,
                            "Unhandled mmio {:x?}", mmio; "rip" => exit.rip
                        );
                        VmEntry::MmioFulfill(exits::MmioRes::emulate_failed(
                            &mmio,
                        ))
                    }
                    VmExitKind::Rdmsr(msr) => {
                        slog::error!(
                            &log,
                            "Unhandled rdmsr {:#08x}", msr; "rip" => exit.rip
                        );
                        let _ = vcpu.set_reg(
                            bhyve_api::vm_reg_name::VM_REG_GUEST_RAX,
                            0,
                        );
                        let _ = vcpu.set_reg(
                            bhyve_api::vm_reg_name::VM_REG_GUEST_RDX,
                            0,
                        );
                        VmEntry::Run
                    }
                    VmExitKind::Wrmsr(msr, val) => {
                        slog::error!(
                            &log,
                            "Unhandled wrmsr {:#08x} <- {:#08x}", msr, val;
                            "rip" => #%exit.rip
                        );
                        VmEntry::Run
                    }
                    VmExitKind::Suspended(SuspendDetail {
                        kind,
                        when: _when,
                    }) => {
                        match kind {
                            exits::Suspend::Halt | exits::Suspend::Reset => {
                                inner
                                    .eq
                                    .push(kind.into(), EventCtx::Vcpu(vcpu.id));
                            }
                            exits::Suspend::TripleFault(vcpuid) => {
                                if vcpuid.is_none_or(|id| id == vcpu.id) {
                                    inner.eq.push(
                                        kind.into(),
                                        EventCtx::Vcpu(vcpu.id),
                                    );
                                }
                            }
                        }
                        task.force_hold();

                        // The next entry is unimportant as we have queued a
                        // significant event and halted this vCPU task with the
                        // expectation that it will be acted upon soon.
                        VmEntry::Run
                    }
                    _ => {
                        slog::error!(
                            &log,
                            "Unhandled exit @rip:{:08x} {:?}",
                            exit.rip,
                            exit.kind
                        );
                        todo!()
                    }
                }
            });
        }
    }

    fn generate_pins(&self) -> (Arc<FuncPin>, Arc<FuncPin>) {
        let power_eq = self.0.eq.clone();
        let power_pin =
            propolis::intr_pins::FuncPin::new(Box::new(move |rising| {
                if rising {
                    power_eq.push(
                        InstEvent::Halt,
                        EventCtx::Pin("power pin".to_string()),
                    );
                }
            }));
        let reset_eq = self.0.eq.clone();
        let reset_pin =
            propolis::intr_pins::FuncPin::new(Box::new(move |rising| {
                if rising {
                    reset_eq.push(
                        InstEvent::Reset,
                        EventCtx::Pin("reset pin".to_string()),
                    );
                }
            }));
        (Arc::new(power_pin), Arc::new(reset_pin))
    }

    fn lock(&self) -> Option<MutexGuard<'_, InstState>> {
        let guard = self.0.state.lock().unwrap();
        // Make sure machine is still "live"
        guard.machine.as_ref()?;
        Some(guard)
    }
    fn eq(&self) -> Arc<EventQueue> {
        self.0.eq.clone()
    }
}

fn build_machine(
    log: &slog::Logger,
    name: &str,
    apic_id_layout: ApicIdLayout,
    lowmem: usize,
    highmem: usize,
    use_reservoir: bool,
    hv_interface: &config::HypervisorInterface,
) -> Result<propolis::Machine> {
    let mut builder = Builder::new(
        name,
        propolis::vmm::CreateOpts {
            force: true,
            use_reservoir,
            ..Default::default()
        },
    )?
    .apic_id_layout(apic_id_layout)?
    .add_mem_region(0, lowmem, "lowmem")?
    .add_rom_region(0x1_0000_0000 - MAX_ROM_SIZE, MAX_ROM_SIZE, "bootrom")?
    .add_mmio_region(0xc000_0000, 0x2000_0000, "dev32")?
    .add_mmio_region(0xe000_0000, 0x1000_0000, "pcicfg")?;

    let highmem_start = 0x1_0000_0000;
    if highmem > 0 {
        builder = builder.add_mem_region(highmem_start, highmem, "highmem")?;
    }

    let dev64_start = highmem_start + highmem;
    builder = builder.add_mmio_region(
        dev64_start,
        vmm::MAX_PHYSMEM - dev64_start,
        "dev64",
    )?;

    let hv = match hv_interface {
        config::HypervisorInterface::Bhyve { ext_msi_dest_id } => {
            let feats = bhyve::Features { ext_msi_dest_id: *ext_msi_dest_id };
            Arc::new(bhyve::BhyveGuestInterface::with_features(feats)?)
                as Arc<dyn Enlightenment>
        }
        config::HypervisorInterface::HyperV {
            reference_tsc,
            extended_ioapic_rte,
        } => {
            let hv_feats = hyperv::Features {
                reference_tsc: *reference_tsc,
                extended_ioapic_rte: *extended_ioapic_rte,
            };
            Arc::new(hyperv::HyperV::new(log, hv_feats)?)
                as Arc<dyn Enlightenment>
        }
    };
    builder = builder.guest_hypervisor_interface(hv);

    builder.finalize()
}

fn open_bootrom(path: &str) -> Result<(File, usize)> {
    let fp = File::open(path)?;
    let len = fp.metadata()?.len();
    if len & PAGE_OFFSET != 0 {
        Err(Error::new(
            ErrorKind::InvalidData,
            format!(
                "rom {} length {:x} not aligned to {:x}",
                path,
                len,
                PAGE_OFFSET + 1
            ),
        ))
    } else {
        Ok((fp, len as usize))
    }
}

fn build_log(level: slog::Level) -> slog::Logger {
    let main_drain = if std::io::stdout().is_terminal() {
        let decorator = slog_term::TermDecorator::new().build();
        let drain = slog_term::CompactFormat::new(decorator).build().fuse();
        slog_async::Async::new(drain)
            .overflow_strategy(slog_async::OverflowStrategy::Block)
            .build_no_guard()
    } else {
        let drain =
            slog_bunyan::with_name("propolis-standalone", std::io::stdout())
                .build()
                .fuse();
        slog_async::Async::new(drain)
            .overflow_strategy(slog_async::OverflowStrategy::Block)
            .build_no_guard()
    };

    let (dtrace_drain, probe_reg) = slog_dtrace::Dtrace::new();

    let filtered_main = slog::LevelFilter::new(main_drain, level);

    let log = slog::Logger::root(
        slog::Duplicate::new(filtered_main.fuse(), dtrace_drain.fuse()).fuse(),
        o!(),
    );

    if let slog_dtrace::ProbeRegistration::Failed(err) = probe_reg {
        slog::error!(&log, "Error registering slog-dtrace probes: {:?}", err);
    }

    log
}

fn populate_rom(
    machine: &Machine,
    region_name: &str,
    fp: &File,
    len: usize,
) -> std::io::Result<()> {
    let mem = machine.acc_mem.access().unwrap();
    let mapping = mem.direct_writable_region_by_name(region_name)?;

    if mapping.len() < len {
        return Err(Error::new(ErrorKind::InvalidData, "rom too long"));
    }

    let offset = mapping.len() - len;
    let submapping = mapping.subregion(offset, len).unwrap();
    if submapping.pread(fp, len, 0)? != len {
        // TODO: Handle short read
        return Err(Error::new(ErrorKind::InvalidData, "short read"));
    }
    Ok(())
}

struct SmbiosParams {
    memory_size: usize,
    rom_size: usize,
    rom_version: String,
    packages: Vec<propolis::topology::Package>,
    hardware_thread: bool,
    cpuid_ident: Option<CpuidValues>,
    cpuid_procname: Option<[CpuidValues; 3]>,
}
fn generate_smbios(params: SmbiosParams) -> anyhow::Result<smbios::TableBytes> {
    use smbios::table::{type0, type1, type16, type4};
    let bios_version = params
        .rom_version
        .try_into()
        .expect("bootrom version string doesn't contain NUL bytes");
    let smb_type0 = smbios::table::Type0 {
        vendor: "Oxide".try_into().unwrap(),
        bios_version,
        bios_release_date: "Bureaucracy 41, 3186 YOLD".try_into().unwrap(),
        bios_rom_size: ((params.rom_size / (64 * 1024)) - 1) as u8,
        bios_characteristics: type0::BiosCharacteristics::UNSUPPORTED,
        bios_ext_characteristics: type0::BiosExtCharacteristics::ACPI
            | type0::BiosExtCharacteristics::UEFI
            | type0::BiosExtCharacteristics::IS_VM,
        ..Default::default()
    };

    let smb_type1 = smbios::table::Type1 {
        manufacturer: "Oxide".try_into().unwrap(),
        product_name: "OxVM".try_into().unwrap(),
        wake_up_type: type1::WakeUpType::PowerSwitch,
        ..Default::default()
    };

    let cpuid_vendor = cpuid_utils::host::query(CpuidIdent::leaf(0));
    let cpuid_ident = params
        .cpuid_ident
        .unwrap_or_else(|| cpuid_utils::host::query(CpuidIdent::leaf(1)));
    let family = match cpuid_ident.eax & 0xf00 {
        // If family ID is 0xf, extended family is added to it
        0xf00 => ((cpuid_ident.eax >> 20) & 0xff) + 0xf,
        // ... otherwise base family ID is used
        base => base >> 8,
    };

    let vendor = CpuidVendor::try_from(cpuid_vendor);
    let proc_manufacturer: smbios::SmbString = match vendor {
        Ok(CpuidVendor::Intel) => "Intel",
        Ok(CpuidVendor::Amd) => "Advanced Micro Devices, Inc.",
        _ => "",
    }
    .try_into()
    .unwrap();
    let proc_family = match (vendor, family) {
        // Zen
        (Ok(CpuidVendor::Amd), family) if family >= 0x17 => 0x6b,
        //unknown
        _ => 0x2,
    };
    let proc_id =
        u64::from(cpuid_ident.eax) | (u64::from(cpuid_ident.edx) << 32);
    let procname_entries = params.cpuid_procname.or_else(|| {
        if cpuid_utils::host::query(CpuidIdent::leaf(0x8000_0000)).eax
            >= 0x8000_0004
        {
            Some([
                cpuid_utils::host::query(CpuidIdent::leaf(0x8000_0002)),
                cpuid_utils::host::query(CpuidIdent::leaf(0x8000_0003)),
                cpuid_utils::host::query(CpuidIdent::leaf(0x8000_0004)),
            ])
        } else {
            None
        }
    });
    let proc_version = procname_entries
        .and_then(|e| cpuid::parse_brand_string(e).ok())
        .unwrap_or("".to_string());

    let proc_version: smbios::SmbString =
        proc_version.as_str().try_into().unwrap_or_default();
    let mut proc_characteristics =
        type4::Characteristics::IS_64_BIT | type4::Characteristics::MULTI_CORE;
    if params.hardware_thread {
        proc_characteristics |= type4::Characteristics::HARDWARE_THREAD;
    }

    // One Type 4 table per package.
    let mut smb_type4s = Vec::new();
    for package in &params.packages {
        let core_count = package.num_cores;
        let thread_count = package.num_vcpus;
        smb_type4s.push(smbios::table::Type4 {
            proc_type: type4::ProcType::Central,
            proc_family,
            proc_manufacturer: proc_manufacturer.clone(),
            proc_id,
            proc_version: proc_version.clone(),
            status: type4::ProcStatus::Enabled,
            // "Processor Upgrade" of 2 means "Unknown" as in "Unknown upgrade
            // method". This is somewhat more appropriate than any other
            // value, which all suggest a socket is involved.
            proc_upgrade: 0x2,
            core_count,
            core_enabled: core_count,
            thread_count,
            proc_characteristics,
            ..Default::default()
        });
    }

    let mut smb_type16 = smbios::table::Type16 {
        location: type16::Location::SystemBoard,
        array_use: type16::ArrayUse::System,
        error_correction: type16::ErrorCorrection::Unknown,
        num_mem_devices: 1,
        ..Default::default()
    };
    smb_type16.set_max_capacity(params.memory_size);
    let phys_mem_array_handle = 0x1600.into();

    let mut smb_type17 = smbios::table::Type17 {
        phys_mem_array_handle,
        // Unknown
        form_factor: 0x2,
        // Unknown
        memory_type: 0x2,
        ..Default::default()
    };
    smb_type17.set_size(Some(params.memory_size));

    let smb_type32 = smbios::table::Type32::default();

    let mut smb_tables = smbios::Tables::new(0x7f00.into());
    smb_tables.add(0x0000.into(), &smb_type0).unwrap();
    smb_tables.add(0x0100.into(), &smb_type1).unwrap();
    for (i, smb_type4) in smb_type4s.iter().enumerate() {
        // Handles 0x0300..0x0400 are reserved for the Type 4 tables.
        let handle = u16::try_from(0x0300 + i)
            .ok()
            .filter(|handle| *handle < 0x0400)
            .context("more sockets than SMBIOS Type 4 handles")?;
        smb_tables.add(handle.into(), smb_type4).unwrap();
    }
    smb_tables.add(phys_mem_array_handle, &smb_type16).unwrap();
    smb_tables.add(0x1700.into(), &smb_type17).unwrap();
    smb_tables.add(0x3200.into(), &smb_type32).unwrap();

    Ok(smb_tables.commit())
}

fn generate_e820(
    machine: &Machine,
    log: &slog::Logger,
) -> anyhow::Result<fwcfg::Entry> {
    slog::info!(log, "Generating E820 map for guest address space",);

    let mut e820_table = fwcfg::formats::E820Table::new();

    use propolis::vmm::MapType;

    for (addr, len, kind) in machine.map_physmem.mappings().into_iter() {
        let addr = addr.try_into().context("usize should fit into u64")?;
        let len = len.try_into().context("usize should fit into u64")?;
        match kind {
            MapType::Dram => {
                e820_table.add_mem(addr, len);
            }
            _ => {
                e820_table.add_reserved(addr, len);
            }
        }
    }

    Ok(e820_table.finish())
}

fn generate_bootorder(
    config: &config::Config,
    log: &slog::Logger,
) -> anyhow::Result<Option<fwcfg::Entry>> {
    let Some(names) = config.main.boot_order.as_ref() else {
        return Ok(None);
    };

    slog::info!(
        log,
        "Bootorder declared as {:?}",
        config.main.boot_order.as_ref()
    );

    let mut order = fwcfg::formats::BootOrder::new();
    for name in names.iter() {
        let dev = config
            .devices
            .get(name)
            .ok_or(anyhow::anyhow!("Could not find device: {name}"))?;

        let get_pci_path = || {
            dev.options
                .get("pci-path")
                .and_then(|v| v.as_str())
                .and_then(config::parse_bdf)
                .expect("PCI device has valid BDF")
        };

        match dev.driver.as_str() {
            "pci-virtio-block" => {
                order.add_disk(get_pci_path().location);
            }
            "pci-nvme" => {
                order.add_nvme(get_pci_path().location, 0);
            }
            driver if driver.starts_with("pci-") => {
                order.add_pci(get_pci_path().location, "device");
            }
            dev => {
                anyhow::bail!(
                    "Boot device '{name}' is unsupported device type: {dev}"
                );
            }
        }
    }
    Ok(Some(order.finish()))
}

fn generate_acpi_tables(
    acpi_variant: acpi::AcpiVariant,
    vcpu_ids: &[u32],
    lowmem: usize,
    inventory: &Inventory,
    device_metadata: &DeviceMetadataMap,
    log: &slog::Logger,
) -> anyhow::Result<fwcfg::formats::AcpiTables> {
    slog::info!(log, "Generating ACPI tables with variant {:?}", acpi_variant);

    let generators: Vec<_> = inventory
        .devs
        .values()
        .filter_map(|dev| dev.as_dsdt_generator())
        .collect();

    // The values for pci_window_32 and pci_window_64 are set based on the
    // original EDK2 ACPI tables, and currently don't exactly match the
    // ranges defined in build_machined().
    //
    // Propolis doesn't verify if an MMIO operation happens in an address
    // reserved for MMIO, so this doesn't cause problems for now, but the
    // PCI windows should be updated to match what's reserved in
    // build_machine().
    let pci_window_32 =
        fwcfg::formats::PciWindow::new(lowmem as u64, PCI_MMIO32_END as u64)
            .context("invalid PCI window range")?;

    let config = &fwcfg::formats::AcpiConfig {
        acpi_variant,
        vcpu_ids,
        pci_window_32,
        pci_window_64: fwcfg::formats::PciWindow::empty(),
        dsdt_generators: &generators,
        device_metadata,
    };
    let acpi_tables = fwcfg::formats::AcpiTablesBuilder::new(config);

    Ok(acpi_tables.build())
}

fn setup_instance(
    config: config::Config,
    from_restore: bool,
    log: &slog::Logger,
) -> anyhow::Result<(Instance, Arc<UDSock>)> {
    let vm_name = &config.main.name;
    let cpus =
        NonZeroU16::new(config.main.cpus).context("`cpus` must be non-zero")?;

    // The topology is a named preset or an explicit table. `None` is the
    // legacy preset.
    let topo = match &config.main.cpu_topology {
        None
        | Some(config::CpuTopology::Preset(
            config::CpuTopologyPreset::SingleSocket,
        )) => Some(config::ExplicitCpuTopology::default()),
        Some(config::CpuTopology::Preset(
            config::CpuTopologyPreset::LegacySingleThreadSockets,
        )) => None,
        Some(config::CpuTopology::Explicit(topo)) => Some(topo.clone()),
    };
    let legacy = topo.is_none();

    let apic_id_layout = match topo {
        None => {
            // Match propolis-server's legacy topology: every vCPU a
            // single-thread core, one L3 shared by all of them, and L1/L2
            // reported as shared by two threads.
            ApicIdLayout::contiguous(cpus, Smt::Disabled)
                .with_max_vcpus_sharing_l3(cpus)
                .with_vcpus_sharing_l1l2(NonZeroU16::new(2).unwrap())
        }
        Some(topo) => {
            let sockets = topo.sockets;
            if !cpus.get().is_multiple_of(sockets.get()) {
                anyhow::bail!(
                    "{cpus} vCPUs do not divide evenly into {sockets} sockets"
                );
            }

            let vcpus_per_socket = NonZeroU16::new(cpus.get() / sockets.get())
                .expect("cpus is a non-zero multiple of sockets");

            let smt = if topo.smt { Smt::Enabled } else { Smt::Disabled };

            // A socket is a power-of-two range of APIC IDs, so contiguous IDs
            // only form power-of-two sockets, while gaps in `vcpu_ids` allow
            // other sizes (e.g., two sockets of 12 as 0-11 and 16-27).
            let layout = match &topo.vcpu_ids {
                Some(ids) => {
                    if ids.len() != usize::from(cpus.get()) {
                        anyhow::bail!(
                            "vcpu_ids has {} entries but cpus is {cpus}",
                            ids.len()
                        );
                    }
                    ApicIdLayout::from_ids_multi(
                        ids.iter().copied(),
                        smt,
                        sockets,
                    )
                    .context("invalid vcpu_ids")?
                }
                None => {
                    ApicIdLayout::from_ids_multi(0..cpus.get(), smt, sockets)
                        .context("invalid cpu_topology")?
                }
            };

            // The split must come out even.
            let packages = layout.packages();
            if packages
                .iter()
                .any(|package| package.num_vcpus != vcpus_per_socket.get())
            {
                anyhow::bail!(
                    "vCPU IDs do not form {sockets} sockets of \
                     {vcpus_per_socket} vCPUs, but sockets of {:?}.",
                    packages
                        .iter()
                        .map(|package| package.num_vcpus)
                        .collect::<Vec<_>>()
                );
            }

            match topo.max_vcpus_sharing_l3 {
                Some(max) => layout.with_max_vcpus_sharing_l3(max),
                None => layout,
            }
        }
    };

    let memsize: usize = config.main.memory * MB;
    let lowmem = memsize.min(3 * GB);
    let highmem = memsize.saturating_sub(3 * GB);

    let use_reservoir = config.main.use_reservoir.unwrap_or(false);
    if use_reservoir {
        // Do a quick check of the reservoir size if asked to use it
        //
        // The actual VM create can TOCTOU race, but we can at least raise the
        // issue nicely if things are way off.
        let ctl = propolis::bhyve_api::VmmCtlFd::open()?;
        let resv_info = ctl.reservoir_query()?;
        if resv_info.vrq_free_sz < memsize {
            slog::warn!(
                log,
                "Reservoir lacks free capacity ({}MiB < {}MiB)",
                resv_info.vrq_free_sz / MB,
                memsize / MB
            );
        }
    }

    slog::info!(log, "Creating VM with {} vCPUs, {} lowmem, {} highmem",
        cpus, lowmem, highmem; "apic_id_layout" => ?apic_id_layout);
    let machine = build_machine(
        log,
        vm_name,
        apic_id_layout,
        lowmem,
        highmem,
        use_reservoir,
        &config.main.hv_interface,
    )
    .context("Failed to create VM Machine")?;
    let com1_sock =
        UDSock::bind(Path::new("./ttya")).context("Cannot open UD socket")?;
    let inst = Instance::new(
        machine,
        config.clone(),
        from_restore,
        log.clone(),
        com1_sock.clone(),
    );
    let mut device_metadata = DeviceMetadataMap::new();
    slog::info!(log, "VM created"; "name" => vm_name);

    let (romfp, rom_len) =
        open_bootrom(&config.main.bootrom).context("Cannot open bootrom")?;

    // Get necessary access to innards, now that it is nestled in `Instance`
    let mut inst_guard = inst.lock().unwrap();
    // Split borrows require this dance
    let guard = &mut *inst_guard;
    let machine = guard.machine.as_ref().unwrap();
    let hdl = machine.hdl.clone();

    populate_rom(machine, "bootrom", &romfp, rom_len)?;
    drop(romfp);

    // Add vCPUs to inventory, since they count as devices
    for vcpu in machine.vcpus() {
        guard.inventory.register_instance(vcpu, &vcpu.id.to_string())
    }

    let (power_pin, reset_pin) = inst.generate_pins();
    let pci_topo =
        propolis::hw::pci::topology::Builder::new().finish(machine)?.topology;

    let chipset_hb = i440fx::I440FxHostBridge::create(
        pci_topo,
        i440fx::Opts {
            power_pin: Some(power_pin),
            reset_pin: Some(reset_pin),
            ..Default::default()
        },
    );
    let chipset_lpc = i440fx::Piix3Lpc::create(machine.hdl.clone());
    let chipset_pm = i440fx::Piix3PM::create(
        machine.hdl.clone(),
        chipset_hb.power_pin(),
        chipset_lpc.sci_pin(),
        log.new(slog::o!("device" => "piix3pm")),
    );

    let chipset_pci_attach = |bdf, pcidev| {
        chipset_hb.pci_attach(bdf, pcidev, chipset_lpc.route_lintr(bdf));
    };

    chipset_pci_attach(i440fx::DEFAULT_HB_BDF, chipset_hb.clone());
    chipset_pci_attach(i440fx::DEFAULT_LPC_BDF, chipset_lpc.clone());
    chipset_pci_attach(i440fx::DEFAULT_PM_BDF, chipset_pm.clone());

    chipset_hb.attach(machine);
    chipset_lpc.attach(&machine.bus_pio);
    chipset_pm.attach(&machine.bus_pio);

    guard.inventory.register(&chipset_hb);
    guard.inventory.register(&chipset_lpc);
    guard.inventory.register(&chipset_pm);

    // RTC: populate time and CMOS
    let rtc = chipset_lpc.rtc.as_ref();
    rtc.memsize_to_nvram(lowmem as u32, highmem as u64)?;
    rtc.set_time(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time precedes UNIX epoch"),
    )?;

    // HPET
    let hpet = propolis::hw::bhyve::BhyveHpet::create(hdl.clone());
    guard.inventory.register(&hpet);

    // UARTs
    let com1 = LpcUart::new(chipset_lpc.irq_pin(ibmpc::IRQ_COM1).unwrap());
    let com2 = LpcUart::new(chipset_lpc.irq_pin(ibmpc::IRQ_COM2).unwrap());
    let com3 = LpcUart::new(chipset_lpc.irq_pin(ibmpc::IRQ_COM3).unwrap());
    let com4 = LpcUart::new(chipset_lpc.irq_pin(ibmpc::IRQ_COM4).unwrap());

    com1_sock.spawn(
        Arc::clone(&com1) as Arc<dyn Sink>,
        Arc::clone(&com1) as Arc<dyn Source>,
    );
    com1.set_autodiscard(false);

    // XXX: plumb up com2-4, but until then, just auto-discard
    com2.set_autodiscard(true);
    com3.set_autodiscard(true);
    com4.set_autodiscard(true);

    let pio = &machine.bus_pio;
    com1.attach(pio, ibmpc::PORT_COM1);
    com2.attach(pio, ibmpc::PORT_COM2);
    com3.attach(pio, ibmpc::PORT_COM3);
    com4.attach(pio, ibmpc::PORT_COM4);
    guard.inventory.register_instance(&com1, "com1");
    device_metadata.insert(
        &com1,
        Box::new(LpcUartMetadata::new(1, ibmpc::PORT_COM1, ibmpc::IRQ_COM1)),
    );
    guard.inventory.register_instance(&com2, "com2");
    device_metadata.insert(
        &com2,
        Box::new(LpcUartMetadata::new(2, ibmpc::PORT_COM2, ibmpc::IRQ_COM2)),
    );
    guard.inventory.register_instance(&com3, "com3");
    device_metadata.insert(
        &com3,
        Box::new(LpcUartMetadata::new(3, ibmpc::PORT_COM3, ibmpc::IRQ_COM3)),
    );
    guard.inventory.register_instance(&com4, "com4");
    device_metadata.insert(
        &com4,
        Box::new(LpcUartMetadata::new(4, ibmpc::PORT_COM4, ibmpc::IRQ_COM4)),
    );

    // PS/2
    let ps2_ctrl = PS2Ctrl::create();
    ps2_ctrl.attach(
        pio,
        chipset_lpc.irq_pin(ibmpc::IRQ_PS2_PRI).unwrap(),
        chipset_lpc.irq_pin(ibmpc::IRQ_PS2_AUX).unwrap(),
        chipset_hb.reset_pin(),
    );
    guard.inventory.register(&ps2_ctrl);

    let debug_file = std::fs::File::create("debug.out")?;
    let debug_out = chardev::BlockingFileOutput::new(debug_file);
    let debug_device = hw::qemu::debug::QemuDebugPort::create(pio);
    debug_out.attach(Arc::clone(&debug_device) as Arc<dyn BlockingSource>);
    guard.inventory.register(&debug_device);

    for (name, dev) in config.devices.iter() {
        let driver = &dev.driver as &str;
        slog::debug!(log, "creating device"; "name" => ?name, "driver" => %driver);

        let bdf = if driver.starts_with("pci-") {
            config::parse_bdf(
                dev.options.get("pci-path").unwrap().as_str().unwrap(),
            )
        } else {
            None
        };
        let mut create_device = || -> anyhow::Result<()> {
            match driver {
                "pci-virtio-block" => {
                    let (backend, name) =
                        config::block_backend(&config, dev, log);
                    let bdf = bdf.unwrap();

                    let vioblk = hw::virtio::PciVirtioBlock::new(0x100);

                    guard
                        .inventory
                        .register_instance(&vioblk, &bdf.to_string());
                    guard.inventory.register_block(&backend, name);

                    block::attach(&vioblk.block_attach, backend.attachment())
                        .unwrap();
                    chipset_pci_attach(bdf, vioblk);
                }
                "pci-virtio-viona" => {
                    let vnic_name =
                        dev.options.get("vnic").unwrap().as_str().unwrap();
                    let rxqsz = match dev.options.get("rx-queue-size") {
                        Some(toml::Value::Integer(v)) => {
                            hw::virtio::VqSize::new(u16::try_from(*v).unwrap())
                        }
                        _ => hw::virtio::viona::RX_QUEUE_SIZE,
                    };
                    let txqsz = match dev.options.get("tx-queue-size") {
                        Some(toml::Value::Integer(v)) => {
                            hw::virtio::VqSize::new(u16::try_from(*v).unwrap())
                        }
                        _ => hw::virtio::viona::TX_QUEUE_SIZE,
                    };
                    let bdf = bdf.unwrap();

                    let viona_params =
                        config::VionaDeviceParams::from_opts(&dev.options)
                            .expect("viona params are valid");

                    // The viona_params here (currently just copy_data and
                    // header_pad) require `viona::ApiVersion::V3`, below
                    // Propolis' minimum of V6, so we can always set them.
                    let viona =
                        hw::virtio::PciVirtioViona::new_with_queue_sizes(
                            vnic_name,
                            rxqsz,
                            txqsz,
                            hw::virtio::viona::CTL_QUEUE_SIZE,
                            &hdl,
                            viona_params,
                        )?;
                    guard.inventory.register_instance(&viona, &bdf.to_string());
                    chipset_pci_attach(bdf, viona);
                }
                "pci-nvme" => {
                    let (backend, name) =
                        config::block_backend(&config, dev, log);
                    let bdf = bdf.unwrap();

                    let dev_serial = dev
                        .options
                        .get("block_dev")
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_string();
                    let log =
                        log.new(slog::o!("dev" => format!("nvme-{}", name)));
                    let has_write_cache = dev
                        .options
                        .get("has_write_cache")
                        .map(|v| v.as_bool().unwrap())
                        .unwrap_or(false);
                    // Limit data transfers to 1MiB (2^8 * 4k) in size
                    let mdts = Some(8);

                    let mut serial_number = [0u8; 20];
                    let sz = dev_serial.len().min(20);
                    serial_number[..sz]
                        .clone_from_slice(&dev_serial.as_bytes()[..sz]);

                    let nvme = hw::nvme::PciNvme::create(
                        &serial_number,
                        mdts,
                        has_write_cache,
                        log,
                    );

                    guard.inventory.register_instance(&nvme, &bdf.to_string());
                    guard.inventory.register_block(&backend, name);

                    block::attach(&nvme.block_attach, backend.attachment())
                        .unwrap();
                    chipset_pci_attach(bdf, nvme);
                }
                qemu::pvpanic::DEVICE_NAME => {
                    let enable_isa = dev
                        .options
                        .get("enable_isa")
                        .and_then(|opt| opt.as_bool())
                        .unwrap_or(false);
                    if enable_isa {
                        let pvpanic = QemuPvpanic::create(
                            log.new(slog::o!("dev" => "pvpanic")),
                        );
                        pvpanic.attach_pio(pio);
                        guard.inventory.register(&pvpanic);
                    }
                }
                "pci-virtio-socket" => {
                    let config = config::VsockDevice::from_opts(&dev.options)?;
                    let bdf = bdf.unwrap();
                    let guest_cid = GuestCid::try_from(config.guest_cid)
                        .context("guest cid")?;
                    let vsock = hw::virtio::PciVirtioSock::new(
                        512,
                        guest_cid,
                        log.new(slog::o!("dev" => "vsock")),
                        config.port_mappings,
                    );
                    guard.inventory.register(&vsock);
                    chipset_pci_attach(bdf, vsock);
                }
                _ => {
                    slog::error!(log, "unrecognized driver {driver}"; "name" => name);
                    return Err(Error::other("Unrecognized driver").into());
                }
            };
            Ok(())
        };
        create_device().with_context(|| {
            format!("Failed to create {driver} device '{name}'")
        })?;
    }

    let fwcfg = fwcfg::FwCfg::new();
    fwcfg
        .insert_legacy(
            fwcfg::LegacyId::SmpCpuCount,
            fwcfg::Entry::fixed_u32(u32::from(cpus.get())),
        )
        .unwrap();

    let ramfb =
        hw::qemu::ramfb::RamFb::create(log.new(slog::o!("dev" => "ramfb")));
    ramfb.attach(&machine.acc_mem);

    fwcfg
        .insert_named(
            hw::qemu::ramfb::RamFb::FWCFG_ENTRY_NAME,
            fwcfg::Entry::RamFb,
        )
        .unwrap();
    fwcfg.attach_ramfb(Some(ramfb.clone()));

    let cpuid_profile = config::parse_cpuid(&config)?;

    let cpuid_ident = cpuid_profile
        .as_ref()
        .and_then(|p| p.get(CpuidIdent::leaf(1)))
        .cloned();
    let cpuid_procname = cpuid_profile.as_ref().and_then(|p| {
        match (
            p.get(CpuidIdent::leaf(0x8000_0002)),
            p.get(CpuidIdent::leaf(0x8000_0003)),
            p.get(CpuidIdent::leaf(0x8000_0004)),
        ) {
            (Some(a), Some(b), Some(c)) => Some([*a, *b, *c]),
            _ => None,
        }
    });

    // generate SMBIOS data and expose via fw_cfg
    let smbios::TableBytes { entry_point, structure_table } =
        generate_smbios(SmbiosParams {
            memory_size: memsize,
            rom_size: rom_len,
            rom_version: config
                .main
                .bootrom_version
                .clone()
                .unwrap_or_else(|| "v0.0.1-alpha 1".to_string()),
            packages: machine.apic_id_layout().packages(),
            hardware_thread: machine.apic_id_layout().has_smt(),
            cpuid_ident,
            cpuid_procname,
        })
        .unwrap();
    fwcfg
        .insert_named(
            "etc/smbios/smbios-tables",
            fwcfg::Entry::Bytes(structure_table),
        )
        .unwrap();
    fwcfg
        .insert_named(
            "etc/smbios/smbios-anchor",
            fwcfg::Entry::Bytes(entry_point),
        )
        .unwrap();

    // It is "safe" to generate bootorder (if requested) now, given that PCI
    // device configuration has been validated by preceding logic
    if let Some(boot_config) = generate_bootorder(&config, log)
        .context("Failed to generate boot order")?
    {
        fwcfg.insert_named("bootorder", boot_config).unwrap();
    }
    let e820_entry = generate_e820(machine, log).expect("can build E820 table");
    fwcfg.insert_named("etc/e820", e820_entry).unwrap();

    let acpi_entries = generate_acpi_tables(
        config.main.acpi_variant,
        &machine
            .apic_id_layout()
            .vcpu_ids()
            .map(VcpuId::apic_id)
            .collect::<Vec<_>>(),
        lowmem,
        &guard.inventory,
        &device_metadata,
        log,
    )
    .expect("can build ACPI tables");
    fwcfg
        .insert_named("etc/acpi/tables", acpi_entries.tables)
        .context("Failed to insert ACPI tables")?;
    fwcfg
        .insert_named("etc/acpi/rsdp", acpi_entries.rsdp)
        .context("Failed to insert ACPI RSDP")?;
    fwcfg
        .insert_named("etc/table-loader", acpi_entries.table_loader)
        .context("Failed to insert ACPI table-loader")?;

    fwcfg.attach(pio, &machine.acc_mem);

    guard.inventory.register(&fwcfg);
    guard.inventory.register(&ramfb);

    let mut base_profile = match cpuid_profile {
        Some(profile) => profile,
        None => {
            // If the config has provided no CPUID configuration, collect the
            // default leaves from a bhyve guest and use that. We must collect
            // this now, because we'll add hypervisor interface leaves and
            // specialize for each vCPU below.
            cpuid_utils::host::query_complete(
                cpuid_utils::host::CpuidSource::BhyveDefault,
            )
            .context("failed to query host cpuid")?
        }
    };
    machine
        .guest_hv_interface
        .add_cpuid(&mut base_profile)
        .context("failed to add hypervisor cpuid leaves")?;

    let layout = machine.apic_id_layout();
    let specializer = if legacy {
        // Mirror propolis-server's legacy topology leaf actions. Guests end
        // up seeing vCPU-many single-thread sockets: leaf B and 8000_001E are
        // cleared, and leaf 8000_0008 has its NC and ApicIdSize zeroed, as
        // the server's profiles have them.
        use cpuid::TopoKind;
        propolis::cpuid::Specializer::new()
            .clear_cpu_topo(
                [
                    TopoKind::StdB,
                    TopoKind::Std1F,
                    TopoKind::Ext8,
                    TopoKind::Ext1E,
                ]
                .into_iter(),
            )
            .with_cpu_topo(
                [TopoKind::Std1, TopoKind::Std4, TopoKind::Ext1D].into_iter(),
            )
    } else {
        propolis::cpuid::Specializer::new()
            .clear_cpu_topo(cpuid::TopoKind::iter())
            .with_cpu_topo(cpuid::TopoKind::supported())
    };
    for vcpu in machine.vcpus() {
        let vcpu_profile = specializer
            .execute(base_profile.clone(), layout, vcpu.id)
            .context("failed to specialize cpuid profile")?;

        vcpu.set_cpuid(vcpu_profile)?;
        vcpu.set_default_capabs()?;
    }
    drop(inst_guard);

    Ok((inst, com1_sock))
}

/// Check bhyve and viona API versions, squawking if they do not meet
/// expectations, but ultimately still allowing forward progress since
/// propolis-standalone lives in the Thunderdome.
fn api_version_checks(log: &slog::Logger) -> std::io::Result<()> {
    use api_version::{Error, VersionCheckError};
    match api_version::check() {
        Err(VersionCheckError { component: _, path, err: Error::Io(e) }) => {
            if e.kind() == ErrorKind::NotFound {
                slog::error!(log, "Failed to open {}", path);
            }

            // IO errors _are_ fatal
            Err(e)
        }
        Err(VersionCheckError {
            component,
            err: source @ Error::TooLow { .. },
            path: _,
        }) => {
            // Make noise about version mismatch, but soldier on and let the
            // user decide if they want to quit
            slog::error!(log, "{component}: {source}");
            Ok(())
        }
        Ok(_) => Ok(()),
    }
}

#[derive(clap::Parser)]
#[clap(version = propolis::version())]
/// Propolis command-line frontend for running a VM.
struct Args {
    /// Either the VM config file or a previously captured snapshot image.
    #[clap(value_name = "CONFIG|SNAPSHOT", action)]
    target: String,

    /// Take a snapshot on Ctrl-C before exiting.
    #[clap(short, long, action)]
    snapshot: bool,

    /// Restore previously captured snapshot.
    #[clap(short, long, action)]
    restore: bool,

    /// Maximum log level filter.
    #[clap(
        long,
        env = "PROPOLIS_LOG",
        default_value_t = LogFilter(slog::Level::Info),
        ignore_case(true),
    )]
    log_level: LogFilter,
}

fn main() -> anyhow::Result<ExitCode> {
    let Args { target, snapshot, restore, log_level: LogFilter(log_level) } =
        Args::parse();

    // Ensure proper setup of USDT probes
    register_probes().context("Failed to setup USDT probes")?;

    let log = build_log(log_level);

    slog::info!(log, "Running {}", propolis::version());

    // Check that vmm and viona device version match what we expect
    api_version_checks(&log).context("API version checks")?;

    propolis::common::DISPLAY_GUEST_DATA
        .store(true, std::sync::atomic::Ordering::SeqCst);

    // Load/parse the config first, since it's required to size the tokio runtime
    // used to run the instance.
    let config = if restore {
        snapshot::restore_config(&target)
    } else {
        config::parse(&target)
    }?;

    // Create tokio runtime, we don't use the tokio::main macro
    // since we'll block in main when we call `Instance::wait_for_state`
    let rt_threads =
        MIN_RT_THREADS.max(BASE_RT_THREADS + config.main.cpus as usize);
    let rt = {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(rt_threads).thread_name("vmm-tokio");
        oxide_tokio_rt::build(&mut builder)?
    };
    let _rt_guard = rt.enter();

    // Create the VM afresh or restore it from a snapshot
    let (inst, com1_sock) = if restore {
        snapshot::restore(&target, config, &log)
    } else {
        setup_instance(config, false, &log)
    }?;

    // Register a Ctrl-C handler so we can snapshot before exiting if needed
    let ctrlc_eq = inst.eq();
    let signal_log = log.clone();
    let mut ctrlc_fired = false;
    ctrlc::set_handler(move || {
        if ctrlc_fired {
            return;
        } else {
            ctrlc_fired = true;
        }
        if snapshot {
            ctrlc_eq
                .push(InstEvent::ReqSave, EventCtx::User("Ctrl+C".to_string()));
        } else {
            slog::info!(signal_log, "Destroying instance...");
            ctrlc_eq
                .push(InstEvent::ReqHalt, EventCtx::User("Ctrl+C".to_string()));
        }
    })
    .context("Failed to register Ctrl-C signal handler.")?;

    // Wait until someone connects to ttya
    slog::info!(log, "Waiting for a connection to ttya");
    if com1_sock.wait_for_connect() {
        // Let the VM start and we're off to the races
        slog::info!(log, "Starting instance...");
        inst.eq().push(
            InstEvent::ReqStart,
            EventCtx::User("UDS connection".to_string()),
        );
    }

    // wait for instance to be destroyed
    Ok(inst.wait_destroyed())
}

/// Wrapper around `slog::Level` to implement `clap::ValueEnum`, so that this
/// type can be parsed from the command line.
#[derive(Clone, Debug)]
struct LogFilter(slog::Level);

impl clap::ValueEnum for LogFilter {
    fn value_variants<'a>() -> &'a [Self] {
        &[
            LogFilter(slog::Level::Critical),
            LogFilter(slog::Level::Error),
            LogFilter(slog::Level::Warning),
            LogFilter(slog::Level::Info),
            LogFilter(slog::Level::Debug),
            LogFilter(slog::Level::Trace),
        ]
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.0.as_str()))
    }
}

impl fmt::Display for LogFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
