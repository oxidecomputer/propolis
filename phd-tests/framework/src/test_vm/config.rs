// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::sync::Arc;

use anyhow::Context;
use cpuid_utils::CpuidIdent;
use propolis_client::{
    instance_spec::{
        Board, BootOrderEntry, BootSettings, Chipset, Component, CpuTopology,
        Cpuid, CpuidEntry, CpuidVendor, GuestHypervisorInterface,
        InstanceMetadata, InstanceSpec, MigrationFailureInjector, NvmeDisk,
        PciPath, SerialPort, SerialPortNumber, SpecKey, VirtioDisk,
        VirtioSocket,
    },
    support::nvme_serial_from_str,
};
use uuid::Uuid;

use crate::{
    disk::{DeviceName, DiskConfig, DiskSource},
    test_vm::spec::VmSpec,
    TestCtx,
};

/// The disk interface to use for a given guest disk.
#[derive(Clone, Copy, Debug)]
pub enum DiskInterface {
    Virtio,
    Nvme { has_write_cache: bool },
}

impl DiskInterface {
    pub fn virtio() -> Self {
        DiskInterface::Virtio
    }

    pub fn nvme() -> Self {
        // Default to reporting a write cache for the same reason as
        // propolis-cli. Some tests want to see that we can actually tell a
        // guest that there's no write cache, though, so it's configurable and
        // may lie with respect to backend's actual cachefulness.
        DiskInterface::Nvme { has_write_cache: true }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum DiskBackend {
    File,
    Crucible { min_disk_size_gib: u64, block_size: crate::disk::BlockSize },
    InMemory { readonly: bool },
}

#[derive(Clone, Debug)]
struct DiskRequest<'a> {
    name: &'a str,
    interface: DiskInterface,
    backend: DiskBackend,
    source: DiskSource<'a>,
    pci_device_num: u8,
}

pub struct VmConfig<'dr> {
    vm_name: String,
    cpus: u16,
    memory_mib: u64,
    cpuid: Option<Vec<CpuidEntry>>,
    bootrom_artifact: String,
    boot_order: Option<Vec<&'dr str>>,
    disks: Vec<DiskRequest<'dr>>,
    migration_failure: Option<MigrationFailureInjector>,
    guest_hv_interface: Option<GuestHypervisorInterface>,
    vsock: Option<VirtioSocket>,
    cpu_topology: CpuTopology,
}

impl<'dr> VmConfig<'dr> {
    pub(crate) fn new(
        vm_name: &str,
        cpus: u16,
        memory_mib: u64,
        bootrom: &str,
        guest_artifact: &'dr str,
    ) -> Self {
        let mut config = Self {
            vm_name: vm_name.to_owned(),
            cpus,
            memory_mib,
            cpuid: None,
            bootrom_artifact: bootrom.to_owned(),
            boot_order: None,
            disks: Vec::new(),
            migration_failure: None,
            guest_hv_interface: None,
            vsock: None,
            // Bit of a stretch, but an OK default, maybe? Zen 3/Zen 5 systems
            // happen to have 8 cores per CCD (so, 16 threads with SMT). Future
            // processors will have more, and Intel generally shares L3 across a
            // whole socket.
            //
            // We probably should just defer to the host's value here.
            cpu_topology: CpuTopology::single_socket_smt(16),
        };

        config.boot_disk(
            guest_artifact,
            DiskInterface::nvme(),
            DiskBackend::File,
            4,
        );

        config
    }

    pub fn cpus(&mut self, cpus: u16) -> &mut Self {
        self.cpus = cpus;
        self
    }

    pub fn memory_mib(&mut self, mem: u64) -> &mut Self {
        self.memory_mib = mem;
        self
    }

    pub fn bootrom(&mut self, artifact: &str) -> &mut Self {
        artifact.clone_into(&mut self.bootrom_artifact);
        self
    }

    pub fn named(&mut self, name: impl ToString) -> &mut Self {
        self.vm_name = name.to_string();
        self
    }

    pub fn cpuid(&mut self, entries: Vec<CpuidEntry>) -> &mut Self {
        self.cpuid = Some(entries);
        self
    }

    pub fn cpu_topology(&mut self, cpu_topology: CpuTopology) -> &mut Self {
        self.cpu_topology = cpu_topology;
        self
    }

    pub fn guest_hv_interface(
        &mut self,
        interface: GuestHypervisorInterface,
    ) -> &mut Self {
        self.guest_hv_interface = Some(interface);
        self
    }

    pub fn vsock(&mut self, guest_cid: u64, pci_device_num: u8) -> &mut Self {
        let pci_path = PciPath::new(0, pci_device_num, 0).unwrap();
        self.vsock = Some(VirtioSocket { guest_cid, pci_path });
        self
    }

    pub fn fail_migration_exports(&mut self, exports: u32) -> &mut Self {
        let injector =
            self.migration_failure.get_or_insert(MigrationFailureInjector {
                fail_exports: 0,
                fail_imports: 0,
            });
        injector.fail_exports = exports;
        self
    }

