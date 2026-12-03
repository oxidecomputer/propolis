// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::convert::TryInto;
use std::fs::File;
use std::num::{NonZeroU16, NonZeroUsize};
use std::os::unix::fs::FileTypeExt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::serial::Serial;
use crate::spec::{self, Spec, StorageBackend, StorageDevice};
use crate::stats::{
    track_network_interface_kstats, track_vcpu_kstats, BlockMetrics,
    VirtualDisk, VirtualMachine,
};
use crate::vm::{
    BlockBackendMap, CrucibleBackendMap, DeviceMap, NetworkInterfaceIds,
};
use anyhow::Context;
use cpuid_utils::CpuidValues;
use crucible_client_types::VolumeConstructionRequest;
pub use nexus_client::Client as NexusClient;
use oximeter::types::ProducerRegistry;
use oximeter_instruments::kstat::KstatSampler;
use propolis::attestation;
use propolis::attestation::server::AttestationServerConfig;
use propolis::attestation::server::AttestationSock;
use propolis::block;
use propolis::chardev::{self, BlockingSource, Source};
use propolis::common::{DeviceMetadataMap, Lifecycle, GB, MB, PAGE_SIZE};
use propolis::cpuid::TopoKind;
use propolis::enlightenment::Enlightenment;
use propolis::firmware::{acpi, smbios};
use propolis::hw::bhyve::BhyveHpet;
use propolis::hw::chipset::{i440fx, Chipset};
use propolis::hw::ibmpc;
use propolis::hw::pci;
use propolis::hw::pci::topology::PciTopologyError;
use propolis::hw::ps2::ctrl::PS2Ctrl;
use propolis::hw::qemu::pvpanic::QemuPvpanic;
use propolis::hw::qemu::{
    debug::QemuDebugPort,
    fwcfg::{self, Entry},
    ramfb,
};
use propolis::hw::uart::{LpcUart, LpcUartMetadata};
use propolis::hw::{nvme, virtio};
use propolis::intr_pins;
use propolis::vmm::{self, Builder, Machine};
use propolis::vsock::GuestCid;
use propolis_api_types::instance::InstanceProperties;
use propolis_api_types::instance_spec::components::board::TopoAction;
use propolis_api_types::instance_spec::components::board::TopoLeaves;
use propolis_api_types::instance_spec::components::devices::SerialPortNumber;
use propolis_api_types::instance_spec::{self, SpecKey};
use propolis_types::{CpuidIdent, CpuidVendor};
use slog::info;
use thiserror::Error;

// XXX: completely arb for now
const MAX_FILE_WORKERS: usize = 32;
const DEFAULT_WORKER_COUNT: usize = 8;