    pub fn fail_migration_imports(&mut self, imports: u32) -> &mut Self {
        let injector =
            self.migration_failure.get_or_insert(MigrationFailureInjector {
                fail_exports: 0,
                fail_imports: 0,
            });
        injector.fail_imports = imports;
        self
    }

    pub fn boot_order(&mut self, disks: Vec<&'dr str>) -> &mut Self {
        self.boot_order = Some(disks);
        self
    }

    pub fn clear_boot_order(&mut self) -> &mut Self {
        self.boot_order = None;
        self
    }

    /// Add a new disk to the VM config, and add it to the front of the VM's
    /// boot order.
    ///
    /// The added disk will have the name `boot-disk`, and replace the previous
    /// existing `boot-disk`.
    pub fn boot_disk(
        &mut self,
        artifact: &'dr str,
        interface: DiskInterface,
        backend: DiskBackend,
        pci_device_num: u8,
    ) -> &mut Self {
        let boot_order = self.boot_order.get_or_insert(Vec::new());
        if let Some(prev_boot_item) =
            boot_order.iter().position(|d| *d == "boot-disk")
        {
            boot_order.remove(prev_boot_item);
        }

        if let Some(prev_boot_disk) =
            self.disks.iter().position(|d| d.name == "boot-disk")
        {
            self.disks.remove(prev_boot_disk);
        }

        boot_order.insert(0, "boot-disk");

        self.data_disk(
            "boot-disk",
            DiskSource::Artifact(artifact),
            interface,
            backend,
            pci_device_num,
        );

        self
    }

    pub fn data_disk(
        &mut self,
        name: &'dr str,
        source: DiskSource<'dr>,
        interface: DiskInterface,
        backend: DiskBackend,
        pci_device_num: u8,
    ) -> &mut Self {
        self.disks.push(DiskRequest {
            name,
            interface,
            backend,
            source,
            pci_device_num,
        });
        self
    }

    pub async fn vm_spec(&self, ctx: &TestCtx) -> anyhow::Result<VmSpec> {
        let VmConfig {
            vm_name,
            cpus,
            memory_mib,
            cpuid,
            bootrom_artifact,
            boot_order,
            disks,
            migration_failure,
            guest_hv_interface,
            vsock,
            cpu_topology,
        } = self;
        let framework = &ctx.framework;
        let bootrom_path = framework
            .artifact_store
            .get_bootrom(bootrom_artifact)
            .await
            .context("looking up bootrom artifact")?;

        // The first disk in the boot list might not be the disk a test
        // *actually* expects to boot.
        //
        // If there are multiple bootable disks in the boot order, we'll assume
        // they're all the same guest OS kind. So look for `boot-disk` - if
        // there isn't a disk named `boot-disk` then fall back to hoping the
        // first disk in the boot order is a bootable disk, and if *that* isn't
        // a bootable disk, maybe the first disk is.
        //
        // TODO: theoretically we might want to accept configuration of a
        // specific guest OS adapter and avoid the guessing games. So far the
        // above supports existing tests and makes them "Just Work", but a more
        // complicated test may want more control here.
        let boot_disk = disks
            .iter()
            .find(|d| d.name == "boot-disk")
            .or_else(|| {
                if let Some(boot_order) = boot_order.as_ref() {
                    boot_order
                        .first()
                        .and_then(|name| disks.iter().find(|d| &d.name == name))
                } else {
                    None
                }
            })
            .or_else(|| disks.first())
            .expect("VM config includes at least one disk");

        // XXX: assuming all bootable images are equivalent to the first, or at
        // least the same guest OS kind.
        let DiskSource::Artifact(boot_artifact) = boot_disk.source else {
            unreachable!("boot disks always use artifacts as sources");
        };

        let (_, guest_os_kind) = framework
            .artifact_store
            .get_guest_os_image(boot_artifact)
            .await
            .context("getting guest OS kind for boot disk")?;

        let mut disk_handles = Vec::new();
        for disk in disks.iter() {
            disk_handles.push(
                make_disk(disk.name.to_owned(), ctx, disk)
                    .await
                    .context("creating disk")?,
            );
        }

        let host_leaf_0 = cpuid_utils::host::query(CpuidIdent::leaf(0));
        let host_vendor = cpuid_utils::CpuidVendor::try_from(host_leaf_0)
            .map_err(|_| {
                anyhow::anyhow!(
                    "unknown host CPU vendor (leaf 0: {host_leaf_0:?})"
                )
            })?;

        let mut spec = InstanceSpec {
            board: Board {
                cpus: *cpus,
                memory_mb: *memory_mib,
                chipset: Chipset::default(),
                cpuid: cpuid.as_ref().map(|entries| Cpuid {
                    entries: entries.clone(),
                    vendor: match host_vendor {
                        cpuid_utils::CpuidVendor::Amd => CpuidVendor::Amd,
                        cpuid_utils::CpuidVendor::Intel => CpuidVendor::Intel,
                    },
                }),
                guest_hv_interface: guest_hv_interface
                    .as_ref()
                    .cloned()
                    .unwrap_or_default(),
                cpu_topology: *cpu_topology,
            },
            components: Default::default(),
            smbios: None,
        };

        // Iterate over the collection of disks and handles and add spec
        // elements for all of them. This assumes the disk handles were created
        // in the correct order: boot disk first, then in the data disks'
        // iteration order.
        let all_disks = disks.iter().zip(disk_handles.iter());
        for (req, hdl) in all_disks {
            let pci_path = PciPath::new(0, req.pci_device_num, 0).unwrap();
            let backend_spec = hdl.backend_spec();
            let device_name = hdl.device_name().clone();
            let backend_name = device_name.clone().into_backend_name();
            let device_spec = match req.interface {
                DiskInterface::Virtio => Component::VirtioDisk(VirtioDisk {
                    backend_id: SpecKey::Name(
                        backend_name.clone().into_string(),
                    ),
                    pci_path,
                }),
                DiskInterface::Nvme { has_write_cache } => {
                    Component::NvmeDisk(NvmeDisk {
                        backend_id: SpecKey::Name(
                            backend_name.clone().into_string(),
                        ),
                        pci_path,
                        serial_number: nvme_serial_from_str(
                            device_name.as_str(),
                            // Omicron supplies (or will supply, as of this writing)
                            // 0 as the padding byte to maintain compatibility for
                            // existing disks. Match that behavior here so that PHD
                            // and Omicron VM configurations are as similar as
                            // possible.
                            0,
                        ),
                        has_write_cache,
                    })
                }
            };

            let _old = spec
                .components
                .insert(device_name.into_string().into(), device_spec);
            assert!(_old.is_none());
            let _old = spec
                .components
                .insert(backend_name.into_string().into(), backend_spec);
            assert!(_old.is_none());
        }

        // Create the same serial ports as Omicron and propolis-cli to generate
        // consistent ACPI tables.
        for (name, port) in [
            ("com1", SerialPortNumber::Com1),
            ("com2", SerialPortNumber::Com2),
            ("com3", SerialPortNumber::Com3),
            ("com4", SerialPortNumber::Com4),
        ] {
            let _old = spec.components.insert(
                name.into(),
                Component::SerialPort(SerialPort { num: port }),
            );
        }

        if let Some(boot_order) = boot_order.as_ref() {
            let _old = spec.components.insert(
                "boot-settings".into(),
                Component::BootSettings(BootSettings {
                    order: boot_order
                        .iter()
                        .map(|item| BootOrderEntry {
                            id: SpecKey::Name(item.to_string()),
                        })
                        .collect(),
                }),
            );
            assert!(_old.is_none());
        }

        if let Some(vsock) = vsock {
            let _old = spec
                .components
                .insert("vsock".into(), Component::VirtioSocket(*vsock));
            assert!(_old.is_none());
        }

        if let Some(mig) = migration_failure.as_ref() {
            let _old = spec.components.insert(
                "migration-failure".into(),
                Component::MigrationFailureInjector(mig.clone()),
            );
            assert!(_old.is_none());
        }

        // Generate random identifiers for this instance's timeseries metadata.
        let sled_id = Uuid::new_v4();
        let metadata = InstanceMetadata {
            project_id: Uuid::new_v4(),
            silo_id: Uuid::new_v4(),
            sled_id,
            sled_model: "pheidippes".into(),
            sled_revision: 1,
            sled_serial: sled_id.to_string(),
        };

        Ok(VmSpec::new(
            vm_name.clone(),
            spec,
            disk_handles,
            guest_os_kind,
            bootrom_path,
            metadata,
        ))
    }
}

async fn make_disk(
    device_name: String,
    ctx: &TestCtx,
    req: &DiskRequest<'_>,
) -> anyhow::Result<Arc<dyn DiskConfig>> {
    let device_name = DeviceName::new(device_name);
    let framework = &ctx.framework;

    Ok(match req.backend {
        DiskBackend::File => framework
            .disk_factory
            .create_file_backed_disk(device_name, &req.source)
            .await
            .with_context(|| {
                format!("creating new file-backed disk from {:?}", req.source,)
            })? as Arc<dyn DiskConfig>,
        DiskBackend::Crucible { min_disk_size_gib, block_size } => framework
            .disk_factory
            .create_crucible_disk(
                device_name,
                &req.source,
                min_disk_size_gib,
                block_size,
                &ctx.output_dir,
            )
            .await
            .with_context(|| {
                format!(
                    "creating new Crucible-backed disk from {:?}",
                    req.source,
                )
            })?
            as Arc<dyn DiskConfig>,
        DiskBackend::InMemory { readonly } => framework
            .disk_factory
            .create_in_memory_disk(device_name, &req.source, readonly)
            .await
            .with_context(|| {
                format!("creating new in-memory disk from {:?}", req.source)
            })?
            as Arc<dyn DiskConfig>,
    })
}