/// An error that can arise while initializing a new machine.
#[derive(Debug, Error)]
pub enum MachineInitError {
    /// Catch-all for `anyhow` errors.
    ///
    /// The machine initializer calls many bhyve functions that return a
    /// [`std::io::Error`]. Instead of forcing each such call site to define its
    /// own error type, this type allows callers to attach an
    /// [`anyhow::Context`] and convert it to this error variant without losing
    /// information about the interior I/O error.
    #[error(transparent)]
    GenericError(#[from] anyhow::Error),

    #[error("bootrom {path:?} length {length:x} not aligned to {align:x}")]
    BootromNotAligned { path: String, length: u64, align: u64 },

    #[error(
        "bootrom read truncated: expected {rom_len} bytes, read {nread} bytes"
    )]
    BootromReadTruncated { rom_len: usize, nread: usize },

    #[error(transparent)]
    PciTopologyError(#[from] PciTopologyError),

    #[error("failed to deserialize volume construction request")]
    VcrDeserializationFailed(#[from] serde_json::Error),

    #[error("failed to decode in-memory storage backend contents")]
    InMemoryBackendDecodeFailed(#[from] base64::DecodeError),

    #[error("multiple Crucible disks with backend ID {0}")]
    DuplicateCrucibleBackendId(SpecKey),

    #[error("boot order entry {0:?} does not refer to an attached disk")]
    BootOrderEntryWithoutDevice(SpecKey),

    #[error(
        "disk device {device_id:?} refers to a \
         non-existent block backend {backend_id:?}"
    )]
    DeviceWithoutBlockBackend { device_id: SpecKey, backend_id: SpecKey },

    #[error("boot entry {0:?} refers to a device on non-zero PCI bus {1}")]
    BootDeviceOnDownstreamPciBus(SpecKey, u8),

    #[error("failed to generate ACPI tables: {0}")]
    AcpiTableError(#[from] fwcfg::formats::AcpiTablesError),

    #[error("failed to insert {0} fwcfg entry")]
    FwcfgInsertFailed(&'static str, #[source] fwcfg::InsertError),

    #[error("failed to specialize CPUID for vcpu {0}")]
    CpuidSpecializationFailed(i32, #[source] propolis::cpuid::SpecializeError),

    #[error("failed to start attestation server")]
    AttestationServer(#[source] std::io::Error),

    #[error("unsupported VM configuration")]
    UnsupportedCpuConfig(&'static str),

    #[cfg(feature = "falcon")]
    #[error("softnpu p9 device missing")]
    SoftNpuP9Missing,
}

/// Arbitrary ROM limit for now
const MAX_ROM_SIZE: usize = 0x20_0000;

/// End address of the 32-bit PCI MMIO window.
///
// Value inherited from the original EDK2 static tables.
// https://github.com/oxidecomputer/edk2/blob/f33871f488bfbbc080e0f7e3881e04d0db0b6367/OvmfPkg/PlatformPei/Platform.c#L180-L192
//
// It should be updated to match the actual memory regions registered in the
// instance.
const PCI_MMIO32_END: usize = 0xfeef_ffff;

fn get_spec_guest_ram_limits(spec: &Spec) -> (usize, usize) {
    let memsize = spec.board.memory_mb as usize * MB;
    let lowmem = memsize.min(3 * GB);
    let highmem = memsize.saturating_sub(3 * GB);
    (lowmem, highmem)
}

#[derive(Debug)]
struct TopoActions {
    leaves_to_clear: Vec<TopoKind>,
    leaves_to_set: Vec<TopoKind>,
}

impl TopoActions {
    fn new() -> Self {
        Self { leaves_to_clear: Vec::new(), leaves_to_set: Vec::new() }
    }
    fn update(&mut self, action: TopoAction, leaf: TopoKind) {
        match action {
            TopoAction::Ignore => {}
            TopoAction::Clear => {
                self.leaves_to_clear.push(leaf);
            }
            TopoAction::Specialize => {
                self.leaves_to_clear.push(leaf);
                self.leaves_to_set.push(leaf);
            }
        }
    }
}

pub fn build_instance(
    name: &str,
    spec: &Spec,
    use_reservoir: bool,
    guest_hv_interface: Arc<dyn Enlightenment>,
    _log: slog::Logger,
) -> Result<Machine, MachineInitError> {
    let (lowmem, highmem) = get_spec_guest_ram_limits(spec);
    let create_opts = propolis::vmm::CreateOpts {
        force: true,
        use_reservoir,
        track_dirty: true,
    };

    let mut builder = Builder::new(name, create_opts)
        .context("failed to create kernel vmm builder")?
        .max_cpus(spec.board.cpus)
        .context("failed to set max cpus")?
        .guest_hypervisor_interface(guest_hv_interface)
        .add_mem_region(0, lowmem, "lowmem")
        .context("failed to add low memory region")?
        .add_rom_region(0x1_0000_0000 - MAX_ROM_SIZE, MAX_ROM_SIZE, "bootrom")
        .context("failed to add bootrom region")?
        .add_mmio_region(0xc000_0000_usize, 0x2000_0000_usize, "dev32")
        .context("failed to add low device MMIO region")?
        .add_mmio_region(0xe000_0000_usize, 0x1000_0000_usize, "pcicfg")
        .context("failed to add PCI config region")?;

    let highmem_start = 0x1_0000_0000;
    if highmem > 0 {
        builder = builder
            .add_mem_region(highmem_start, highmem, "highmem")
            .context("failed to add high memory region")?;
    }

    let dev64_start = highmem_start + highmem;
    builder = builder
        .add_mmio_region(dev64_start, vmm::MAX_PHYSMEM - dev64_start, "dev64")
        .context("failed to add high device MMIO region")?;

    Ok(builder.finalize().context("failed to finalize kernel vmm")?)
}

pub struct RegisteredChipset {
    chipset: Arc<dyn Chipset>,
    isa: Arc<i440fx::Piix3Lpc>,
    pm: Arc<i440fx::Piix3PM>,
}
impl RegisteredChipset {
    pub fn pci_attach(&self, bdf: pci::Bdf, dev: Arc<dyn pci::Endpoint>) {
        self.chipset.pci_attach(bdf, dev, self.isa.route_lintr(bdf));
    }
    pub fn irq_pin(&self, irq: u8) -> Option<Box<dyn intr_pins::IntrPin>> {
        self.isa.irq_pin(irq)
    }
    pub fn acpi_shutdown(&self) {
        self.pm.acpi_shutdown();
    }
    fn reset_pin(&self) -> Arc<dyn intr_pins::IntrPin> {
        self.chipset.reset_pin()
    }
}

struct StorageBackendInstance {
    be: Arc<dyn block::Backend>,
    crucible: Option<Arc<block::CrucibleBackend>>,
}

#[derive(Default)]
pub struct MachineInitializerState {
    rom_size_bytes: Option<usize>,
}

pub struct MachineInitializer<'a> {
    pub(crate) log: slog::Logger,
    pub(crate) machine: &'a Machine,
    pub(crate) devices: DeviceMap,
    pub(crate) device_metadata: DeviceMetadataMap,
    pub(crate) block_backends: BlockBackendMap,
    pub(crate) crucible_backends: CrucibleBackendMap,
    pub(crate) spec: &'a Spec,
    pub(crate) properties: &'a InstanceProperties,
    pub(crate) producer_registry: Option<ProducerRegistry>,
    pub(crate) state: MachineInitializerState,
    pub(crate) kstat_sampler: Option<KstatSampler>,
    pub(crate) stats_vm: crate::stats::VirtualMachine,
}

impl MachineInitializer<'_> {
    pub fn initialize_rom(
        &mut self,
        path: &std::path::Path,
    ) -> Result<(), MachineInitError> {
        fn open_bootrom(
            path: &std::path::Path,
        ) -> Result<(File, usize), MachineInitError> {
            let fp = File::open(path)
                .with_context(|| format!("failed to open bootrom {path:?}"))?;
            let len = fp
                .metadata()
                .with_context(|| {
                    format!("failed to query metadata for bootrom {path:?}")
                })?
                .len();
            if len % (PAGE_SIZE as u64) != 0 {
                Err(MachineInitError::BootromNotAligned {
                    path: path.to_string_lossy().to_string(),
                    length: len,
                    align: PAGE_SIZE as u64,
                })
            } else {
                Ok((fp, len as usize))
            }
        }

        let (romfp, rom_len) = open_bootrom(path)
            .unwrap_or_else(|e| panic!("Cannot open bootrom: {e}"));

        let mem = self.machine.acc_mem.access().unwrap();
        let mapping = mem
            .direct_writable_region_by_name("bootrom")
            .context("failed to map guest bootrom region")?;
        let offset = mapping.len() - rom_len;
        let submapping = mapping.subregion(offset, rom_len).unwrap();
        let nread =
            submapping.pread(&romfp, rom_len, 0).with_context(|| {
                format!(
                    "failed to read bootrom {path:?} into guest memory mapping"
                )
            })?;
        if nread != rom_len {
            return Err(MachineInitError::BootromReadTruncated {
                rom_len,
                nread,
            });
        }
        self.state.rom_size_bytes = Some(rom_len);
        Ok(())
    }

    pub fn initialize_rtc(
        &self,
        chipset: &RegisteredChipset,
    ) -> Result<(), MachineInitError> {
        let (lowmem, highmem) = get_spec_guest_ram_limits(self.spec);

        let rtc = chipset.isa.rtc.as_ref();
        rtc.memsize_to_nvram(lowmem as u32, highmem as u64)
            .context("failed to write guest memory size to RTC NVRAM")?;
        rtc.set_time(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time precedes UNIX epoch"),
        )
        .context("failed to set guest real-time clock")?;

        Ok(())
    }

    pub fn initialize_hpet(&mut self) {
        let hpet = BhyveHpet::create(self.machine.hdl.clone());
        self.devices
            .insert(SpecKey::Name(hpet.type_name().into()), hpet.clone());
    }

    pub fn initialize_chipset(
        &mut self,
        event_handler: &Arc<dyn super::vm::guest_event::ChipsetEventHandler>,
    ) -> Result<RegisteredChipset, MachineInitError> {
        let mut pci_builder = pci::topology::Builder::new();
        for bridge in self.spec.pci_pci_bridges.values() {
            let desc = pci::topology::BridgeDescription::new(
                pci::topology::LogicalBusId(bridge.downstream_bus),
                bridge.pci_path.into(),
            );
            pci_builder.add_bridge(desc)?;
        }
        let pci::topology::FinishedTopology { topology: pci_topology, bridges } =
            pci_builder.finish(self.machine)?;

        match self.spec.board.chipset {
            instance_spec::components::board::Chipset::I440Fx(i440fx) => {
                let power_ref = Arc::downgrade(event_handler);
                let reset_ref = Arc::downgrade(event_handler);
                let power_pin = Arc::new(propolis::intr_pins::FuncPin::new(
                    Box::new(move |rising| {
                        if rising {
                            if let Some(handler) = power_ref.upgrade() {
                                handler.chipset_halt();
                            }
                        }
                    }),
                ));
                let reset_pin = Arc::new(propolis::intr_pins::FuncPin::new(
                    Box::new(move |rising| {
                        if rising {
                            if let Some(handler) = reset_ref.upgrade() {
                                handler.chipset_reset();
                            }
                        }
                    }),
                ));

                let chipset_hb = i440fx::I440FxHostBridge::create(
                    pci_topology,
                    i440fx::Opts {
                        power_pin: Some(power_pin),
                        reset_pin: Some(reset_pin),
                        enable_pcie: i440fx.enable_pcie,
                    },
                );
                let chipset_lpc =
                    i440fx::Piix3Lpc::create(self.machine.hdl.clone());

                let chipset_pm = i440fx::Piix3PM::create(
                    self.machine.hdl.clone(),
                    chipset_hb.power_pin(),
                    chipset_lpc.sci_pin(),
                    self.log.new(slog::o!("device" => "piix3pm")),
                );

                let do_pci_attach = |bdf, dev: Arc<dyn pci::Endpoint>| {
                    chipset_hb.pci_attach(
                        bdf,
                        dev,
                        chipset_lpc.route_lintr(bdf),
                    );
                };

                // Attach chipset devices to PCI and buses
                do_pci_attach(i440fx::DEFAULT_HB_BDF, chipset_hb.clone());
                chipset_hb.attach(self.machine);

                do_pci_attach(i440fx::DEFAULT_LPC_BDF, chipset_lpc.clone());
                chipset_lpc.attach(&self.machine.bus_pio);

                do_pci_attach(i440fx::DEFAULT_PM_BDF, chipset_pm.clone());
                chipset_pm.attach(&self.machine.bus_pio);

                self.devices.insert(
                    SpecKey::Name(chipset_hb.type_name().into()),
                    chipset_hb.clone(),
                );
                self.devices.insert(
                    SpecKey::Name(chipset_lpc.type_name().into()),
                    chipset_lpc.clone(),
                );
                self.devices.insert(
                    SpecKey::Name(chipset_pm.type_name().into()),
                    chipset_pm.clone(),
                );

                // Record attachment for any bridges in PCI topology too
                for (bdf, bridge) in bridges {
                    let spec_element = self
                        .spec
                        .pci_pci_bridges
                        .iter()
                        .find(|(_, spec_bridge)| {
                            bdf == spec_bridge.pci_path.into()
                        })
                        .expect("all PCI bridges are in the topology");

                    self.devices.insert(spec_element.0.clone(), bridge);
                }

                Ok(RegisteredChipset {
                    chipset: chipset_hb,
                    isa: chipset_lpc,
                    pm: chipset_pm,
                })
            }
        }
    }

    pub fn initialize_uart(
        &mut self,
        chipset: &RegisteredChipset,
    ) -> Serial<LpcUart> {
        let mut com1 = None;
        for (name, desc) in self.spec.serial.iter() {
            if desc.device != spec::SerialPortDevice::Uart {
                continue;
            }

            let (num, irq, port) = match desc.num {
                SerialPortNumber::Com1 => {
                    (1, ibmpc::IRQ_COM1, ibmpc::PORT_COM1)
                }
                SerialPortNumber::Com2 => {
                    (2, ibmpc::IRQ_COM2, ibmpc::PORT_COM2)
                }
                SerialPortNumber::Com3 => {
                    (3, ibmpc::IRQ_COM3, ibmpc::PORT_COM3)
                }
                SerialPortNumber::Com4 => {
                    (4, ibmpc::IRQ_COM4, ibmpc::PORT_COM4)
                }
            };

            let dev = LpcUart::new(chipset.irq_pin(irq).unwrap());
            dev.set_autodiscard(true);
            LpcUart::attach(&dev, &self.machine.bus_pio, port);
            self.devices.insert(name.to_owned(), dev.clone());
            self.device_metadata
                .insert(&dev, Box::new(LpcUartMetadata::new(num, port, irq)));

            if desc.num == SerialPortNumber::Com1 {
                assert!(com1.is_none());
                com1 = Some(dev);
            }
        }

        let sink_size = NonZeroUsize::new(64).unwrap();
        let source_size = NonZeroUsize::new(1024).unwrap();
        Serial::new(com1.unwrap(), sink_size, source_size)
    }

    pub fn initialize_ps2(
        &mut self,
        chipset: &RegisteredChipset,
    ) -> Arc<PS2Ctrl> {
        let ps2_ctrl = PS2Ctrl::create();

        ps2_ctrl.attach(
            &self.machine.bus_pio,
            chipset.irq_pin(ibmpc::IRQ_PS2_PRI).unwrap(),
            chipset.irq_pin(ibmpc::IRQ_PS2_AUX).unwrap(),
            chipset.reset_pin(),
        );
        self.devices.insert(
            SpecKey::Name(ps2_ctrl.type_name().into()),
            ps2_ctrl.clone(),
        );

        ps2_ctrl
    }

    pub fn initialize_qemu_debug_port(
        &mut self,
    ) -> Result<(), MachineInitError> {
        let dbg = QemuDebugPort::create(&self.machine.bus_pio);
        let debug_file = std::fs::File::create("debug.out")
            .context("failed to create firmware debug port logfile")?;
        let poller = chardev::BlockingFileOutput::new(debug_file);

        poller.attach(Arc::clone(&dbg) as Arc<dyn BlockingSource>);
        self.devices.insert(SpecKey::Name(dbg.type_name().into()), dbg);

        Ok(())
    }

    pub fn initialize_qemu_pvpanic(
        &mut self,
        virtual_machine: VirtualMachine,
    ) -> Result<(), MachineInitError> {
        if let Some(pvpanic) = &self.spec.pvpanic {
            if pvpanic.spec.enable_isa {
                let device = QemuPvpanic::create(
                    self.log.new(slog::o!("dev" => "qemu-pvpanic")),
                );
                device.attach_pio(&self.machine.bus_pio);
                self.devices.insert(pvpanic.id.clone(), device.clone());

                if let Some(ref registry) = self.producer_registry {
                    let producer = crate::stats::PvpanicProducer::new(
                        virtual_machine,
                        device,
                    );
                    registry.register_producer(producer).context(
                        "failed to register PVPANIC Oximeter producer",
                    )?;
                }
            }
        }

        Ok(())
    }

    pub async fn initialize_vsock(
        &mut self,
        chipset: &RegisteredChipset,
        attest_cfg: Option<AttestationServerConfig>,
    ) -> Result<Option<AttestationSock>, MachineInitError> {
        use propolis::vsock::proxy::VsockPortMapping;

        if let Some(vsock) = &self.spec.vsock {
            let bdf: pci::Bdf = vsock.spec.pci_path.into();

            let mappings = vec![VsockPortMapping::new(
                attestation::ATTESTATION_PORT.into(),
                attestation::ATTESTATION_ADDR,
            )];

            let guest_cid = GuestCid::try_from(vsock.spec.guest_cid)
                .context("could not parse guest cid")?;
            // While the spec does not recommend how large the virtio descriptor
            // table should be, we sized this appropriately in testing, so
            // that the guest is able to move vsock packets at a reasonable
            // throughput without the need to be much larger.
            let num_queues = 256;

            let device = virtio::PciVirtioSock::new(
                num_queues,
                guest_cid,
                self.log.new(slog::o!("dev" => "virtio-socket")),
                mappings,
            );

            self.devices.insert(vsock.id.clone(), device.clone());
            chipset.pci_attach(bdf, device);

            // Spawn attestation server that will go over the vsock device
            if let Some(cfg) = attest_cfg {
                let attest = AttestationSock::new(
                    self.log.new(slog::o!("component" => "attestation-server")),
                    cfg.sled_agent_addr,
                )
                .await
                .map_err(MachineInitError::AttestationServer)?;
                return Ok(Some(attest));
            }
        } else {
            info!(self.log, "no vsock device in instance spec");
            return Ok(None);
        }

        Ok(None)
    }

    async fn create_storage_backend_from_spec(
        &mut self,
        backend_spec: &StorageBackend,
        backend_id: &SpecKey,
        nexus_client: &Option<NexusClient>,
        wanted_heap: &mut usize,
    ) -> Result<StorageBackendInstance, MachineInitError> {
        match backend_spec {
            StorageBackend::Crucible(spec) => {
                info!(self.log, "Creating Crucible disk";
                      "backend_id" => %backend_id);

                let vcr: VolumeConstructionRequest =
                    serde_json::from_str(&spec.request_json)
                        .map_err(MachineInitError::VcrDeserializationFailed)?;

                let cru_id = match vcr {
                    VolumeConstructionRequest::Volume { id, .. } => {
                        id.to_string()
                    }
                    VolumeConstructionRequest::File { id, .. } => {
                        id.to_string()
                    }
                    VolumeConstructionRequest::Url { id, .. } => id.to_string(),
                    VolumeConstructionRequest::Region { .. } => {
                        "Region".to_string()
                    }
                };

                // Wild guess: we might collect up to 1MB (assuming we're
                // limited by NVMe MDTS) of data in each Crucible worker. That
                // is accumulated into a BytesMut, which is backed by a
                // Vec::with_capacity. With a power of two capacity it's
                // *probably* not rounded up further.
                const PER_WORKER_HEAP: usize = MB;
                // And Crucible workers are not currently tunable, so this is
                // how many there are
                // (see propolis::block::crucible::Crucible::WORKER_COUNT)
                *wanted_heap += 8 * PER_WORKER_HEAP;

                let be = propolis::block::CrucibleBackend::create(
                    vcr,
                    propolis::block::BackendOpts {
                        read_only: Some(spec.readonly),
                        ..Default::default()
                    },
                    self.producer_registry.clone(),
                    nexus_client.clone(),
                    self.log.new(
                        slog::o!("component" => format!("crucible-{cru_id}")),
                    ),
                )
                .await
                .context("failed to create Crucible backend")?;

                let crucible = Some(be.clone());
                Ok(StorageBackendInstance { be, crucible })
            }
            StorageBackend::File(spec) => {
                info!(self.log, "Creating file disk backend";
                      "path" => &spec.path);

                // Check if raw device is being used and gripe if it isn't
                let meta =
                    std::fs::metadata(&spec.path).with_context(|| {
                        format!(
                            "failed to read file backend metadata for {:?}",
                            spec.path
                        )
                    })?;

                if meta.file_type().is_block_device() {
                    slog::warn!(
                        self.log,
                        "Block backend using standard device rather than raw";
                        "path" => &spec.path
                    );
                }

                let nworkers: NonZeroUsize = match spec.workers {
                    Some(workers) => {
                        if workers.get() <= MAX_FILE_WORKERS {
                            workers
                        } else {
                            slog::warn!(
                                self.log,
                                "workers must be between 1 and {} \
                                    Using default value of {}.",
                                MAX_FILE_WORKERS,
                                DEFAULT_WORKER_COUNT
                            );
                            NonZeroUsize::new(DEFAULT_WORKER_COUNT).unwrap()
                        }
                    }
                    None => NonZeroUsize::new(DEFAULT_WORKER_COUNT).unwrap(),
                };

                // Similar to Crucible backends above: we might collect up to
                // 1MB (assuming we're limited by NVMe MDTS) of data in each
                // worker. This is a hack in its own right, see Propolis#985.
                const PER_WORKER_HEAP: usize = MB;
                *wanted_heap += nworkers.get() * PER_WORKER_HEAP;

                let be = propolis::block::FileBackend::create(
                    &spec.path,
                    propolis::block::BackendOpts {
                        read_only: Some(spec.readonly),
                        block_size: Some(spec.block_size),
                        ..Default::default()
                    },
                    nworkers,
                    self.log.clone(),
                )
                .with_context(|| {
                    format!(
                        "failed to create file backend for file {:?}",
                        spec.path
                    )
                })?;

                Ok(StorageBackendInstance { be, crucible: None })
            }
            StorageBackend::Blob(spec) => {
                let bytes = base64::Engine::decode(
                    &base64::engine::general_purpose::STANDARD,
                    &spec.base64,
                )?;

                info!(self.log, "Creating in-memory disk backend";
                      "len" => bytes.len());

                let nworkers = NonZeroUsize::new(8).unwrap();
                let be = propolis::block::InMemoryBackend::create(
                    bytes,
                    propolis::block::BackendOpts {
                        block_size: Some(512),
                        read_only: Some(spec.readonly),
                        ..Default::default()
                    },
                    nworkers,
                )
                .context("failed to create in-memory storage backend")?;

                // In-memory backends need to be registered for lifecycle
                // notifications so that they can export/import changes to the
                // backing disk across migrations.
                self.devices.insert(backend_id.clone(), be.clone());
                Ok(StorageBackendInstance { be, crucible: None })
            }
        }
    }

    /// Collect the necessary information out of the VM under construction into
    /// the provided `AttestationSocketInit`. This is expected to populate
    /// `attest_init` with information so the caller can spawn off
    /// `AttestationSockInit::run`.
    pub fn prepare_rot_initializer(
        &self,
        vm_rot: &mut AttestationSock,
    ) -> Result<(), MachineInitError> {
        let uuid = self.properties.id;
        let project = self.properties.metadata.project_id;
        let silo = self.properties.metadata.silo_id;

        let vm_attestation_conf = vm_attest::VmInstanceConf {
            uuid,
            project,
            silo,
            boot_digest: None,
        };

        // The first boot entry is a key into `self.spec.disks`, which is how
        // we'll get to a Crucible volume backing this boot option.
        let boot_disk_entry =
            self.spec.boot_settings.as_ref().and_then(|settings| {
                if settings.order.len() >= 2 {
                    // In a rack we only configure propolis-server with zero or
                    // one boot disks.  It's possible to provide a fuller list,
                    // and in the future the product may actually expose such a
                    // capability. At that time, we'll need to have a reckoning
                    // for what "boot disk measurement" from the RoT actually
                    // means; it probably "should" be "the measurement of the
                    // disk that EDK2 decided to boot into", but that
                    // communication to and from the guest is a little more
                    // complicated than we want or need to build out today.
                    //
                    // Since as the system exists we either have no specific
                    // boot disk (and don't know where the guest is expected to
                    // end up), or one boot disk (and can determine which disk
                    // to collect a measurement of before even running guest
                    // firmware), we encode this expectation up front. If the
                    // product has changed such that this assert is reached,
                    // "that's exciting!" and "sorry for crashing your
                    // Propolis".
                    panic!(
                        "Unsupported VM RoT configuration: \
                            more than one boot disk"
                    );
                }

                settings.order.first()
            });

        let boot_backend = if let Some(entry) = boot_disk_entry {
            let disk_dev =
                self.spec.disks.get(&entry.device_id).ok_or_else(|| {
                    MachineInitError::BootOrderEntryWithoutDevice(
                        entry.device_id.clone(),
                    )
                })?;

            let backend_id = match &disk_dev.device_spec {
                spec::StorageDevice::Virtio(disk) => &disk.backend_id,
                spec::StorageDevice::Nvme(disk) => &disk.backend_id,
            };

            let Some(block_backend) = self.block_backends.get(backend_id)
            else {
                return Err(MachineInitError::DeviceWithoutBlockBackend {
                    device_id: entry.device_id.to_owned(),
                    backend_id: backend_id.to_owned(),
                });
            };

            if let Some(backend) =
                block_backend.as_any().downcast_ref::<block::CrucibleBackend>()
            {
                if backend.is_read_only() {
                    Some(attestation::boot_digest::Backend::Crucible(
                        backend.clone_volume(),
                    ))
                } else {
                    // Disk must be read-only to be used for attestation.
                    slog::info!(
                        self.log,
                        "boot disk is not read-only (and will not be used for attestations)",
                    );
                    None
                }
            } else {
                // Probably fine, just not handled right now.
                slog::warn!(
                    self.log,
                    "VM RoT ignoring boot disk: not a Crucible volume"
                );
                None
            }
        } else {
            None
        };

        vm_rot.measure_instance(vm_attestation_conf, boot_backend);

        Ok(())
    }

    /// Initializes the storage devices and backends listed in this
    /// initializer's instance spec.
    ///
    /// On success, returns a map from Crucible backend IDs to Crucible
    /// backends.
    pub async fn initialize_storage_devices(
        &mut self,
        chipset: &RegisteredChipset,
        nexus_client: Option<NexusClient>,
    ) -> Result<usize, MachineInitError> {
        let mut wanted_heap = 0usize;

        enum DeviceInterface {
            Virtio,
            Nvme,
        }

        for (device_id, disk) in &self.spec.disks {
            info!(
                self.log,
                "Creating storage device";
                "device_id" => %device_id,
                "spec" => ?disk.device_spec
            );

            let (device_interface, backend_id, pci_path) = match &disk
                .device_spec
            {
                spec::StorageDevice::Virtio(disk) => {
                    (DeviceInterface::Virtio, &disk.backend_id, disk.pci_path)
                }
                spec::StorageDevice::Nvme(disk) => {
                    (DeviceInterface::Nvme, &disk.backend_id, disk.pci_path)
                }
            };

            // For all storage devices we'll have a QueueMinder connecting
            // each emulated device queue to storage backends. The minder and
            // structures in its supporting logic don't have much state, but may
            // do some dynamic allocation. Assume they won't need more than 1KiB
            // of state (`in_flight` has at most nworkers entries currently and
            // will need to grow only once or twice to a small capacity. The
            // number of outstanding boxed requests and responses is at most
            // nworkers. Might be more, but not much).
            //
            // 64 * 1K is a wild over-estimate while we support 1-15 queues
            // across virtio-block and nvme.
            wanted_heap += 64 * 1024;

            let bdf: pci::Bdf = pci_path.into();

            let StorageBackendInstance { be: backend, crucible } = self
                .create_storage_backend_from_spec(
                    &disk.backend_spec,
                    backend_id,
                    &nexus_client,
                    &mut wanted_heap,
                )
                .await?;
            info!(
                self.log,
                "raised balloon size";
                "ballon_size" => wanted_heap
            );

            self.block_backends.insert(backend_id.clone(), backend.clone());
            let block_dev: Arc<dyn block::Device> = match device_interface {
                DeviceInterface::Virtio => {
                    let vioblk = virtio::PciVirtioBlock::new(0x100);

                    self.devices.insert(device_id.clone(), vioblk.clone());
                    block::attach(&vioblk.block_attach, backend.attachment())
                        .unwrap();
                    chipset.pci_attach(bdf, vioblk.clone());
                    vioblk
                }
                DeviceInterface::Nvme => {
                    let spec::StorageDevice::Nvme(nvme_spec) =
                        &disk.device_spec
                    else {
                        unreachable!("disk is known to be an NVMe disk");
                    };

                    // Limit data transfers to 1MiB (2^8 * 4k) in size
                    let mdts = Some(8);
                    let component = format!("nvme-{device_id}");
                    let nvme = nvme::PciNvme::create(
                        &nvme_spec.serial_number,
                        mdts,
                        nvme_spec.has_write_cache,
                        self.log.new(slog::o!("component" => component)),
                    );
                    self.devices.insert(device_id.clone(), nvme.clone());
                    block::attach(&nvme.block_attach, backend.attachment())
                        .unwrap();
                    chipset.pci_attach(bdf, nvme.clone());
                    nvme
                }
            };

            let block_size;
            let volume_id;
            if let Some(crucible) = crucible {
                let crucible =
                    match self.crucible_backends.entry(backend_id.clone()) {
                        std::collections::btree_map::Entry::Occupied(_) => {
                            return Err(
                                MachineInitError::DuplicateCrucibleBackendId(
                                    backend_id.clone(),
                                ),
                            );
                        }
                        std::collections::btree_map::Entry::Vacant(e) => {
                            e.insert(crucible)
                        }
                    };

                block_size = crucible.block_size().await;
                volume_id = crucible.get_uuid().await.ok();
            } else {
                // Not a Crucible backend, e.g. local disk
                block_size = match &disk.backend_spec {
                    StorageBackend::File(fsb) => Some(fsb.block_size),
                    StorageBackend::Blob(_) => Some(512),
                    _ => None,
                };
                volume_id = match backend_id {
                    SpecKey::Uuid(uuid) => Some(*uuid),
                    _ => None,
                };
            }
            if let Some(registry) = &self.producer_registry {
                if let (Some(block_size), Some(volume_id)) =
                    (block_size, volume_id)
                {
                    let block_metrics = BlockMetrics::new(
                        VirtualDisk {
                            attached_instance_id: self.properties.id,
                            block_size,
                            disk_id: volume_id,
                            project_id: self.properties.metadata.project_id,
                            silo_id: self.properties.metadata.silo_id,
                        },
                        block_dev.attachment().max_queues(),
                    );

                    if let Err(e) =
                        registry.register_producer(block_metrics.producer())
                    {
                        slog::error!(
                            self.log,
                            "Could not register virtual disk producer, \
                            metrics will not be produced";
                            "disk_id" => %backend_id,
                            "volume_id" => %volume_id,
                            "error" => ?e,
                        );
                        continue;
                    };

                    block_dev.attachment().set_metric_consumer(block_metrics);
                } else {
                    slog::error!(
                        self.log,
                        "Could not get backend volume UUID or block size, \
                        virtual disk metrics can't be reported for it";
                        "disk_id" => %backend_id,
                    );
                    continue;
                }
            }
        }
        Ok(wanted_heap)
    }

    /// Initialize network devices, add them to the device map, and attach them
    /// to the chipset.
    ///
    /// If a KstatSampler is provided, this function will also track network
    /// interface statistics.
    pub async fn initialize_network_devices(
        &mut self,
        chipset: &RegisteredChipset,
    ) -> Result<(), MachineInitError> {
        // Only create the vector if the kstat_sampler exists.
        let mut interface_ids: Option<NetworkInterfaceIds> =
            self.kstat_sampler.as_ref().map(|_| Vec::new());

        for (device_name, nic) in &self.spec.nics {
            info!(self.log, "Creating vNIC {}", device_name);
            let bdf: pci::Bdf = nic.device_spec.pci_path.into();

            // Set viona device parameters. The parameters here (copy_data and
            // header_pad) require `viona::ApiVersion::V3`, below Propolis'
            // minimum of V6, so we can always set them.
            //
            // The values chosen here are tuned to maximize performance when
            // Propolis is used with OPTE in a full Oxide rack deployment,
            // although they should not negatively impact use outside those
            // conditions.  These parameters and their effects (save for
            // performance delta) are not guest-visible.
            let params = Some(virtio::viona::DeviceParams {
                // Loan guest packet data, rather than allocating fresh
                // buffers and copying it.
                copy_data: false,
                // Leave room for underlay encapsulation:
                // - ethernet: 14
                // - IPv6: 40
                // - UDP: 8
                // - Geneve: 8–16 (due to options)
                // - (and then round up to nearest 8)
                header_pad: 80,
            });

            let viona = virtio::PciVirtioViona::new(
                &nic.backend_spec.vnic_name,
                &self.machine.hdl,
                params,
            )
            .with_context(|| {
                format!("failed to create viona device {device_name:?}")
            })?;

            self.devices.insert(device_name.clone(), viona.clone());

            // Only push to interface_ids if kstat_sampler exists
            if let Some(ref mut ids) = interface_ids {
                ids.push((
                    nic.device_spec.interface_id,
                    viona.instance_id().with_context(|| {
                        format!(
                            "failed to get viona instance ID for network \
                                device {device_name:?}"
                        )
                    })?,
                ));
            }

            chipset.pci_attach(bdf, viona);
        }

        if let Some(sampler) = self.kstat_sampler.as_ref() {
            track_network_interface_kstats(
                &self.log,
                sampler,
                &self.stats_vm,
                interface_ids.unwrap(),
            )
            .await
        }

        Ok(())
    }

    #[cfg(feature = "failure-injection")]
    pub fn initialize_test_devices(&mut self) {
        use propolis::hw::testdev::{
            MigrationFailureDevice, MigrationFailures,
        };

        if let Some(mig) = &self.spec.migration_failure {
            if mig.spec.fail_exports == 0 && mig.spec.fail_imports == 0 {
                info!(
                    self.log,
                    "migration failure device's failure counts are both 0";
                    "device_spec" => ?mig.spec
                );
            }

            let dev = MigrationFailureDevice::create(
                &self.log,
                MigrationFailures {
                    exports: mig.spec.fail_exports as usize,
                    imports: mig.spec.fail_imports as usize,
                },
            );

            self.devices.insert(mig.id.clone(), dev);
        }
    }

    #[cfg(feature = "falcon")]
    pub fn initialize_softnpu_ports(
        &mut self,
        chipset: &RegisteredChipset,
    ) -> Result<(), MachineInitError> {
        let softnpu = &self.spec.softnpu;

        // Check to make sure we actually have both a pci port and at least one
        // regular SoftNpu port, otherwise just return.
        let pci_port = match &softnpu.pci_port {
            Some(tfp) => tfp,
            None => return Ok(()),
        };
        if softnpu.ports.is_empty() {
            return Ok(());
        }

        // Get a Vec of references to the ports which will then be sorted by
        // port name.
        let mut ports: Vec<_> = softnpu.ports.iter().collect();

        // SoftNpu ports are named <topology>_<node>_vnic<N> by falcon, where
        // <N> indicates the intended order.
        ports.sort_by_key(|p| p.0);
        let data_links = ports
            .iter()
            .map(|port| port.1.backend_spec.vnic_name.clone())
            .collect();

        // Set up an LPC uart for ASIC management comms from the guest.
        //
        // NOTE: SoftNpu squats on com4.
        let uart = LpcUart::new(chipset.irq_pin(ibmpc::IRQ_COM4).unwrap());
        uart.set_autodiscard(true);
        uart.attach(&self.machine.bus_pio, ibmpc::PORT_COM4);
        self.devices
            .insert(SpecKey::Name("softnpu-uart".to_string()), uart.clone());
        self.device_metadata.insert(
            &uart,
            Box::new(LpcUartMetadata::new(
                4,
                ibmpc::PORT_COM4,
                ibmpc::IRQ_COM4,
            )),
        );

        // Start with no pipeline. The guest must load the initial P4 program.
        let pipeline = Arc::new(std::sync::Mutex::new(None));

        // Set up the p9fs device for guest programs to load P4 programs
        // through.
        let p9_handler = virtio::softnpu::SoftNpuP9Handler::new(
            "/dev/softnpufs".to_owned(),
            "/dev/softnpufs".to_owned(),
            ports.len() as u16,
            pipeline.clone(),
            self.log.clone(),
        );
        let vio9p =
            virtio::p9fs::PciVirtio9pfs::new(0x40, Arc::new(p9_handler));
        self.devices
            .insert(SpecKey::Name("softnpu-p9fs".to_string()), vio9p.clone());
        let bdf = softnpu
            .p9_device
            .as_ref()
            .ok_or(MachineInitError::SoftNpuP9Missing)?
            .pci_path
            .into();
        chipset.pci_attach(bdf, vio9p.clone());

        // Create the SoftNpu device.
        let queue_size = 0x8000;
        let softnpu = virtio::softnpu::SoftNpu::new(
            data_links,
            queue_size,
            uart,
            vio9p,
            pipeline,
            self.log.clone(),
        )
        .context("failed to register softnpu")?;

        self.devices
            .insert(SpecKey::Name("softnpu-main".to_string()), softnpu.clone());

        // Create the SoftNpu PCI port.
        self.devices.insert(
            SpecKey::Name("softnpu-pciport".to_string()),
            softnpu.pci_port.clone(),
        );
        chipset.pci_attach(pci_port.pci_path.into(), softnpu.pci_port.clone());

        Ok(())
    }

    #[cfg(feature = "falcon")]
    pub fn initialize_9pfs(&mut self, chipset: &RegisteredChipset) {
        let softnpu = &self.spec.softnpu;
        // Check that there is actually a p9fs device to register, if not bail
        // early.
        let Some(p9fs) = &softnpu.p9fs else {
            return;
        };

        let handler = virtio::p9fs::HostFSHandler::new(
            p9fs.source.to_owned(),
            p9fs.target.to_owned(),
            p9fs.chunk_size,
            self.log.clone(),
        );
        let vio9p = virtio::p9fs::PciVirtio9pfs::new(0x40, Arc::new(handler));
        self.devices
            .insert(SpecKey::Name("falcon-p9fs".to_string()), vio9p.clone());
        chipset.pci_attach(p9fs.pci_path.into(), vio9p);
    }

    fn generate_smbios(
        &self,
        bootrom_version: &Option<String>,
    ) -> Result<smbios::TableBytes, MachineInitError> {
        use smbios::table::{type0, type1, type16, type4};

        let rom_size =
            self.state.rom_size_bytes.expect("ROM is already populated");
        let bios_version = bootrom_version
            .as_deref()
            .unwrap_or("v0.8")
            .try_into()
            .expect("bootrom version string doesn't contain NUL bytes");
        let smb_type0 = smbios::table::Type0 {
            vendor: "Oxide".try_into().unwrap(),
            bios_version,
            bios_release_date: "The Aftermath 30, 3185 YOLD"
                .try_into()
                .unwrap(),
            bios_rom_size: ((rom_size / (64 * 1024)) - 1) as u8,
            bios_characteristics: type0::BiosCharacteristics::UNSUPPORTED,
            bios_ext_characteristics: type0::BiosExtCharacteristics::ACPI
                | type0::BiosExtCharacteristics::UEFI
                | type0::BiosExtCharacteristics::IS_VM,
            ..Default::default()
        };

        // If `spec` contains smbios_type1_input then use it. Otherwise use
        // defaults.
        let mut smb_type1 = smbios::table::Type1::default();
        if let Some(smbios) = self.spec.smbios_type1_input.clone() {
            smb_type1.manufacturer =
                smbios.manufacturer.try_into().unwrap_or_default();
            smb_type1.product_name =
                smbios.product_name.try_into().unwrap_or_default();
            smb_type1.serial_number =
                smbios.serial_number.try_into().unwrap_or_default();
            smb_type1.version =
                smbios.version.to_string().try_into().unwrap_or_default();
        } else {
            smb_type1.manufacturer = "Oxide".try_into().unwrap();
            smb_type1.product_name = "OxVM".try_into().unwrap();
            smb_type1.serial_number =
                self.properties.id.to_string().try_into().unwrap_or_default();
        };
        smb_type1.uuid = self.properties.id.to_bytes_le();
        smb_type1.wake_up_type = type1::WakeUpType::PowerSwitch;

        // The processor vendor, family/model/stepping, and brand string should
        // correspond to the values the guest will see if it queries CPUID.
        //
        // Note that all these values are `Option`s, because the spec may
        // contain CPUID values that don't contain all of the input leaves.
        let cpuid_vendor = self.spec.cpuid.get(CpuidIdent::leaf(0)).copied();
        let cpuid_ident = self.spec.cpuid.get(CpuidIdent::leaf(1)).copied();

        // Coerce the array-of-Options into an Option containing the array.
        let cpuid_procname: Option<[CpuidValues; 3]> = [
            self.spec.cpuid.get(CpuidIdent::leaf(0x8000_0002)).copied(),
            self.spec.cpuid.get(CpuidIdent::leaf(0x8000_0003)).copied(),
            self.spec.cpuid.get(CpuidIdent::leaf(0x8000_0004)).copied(),
        ]
        .into_iter()
        // This returns None if any of the input options were None (i.e. if any
        // of the requested leaves weren't found). This implies that if the
        // `collect` returns `Some`, there are necessarily three elements in the
        // `Vec`, so `try_into::<[CpuidValues; 3]>` will always succeed.
        .collect::<Option<Vec<_>>>()
        .map(TryInto::try_into)
        .transpose()
        .expect("output array should always have three elements");

        let family = cpuid_ident
            .map(|ident| {
                match ident.eax & 0xf00 {
                    // If family ID is 0xf, extended family is added to it
                    0xf00 => ((ident.eax >> 20) & 0xff) + 0xf,
                    // ... otherwise base family ID is used
                    base => base >> 8,
                }
            })
            .unwrap_or(0);

        let vendor = cpuid_vendor.map(CpuidVendor::try_from);
        let proc_manufacturer = match vendor {
            Some(Ok(CpuidVendor::Intel)) => "Intel",
            Some(Ok(CpuidVendor::Amd)) => "Advanced Micro Devices, Inc.",
            _ => "",
        }
        .try_into()
        .unwrap();

        let proc_family = match (vendor, family) {
            // Explicitly match for Zen-based CPUs
            //
            // Although this family identifier is not valid in SMBIOS 2.7,
            // having been defined in 3.x, we pass it through anyways.
            (Some(Ok(CpuidVendor::Amd)), family) if family >= 0x17 => 0x6b,

            // Emit Unknown for everything else
            _ => 0x2,
        };

        let proc_id = cpuid_ident
            .map(|id| u64::from(id.eax) | (u64::from(id.edx) << 32))
            .unwrap_or(0);

        let proc_version = cpuid_procname
            .and_then(|vals| propolis::cpuid::parse_brand_string(vals).ok())
            .unwrap_or_default();

        let num_cpus: u8 = self.spec.board.cpus.try_into().map_err(|_| {
            MachineInitError::UnsupportedCpuConfig(
                "more CPUs than expressible in Type 4 SMBIOS v2.7 tables",
            )
        })?;

        let has_smt = self.spec.board.cpu_topology.has_smt;
        let thread_count = num_cpus;
        // Note that propolis-server checks more than just has_smt, unlike
        // propolis-standalone.  Before CPU topologies were configurable, Type 4
        // tables happened to omit HARDWARE_THREAD, even if `has_smt` was set.
        // Likewise, the core count did not reflect SMT, even if we hoped CPUID
        // would.  This happened to be fine in an Oxide rack, because the
        // initial topology also happened to be single (non-SMT) threads
        // per-socket. Conversely, this was wrong on Intel, where the guest
        // topology was one socket with SMT, but these details were not
        // reflected in the SMBIOS Type 4 table.
        //
        // At some point we will likely alter the meaning of has_smt in specs so
        // that this bool can be taken as-is (see Propolis#1265 at the least)
        let non_legacy_smt =
            has_smt && !self.spec.board.has_legacy_cpu_topology();
        let core_count = if non_legacy_smt {
            if !num_cpus.is_multiple_of(2) {
                return Err(MachineInitError::UnsupportedCpuConfig(
                    "SMT requires an even number of vCPUs",
                ));
            }
            num_cpus / 2
        } else {
            num_cpus
        };

        let mut smb_type4 = smbios::table::Type4 {
            proc_type: type4::ProcType::Central,
            proc_family,
            proc_manufacturer,
            proc_id,
            proc_version: proc_version.try_into().unwrap_or_default(),
            status: type4::ProcStatus::Enabled,
            // unknown
            proc_upgrade: 0x2,
            core_count,
            core_enabled: core_count,
            thread_count,
            proc_characteristics: type4::Characteristics::IS_64_BIT
                | type4::Characteristics::MULTI_CORE,
            ..Default::default()
        };

        if non_legacy_smt {
            smb_type4.proc_characteristics |=
                type4::Characteristics::HARDWARE_THREAD;
        }

        let memsize_bytes = (self.spec.board.memory_mb as usize) * MB;
        let mut smb_type16 = smbios::table::Type16 {
            location: type16::Location::SystemBoard,
            array_use: type16::ArrayUse::System,
            error_correction: type16::ErrorCorrection::Unknown,
            num_mem_devices: 1,
            ..Default::default()
        };
        smb_type16.set_max_capacity(memsize_bytes);
        let phys_mem_array_handle = 0x1600.into();

        let mut smb_type17 = smbios::table::Type17 {
            phys_mem_array_handle,
            // Unknown
            form_factor: 0x2,
            // Unknown
            memory_type: 0x2,
            ..Default::default()
        };
        smb_type17.set_size(Some(memsize_bytes));

        let smb_type32 = smbios::table::Type32::default();

        // With "only" types 0, 1, 4, 16, 17, and 32, we are technically missing
        // some (types 3, 7, 9, 19) of the data required by the 2.7 spec.  The
        // data provided here were what we determined was a reasonable
        // collection to start with.  Should further requirements arise, we may
        // expand on it.
        let mut smb_tables = smbios::Tables::new(0x7f00.into());
        smb_tables.add(0x0000.into(), &smb_type0).unwrap();
        smb_tables.add(0x0100.into(), &smb_type1).unwrap();
        smb_tables.add(0x0300.into(), &smb_type4).unwrap();
        smb_tables.add(phys_mem_array_handle, &smb_type16).unwrap();
        smb_tables.add(0x1700.into(), &smb_type17).unwrap();
        smb_tables.add(0x3200.into(), &smb_type32).unwrap();

        Ok(smb_tables.commit())
    }

    fn generate_e820(&self) -> Result<Entry, MachineInitError> {
        info!(self.log, "Generating E820 map for guest address space");

        let mut e820_table = fwcfg::formats::E820Table::new();

        for (addr, len, kind) in self.machine.map_physmem.mappings().into_iter()
        {
            let addr = addr.try_into().expect("usize should fit into u64");
            let len = len.try_into().expect("usize should fit into u64");
            match kind {
                propolis::vmm::MapType::Dram => {
                    e820_table.add_mem(addr, len);
                }
                _ => {
                    e820_table.add_reserved(addr, len);
                }
            }
        }

        Ok(e820_table.finish())
    }

    fn generate_bootorder(&self) -> Result<Option<Entry>, MachineInitError> {
        info!(
            self.log,
            "Generating bootorder with order: {:?}",
            self.spec.boot_settings.as_ref()
        );
        let Some(boot_names) = self.spec.boot_settings.as_ref() else {
            return Ok(None);
        };

        let mut order = fwcfg::formats::BootOrder::new();

        for boot_entry in boot_names.order.iter() {
            // Theoretically we could support booting from network devices by
            // matching them here and adding their PCI paths, but exactly what
            // would happen is ill-understood. So, only check disks here.
            if let Some(spec) = self.spec.disks.get(&boot_entry.device_id) {
                match &spec.device_spec {
                    StorageDevice::Virtio(disk) => {
                        let bdf: pci::Bdf = disk.pci_path.into();
                        if bdf.bus.get() != 0 {
                            return Err(
                                MachineInitError::BootDeviceOnDownstreamPciBus(
                                    boot_entry.device_id.clone(),
                                    bdf.bus.get(),
                                ),
                            );
                        }

                        order.add_disk(bdf.location);
                    }
                    StorageDevice::Nvme(disk) => {
                        let bdf: pci::Bdf = disk.pci_path.into();
                        if bdf.bus.get() != 0 {
                            return Err(
                                MachineInitError::BootDeviceOnDownstreamPciBus(
                                    boot_entry.device_id.clone(),
                                    bdf.bus.get(),
                                ),
                            );
                        }

                        // TODO: separately, propolis-standalone passes an eui64
                        // of 0, so do that here too. is that.. ok?
                        order.add_nvme(bdf.location, 0);
                    }
                };
            } else {
                // This should be unreachable - we check that the boot disk is
                // valid when constructing the spec we're initializing from.
                return Err(MachineInitError::BootOrderEntryWithoutDevice(
                    boot_entry.device_id.clone(),
                ));
            }
        }

        Ok(Some(order.finish()))
    }

    fn generate_acpi_tables(
        &self,
        acpi_variant: acpi::AcpiVariant,
        cpus: u16,
    ) -> Result<fwcfg::formats::AcpiTables, MachineInitError> {
        let (lowmem, _) = get_spec_guest_ram_limits(self.spec);
        let generators: Vec<_> = self
            .devices
            .values()
            .filter_map(|dev| dev.as_dsdt_generator())
            .collect();

        // The values for pci_window_32 and pci_window_64 are set based on the
        // original EDK2 ACPI tables, and currently don't exactly match the
        // ranges defined in build_instance().
        //
        // Propolis doesn't verify if an MMIO operation happens in an address
        // reserved for MMIO, so this doesn't cause problems for now, but the
        // PCI windows should be updated to match what's reserved in
        // build_instance().
        let pci_window_32 = fwcfg::formats::PciWindow::new(
            lowmem as u64,
            PCI_MMIO32_END as u64,
        )?;

        let config = &fwcfg::formats::AcpiConfig {
            acpi_variant,
            num_cpus: cpus,
            pci_window_32,
            pci_window_64: fwcfg::formats::PciWindow::empty(),
            dsdt_generators: &generators,
            device_metadata: &self.device_metadata,
        };
        let acpi_tables = fwcfg::formats::AcpiTablesBuilder::new(config);
        Ok(acpi_tables.build())
    }

    /// Initialize qemu `fw_cfg` device, and populate it with data including CPU
    /// count, SMBIOS and ACPI tables, and attached RAM-FB device.
    ///
    /// Should not be called before [`Self::initialize_rom()`].
    pub fn initialize_fwcfg(
        &mut self,
        cpus: u16,
        bootrom_version: &Option<String>,
        acpi_variant: acpi::AcpiVariant,
    ) -> Result<Arc<ramfb::RamFb>, MachineInitError> {
        let fwcfg = fwcfg::FwCfg::new();
        fwcfg
            .insert_legacy(
                fwcfg::LegacyId::SmpCpuCount,
                fwcfg::Entry::fixed_u32(u32::from(cpus)),
            )
            .map_err(|e| MachineInitError::FwcfgInsertFailed("cpu count", e))?;

        let smbios::TableBytes { entry_point, structure_table } =
            self.generate_smbios(bootrom_version)?;
        fwcfg
            .insert_named(
                "etc/smbios/smbios-tables",
                fwcfg::Entry::Bytes(structure_table),
            )
            .map_err(|e| {
                MachineInitError::FwcfgInsertFailed("smbios tables", e)
            })?;
        fwcfg
            .insert_named(
                "etc/smbios/smbios-anchor",
                fwcfg::Entry::Bytes(entry_point),
            )
            .map_err(|e| {
                MachineInitError::FwcfgInsertFailed("smbios anchor", e)
            })?;

        if let Some(boot_order) = self.generate_bootorder()? {
            fwcfg.insert_named("bootorder", boot_order).map_err(|e| {
                MachineInitError::FwcfgInsertFailed("bootorder", e)
            })?;
        }
        let e820_entry = self.generate_e820()?;
        fwcfg
            .insert_named("etc/e820", e820_entry)
            .map_err(|e| MachineInitError::FwcfgInsertFailed("e820", e))?;

        let acpi_entries = self.generate_acpi_tables(acpi_variant, cpus)?;
        fwcfg.insert_named("etc/acpi/tables", acpi_entries.tables).map_err(
            |e| MachineInitError::FwcfgInsertFailed("acpi/tables", e),
        )?;
        fwcfg
            .insert_named("etc/acpi/rsdp", acpi_entries.rsdp)
            .map_err(|e| MachineInitError::FwcfgInsertFailed("acpi/rsdp", e))?;
        fwcfg
            .insert_named("etc/table-loader", acpi_entries.table_loader)
            .map_err(|e| {
                MachineInitError::FwcfgInsertFailed("table-loader", e)
            })?;

        let ramfb = ramfb::RamFb::create(
            self.log.new(slog::o!("component" => "ramfb")),
        );
        ramfb.attach(&self.machine.acc_mem);
        fwcfg
            .insert_named(ramfb::RamFb::FWCFG_ENTRY_NAME, fwcfg::Entry::RamFb)
            .map_err(|e| MachineInitError::FwcfgInsertFailed("ramfb", e))?;
        fwcfg.attach_ramfb(Some(ramfb.clone()));

        fwcfg.attach(&self.machine.bus_pio, &self.machine.acc_mem);

        self.devices.insert(SpecKey::Name(fwcfg.type_name().into()), fwcfg);
        self.devices
            .insert(SpecKey::Name(ramfb.type_name().into()), ramfb.clone());
        Ok(ramfb)
    }

    /// Specifics of the guest vCPU topology are dictated by the VM's virtual
    /// platform, which may not include all supported topology leaves.
    fn topo_cpuid_actions(&self) -> Result<TopoActions, MachineInitError> {
        // This is trying to find a local minima of annoying.. taking a
        // `HashSet<TopoKind>` (or two) in the API directly leaves me a bit
        // concerned that a caller providing `[Std4, Std4, Ext8, Ext1E]` would
        // not easily see the mistake.
        //
        // The hope is that taking explicit fields helps guard against some
        // kinds of errors, at the cost of us having some glue to do here. But
        // *this* code is unlikely to change on a whim whereas users of the
        // propolis-server API may be more fleeting (such as hand-crafted json
        // in ad-hoc use, propolis-cli, etc)
        let mut topo_actions = TopoActions::new();

        let TopoLeaves { std_4, std_b, std_1f, ext_8, ext_1d, ext_1e } =
            self.spec.board.cpu_topology.topo_leaves;

        topo_actions.update(std_4, TopoKind::Std4);
        topo_actions.update(std_b, TopoKind::StdB);
        topo_actions.update(std_1f, TopoKind::Std1F);
        topo_actions.update(ext_8, TopoKind::Ext8);
        topo_actions.update(ext_1d, TopoKind::Ext1D);
        topo_actions.update(ext_1e, TopoKind::Ext1E);
        Ok(topo_actions)
    }

    /// Initialize virtual CPUs by first setting their capabilities, inserting
    /// them into the device map, and then, if a kstat sampler is provided,
    /// tracking their kstats.
    pub async fn initialize_cpus(&mut self) -> Result<(), MachineInitError> {
        let hv_interface = self.machine.guest_hv_interface.as_ref();

        let cpus = self.spec.board.cpus;
        let cpus_per_socket = if self.spec.board.has_legacy_cpu_topology() {
            // This .. unfortunate .. lie is temporary to preserve the initial
            // virtual platform's topology. The specializer was run with
            // num_vcpu set to `board.cpus`, but all topology leaves were left
            // unspecialized. The consequence of this is leaf 1 EBX would report
            // all processors, and leaf 8000001D would report an L3 shared by
            // vCPU-many cores, while other topology information would report a
            // single logical processor per socket.
            //
            // This is a bug and should be fixed in a new rev of the `Initial`
            // virtual platform, probably by making leaf 1 a "normal" topology
            // leaf like 4, B, and others.
            cpus
        } else {
            let sockets = self.spec.board.cpu_topology.sockets;
            if !cpus.is_multiple_of(sockets) {
                return Err(MachineInitError::UnsupportedCpuConfig(
                    "vCPUs do not evenly divide into sockets",
                ));
            }
            cpus / sockets
        };

        let topo_actions = self.topo_cpuid_actions()?;
        info!(self.log, "computed cpu topo actions {:?}", topo_actions);

        for vcpu in self.machine.vcpus.iter() {
            // Report that the guest is running on bhyve.
            //
            // The CPUID set in the spec is not allowed to contain any leaves in
            // the hypervisor leaf region (enforced at spec generation time).
            let mut set = self.spec.cpuid.clone();
            hv_interface.add_cpuid(&mut set).expect(
                "propolis_server::spec construction should deny direct \
                    requests to set hypervisor leaves",
            );

            let has_smt = self.spec.board.cpu_topology.has_smt;

            let specialized = propolis::cpuid::Specializer::new(
                NonZeroU16::new(cpus_per_socket).unwrap(),
            )
            .with_cpu_topo(has_smt, topo_actions.leaves_to_set.iter().copied())
            .with_vcpuid(vcpu.id)
            .clear_cpu_topo(topo_actions.leaves_to_clear.iter().copied())
            .execute(set)
            .map_err(|e| {
                MachineInitError::CpuidSpecializationFailed(vcpu.id, e)
            })?;

            info!(self.log, "setting CPUID for vCPU";
                    "vcpu" => vcpu.id,
                    "cpuid" => ?specialized);

            vcpu.set_cpuid(specialized).with_context(|| {
                format!("setting CPUID for vcpu {}", vcpu.id)
            })?;

            vcpu.set_default_capabs()
                .context("failed to set vcpu capabilities")?;

            // The vCPUs behave like devices, so add them to the list as well
            self.devices.insert(
                SpecKey::Name(format!("vcpu-{}", vcpu.id)),
                vcpu.clone(),
            );
        }
        if let Some(sampler) = self.kstat_sampler.as_ref() {
            track_vcpu_kstats(&self.log, sampler, &self.stats_vm).await;
        }
        Ok(())
    }

    pub fn register_guest_hv_interface(
        &mut self,
        guest_hv_interface: Arc<dyn Lifecycle>,
    ) {
        self.devices.insert(
            SpecKey::Name("guest-hv-interface".to_string()),
            guest_hv_interface,
        );
    }
}
