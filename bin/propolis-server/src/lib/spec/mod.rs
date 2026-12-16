// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Instance specs describe how to configure a VM and what components it has.
//!
//! This module defines a crate-internal instance spec type, [`Spec`], and its
//! constituent types, like [`Disk`] and [`Nic`]. Unlike the types in
//! [`propolis_api_types::instance_spec`], these internal types are not
//! `Serialize` and are never meant to be used over the wire in API requests or
//! the migration protocol. This allows them to change freely between Propolis
//! versions, so long as they can consistently be converted to and from the
//! wire-format types in the [`propolis_api_types`] crate. This, in turn, allows
//! [`Spec`] and its component types to take forms that might otherwise be hard
//! to change in a backward-compatible way.
//!
//! Types and operations here are copied as-needed into new version-specific
//! modules, as new versions of the `propolis-server` HTTP API are added.
//!
//! ## New Versions
//!
//! When adding a new API version, particularly when those API versions inclue a
//! new defintion for `InstanceSpec`, you will probably want to:
//!
//! * add a new `api_spec_vN` module for the new version, with conversions from
//!   `Spec` to the `vN::instance_spec::InstanceSpec` via the previous version
//!   and from `vN::instance_spec::InstanceSpec` to `Spec` via
//!   `latest_to_spec_builder()`
//! * adjust the formerly-latest module's `vN_to_spec_builder` to call
//!   `vN_to_spec_builder` and (try) converting `InstanceSpec` upwards to match.
//! * adjust the formerly-latest module's `Spec` to `InstanceSpec` conversion to
//!   be fallible, using `LegacyApiSpecError` instead of `ApiSpecError`

use std::collections::BTreeMap;
use std::num::NonZeroU16;

use cpuid_utils::CpuidSet;
use propolis_api_types::instance_spec::{
    components::{
        backends::{
            BlobStorageBackend, CrucibleStorageBackend, FileStorageBackend,
            VirtioNetworkBackend,
        },
        board::{
            Chipset, CpuTopology, GuestHypervisorInterface, TopoAction,
            TopoLeaves,
        },
        devices::{
            NvmeDisk, PciPciBridge, QemuPvpanic as QemuPvpanicDesc,
            SerialPortNumber, VirtioDisk, VirtioNic,
            VirtioSocket as VirtioSocketDesc,
        },
    },
    PciPath, SpecKey,
};
use propolis_api_types::instance_spec::{
    Component, InstanceSpec, SmbiosType1Input,
};
use propolis_api_types_versions::latest;
use thiserror::Error;

#[cfg(feature = "failure-injection")]
use propolis_api_types::instance_spec::components::devices::MigrationFailureInjector;

use propolis::common::VcpuId;
use propolis::cpuid::{SpecializeError, Specializer, TopoKind};
use propolis::firmware::acpi::AcpiVariant;
use propolis::topology::{ApicIdLayout, Smt};
#[cfg(feature = "falcon")]
use propolis_api_types::instance_spec::components::{
    backends::DlpiNetworkBackend,
    devices::{P9fs, SoftNpuP9, SoftNpuPciPort},
};

pub(crate) mod api_spec_latest;
pub(crate) mod api_spec_v1;
pub(crate) mod api_spec_v10;
pub(crate) mod api_spec_v2;
pub(crate) mod api_spec_v3;
pub(crate) mod api_spec_v6;
pub(crate) mod api_spec_v9;
pub(crate) mod builder;

#[cfg(test)]
mod cpuid_snapshot;

/// An error that can arise in converting
/// `propolis_api_types::instance_spec::InstanceSpec` to a propolis-server
/// `Spec`. To date, this is a subset of the errors that can arise in converting
/// older versions of `InstanceSpec` as well.
///
/// When adding a new `api_spec_v*`, it may be appropriate to either move this
/// error type into the formerly-latest module and add a new top-level type, or
/// to simply rename uses of this error in the formerly-latest module to
/// `LegacyApiSpecError`. Whichever is appropriate depends on how similar the
/// errors in the newly version are to the errors described here.
#[derive(Debug, Error)]
pub(crate) enum ApiSpecError {
    #[error(transparent)]
    Builder(#[from] builder::SpecBuilderError),

    #[error("storage backend {backend} not found for device {device}")]
    StorageBackendNotFound { backend: SpecKey, device: SpecKey },

    #[error("network backend {backend} not found for device {device}")]
    NetworkBackendNotFound { backend: SpecKey, device: SpecKey },

    #[allow(dead_code)]
    #[error("support for component {component} compiled out via {feature}")]
    FeatureCompiledOut { component: SpecKey, feature: &'static str },

    #[error("backend {0} not used by any device")]
    BackendNotUsed(SpecKey),
}

/// An error that can arise in converting any older versions of `InstanceSpec`
/// to a propolis-server `Spec`. To date, this may be any of the errors that can
/// occur in converting the most recent version of the spec, plus errors in
/// converting components to older API forms.
///
/// This type, as well as `ApiSpecError` are best-effort attempts to describe
/// the error space as we've seen it so far; if the "legacy" kinds of errors end
/// up variable it may make sense to revisit even having a "shared" error type
/// for these conversions.
#[derive(Debug, Error)]
pub(crate) enum LegacyApiSpecError {
    #[error(transparent)]
    SpecError(#[from] ApiSpecError),

    #[error("spec contains v1-incompatible component: {0}")]
    IncompatibleComponent(String),
}

/// `propolis-server` relies on `TryInto` to convert the API-provided
/// `InstanceSpec` to an internal `Spec`. When adding a new API version to
/// `propolis-server` you will probably want to take this implementation and
/// copy it into the no-longer-latest `api_spec_v*` module.
impl TryFrom<InstanceSpec> for Spec {
    type Error = ApiSpecError;

    fn try_from(value: InstanceSpec) -> Result<Self, Self::Error> {
        Ok(api_spec_v10::v10_to_spec_builder(value)?.finish())
    }
}

#[derive(Debug, Error)]
#[error("input component type can't convert to output type")]
pub struct ComponentTypeMismatch;

/// Error when validating a CPU topology.
#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum TopologyError {
    // XXX: More judicious use of NonZero to prevent this altogether?
    #[error("VM must have at least one vCPU")]
    InvalidCpuCount,
    // XXX: More judicious use of NonZero to prevent this altogether?
    #[error("VM must have at least one socket")]
    InvalidSocketCount,
    #[error("VM must have L3 caches spanning at least one vCPU")]
    InvalidMaxSharingL3,
    #[error("vCPUs must evenly be distributed across sockets")]
    NonHomogeneousSockets,
    #[error("multi-socket requires power-of-two vCPUs")]
    NonPowerOfTwoSockets,
    #[error("SMT requires an even number of vCPUs per socket")]
    InvalidThreadCount,
    #[error("max_vcpus_sharing_l3 must be a power of two")]
    NonPowerOfTwoL3Sharing,
    #[error("SMT sibling threads must share an L3 cache")]
    L3SmallerThanCore,
}

/// An instance specification that describes a VM's configuration and
/// components.
///
/// NOTE: This struct's fields are `pub` to make it convenient to access the
/// individual parts of a fully-constructed spec. Modules that consume specs may
/// assert that they are valid (no duplicate component names, no duplicate PCI
/// device paths, etc.). When constructing a new spec, use the
/// [`builder::SpecBuilder`] struct to catch requests that violate these
/// invariants.
///
/// ### Relationship to migration
///
/// As Propolis' internal representation of a VM, conversion to/from `Spec` is a
/// front-and-center concern for migrating from a current Propolis to some other
/// newer or older `propolis-server`. See the module comment in
/// [`lib/migrate/mod.rs`](crate::lib::migrate) for more about the relationships
/// between these types.
#[derive(Clone, Debug)]
pub(crate) struct Spec {
    pub board: Board,
    pub cpuid: CpuidSet,
    pub disks: BTreeMap<SpecKey, Disk>,
    pub nics: BTreeMap<SpecKey, Nic>,
    pub boot_settings: Option<BootSettings>,

    pub serial: BTreeMap<SpecKey, SerialPort>,

    pub pci_pci_bridges: BTreeMap<SpecKey, PciPciBridge>,
    pub pvpanic: Option<QemuPvpanic>,

    pub vsock: Option<VirtioSocket>,

    #[cfg(feature = "failure-injection")]
    pub migration_failure: Option<MigrationFailure>,

    #[cfg(feature = "falcon")]
    pub softnpu: SoftNpu,

    // This is an option because in v1::instance_spec::InstanceSpec the defaults
    // `None` would imply came from the data outside the `InstanceSpec` itself;
    // instance properties, for the instance's UUID, in particular. Two
    // options here are to have `Builder` take the instance's UUID at all times
    // and only sometimes synthesize `SmbiosType1Input` if nothing else is
    // provided, or allow this to be `None` and interpret that in "the old way"
    // when instantiating the SMBIOS tables. We've gone with the latter.
    // Alternatively, we could scratch `Builder` entirely and have open-coded
    // functions to translate `InstanceSpec` to a `Spec`, and have v1 of *those*
    // take the requisite ancillary data.
    //
    // If (when!) we remove `v1` types - they are wholly from before any kind of
    // live migration was supported - this can be de-Option'd.
    pub smbios_type1_input: Option<SmbiosType1Input>,
}

/// The VM's mainboard.
///
/// This is distinct from the [instance spec `Board`] so that it can exclude
/// fields (such as CPUID information) that need to be checked for validity
/// before being included in an internal spec.
///
/// [instance spec `Board`]: propolis_api_types::instance_spec::components::board::Board
#[derive(Clone, Debug)]
pub(crate) struct Board {
    pub cpus: u16,
    pub memory_mb: u64,
    pub chipset: Chipset,
    pub guest_hv_interface: GuestHypervisorInterface,
    pub topology: VmTopology,

    // XXX: expose via the API once more variants are implemented.
    pub acpi_variant: AcpiVariant,
}

impl Spec {
    /// Creates a spec for a VM with the supplied `board` and `cpuid` and no
    /// other components.
    pub fn new(board: Board, cpuid: CpuidSet) -> Self {
        Self {
            board,
            cpuid,
            disks: BTreeMap::new(),
            nics: BTreeMap::new(),
            boot_settings: None,
            serial: BTreeMap::new(),
            pci_pci_bridges: BTreeMap::new(),
            pvpanic: None,
            vsock: None,
            #[cfg(feature = "failure-injection")]
            migration_failure: None,
            #[cfg(feature = "falcon")]
            softnpu: SoftNpu::default(),
            smbios_type1_input: None,
        }
    }
}

/// A fully resolved view of a VM's CPU topology based on the [`CpuTopology`]
/// and CPU count requested in the instance spec.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VmTopology {
    /// The CPU topology as originally provided in the instance spec.
    spec: CpuTopology,
    /// Whether the topology is considered legacy.
    legacy: bool,
    /// The computed APIC ID layout from the requested CPU topology.
    apic_id_layout: ApicIdLayout,
}

impl VmTopology {
    /// Validates the topology given in the instance space (`spec_topology`)
    /// for a VM with `cpus` vCPUs and resolves how it should be rendered to the
    /// guest for both legacy and non-legacy topologies.
    pub fn new(
        cpus: u16,
        spec_topology: CpuTopology,
    ) -> Result<Self, TopologyError> {
        let CpuTopology { has_smt, sockets, max_vcpus_sharing_l3, .. } =
            spec_topology;
        let cpus_nz =
            NonZeroU16::new(cpus).ok_or(TopologyError::InvalidCpuCount)?;
        if sockets == 0 {
            return Err(TopologyError::InvalidSocketCount);
        }
        if !cpus.is_multiple_of(sockets) {
            return Err(TopologyError::NonHomogeneousSockets);
        }
        let max_vcpus_sharing_l3 = NonZeroU16::new(max_vcpus_sharing_l3)
            .ok_or(TopologyError::InvalidMaxSharingL3)?;
        let legacy =
            spec_topology == CpuTopology::legacy_single_thread_sockets(cpus);

        let apic_id_layout = if legacy {
            // The legacy topology's `has_smt: true` has only ever meant
            // "report L1/L2 as shared by two threads". Its vCPUs are
            // single-thread cores everywhere else: leaf B and 8000_001E are
            // cleared, and SMBIOS reports a core per vCPU with no hardware
            // threads. Keep rendering it that way so existing instances see
            // the same CPUID and SMBIOS.
            ApicIdLayout::contiguous(cpus_nz, Smt::Disabled)
                .with_max_vcpus_sharing_l3(max_vcpus_sharing_l3)
                .with_vcpus_sharing_l1l2(NonZeroU16::new(2).unwrap())
        } else {
            // A package is a power-of-two range of APIC IDs and with contiguous
            // IDs we thus require a power-of-two number of vCPUs per socket.
            // Non-power-of-two sockets may be supported in the future by
            // using a sparse APIC ID layout.
            let vcpus_per_socket = cpus / sockets;
            if sockets > 1 && !vcpus_per_socket.is_power_of_two() {
                return Err(TopologyError::NonPowerOfTwoSockets);
            }
            if has_smt && !vcpus_per_socket.is_multiple_of(2) {
                return Err(TopologyError::InvalidThreadCount);
            }

            // An L3 domain is a power-of-two range of APIC IDs, so a cap that
            // isn't one would be rounded up and guests would see the rounded
            // count, not the requested one. Only allow that when the cap
            // covers the whole socket, where it's merely an upper bound.
            // Likewise, a cap smaller than a core would be raised to a core.
            let l3 = max_vcpus_sharing_l3.get();
            if l3 < vcpus_per_socket && !l3.is_power_of_two() {
                return Err(TopologyError::NonPowerOfTwoL3Sharing);
            }
            if has_smt && l3 < 2 {
                return Err(TopologyError::L3SmallerThanCore);
            }

            let smt = if has_smt { Smt::Enabled } else { Smt::Disabled };
            let sockets =
                NonZeroU16::new(sockets).expect("checked non-zero above");
            ApicIdLayout::from_ids_multi(0..cpus, smt, sockets)
                .expect(
                    "contiguous IDs split into power-of-two sockets of at \
                     least a core each",
                )
                .with_max_vcpus_sharing_l3(max_vcpus_sharing_l3)
        };

        Ok(Self { spec: spec_topology, legacy, apic_id_layout })
    }

    /// The topology as originally provided in the instance spec. This is only
    /// meant for converting back into an instance spec.
    pub fn as_spec(&self) -> CpuTopology {
        self.spec
    }

    /// Whether this is the legacy single-thread-per-socket topology. This is
    /// only for deciding whether the topology can be expressed in instance
    /// spec versions from before CPU topology was configurable.
    pub fn is_legacy(&self) -> bool {
        self.legacy
    }

    /// Specializes the CPUID leaves in `set` for vCPU `vcpu` according to
    /// this topology.
    pub fn specialize_cpuid(
        &self,
        vcpu: VcpuId,
        set: CpuidSet,
    ) -> Result<CpuidSet, SpecializeError> {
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
        let TopoLeaves { std_1, std_4, std_b, std_1f, ext_8, ext_1d, ext_1e } =
            self.spec.topo_leaves;
        let mut leaves_to_set = Vec::new();
        let mut leaves_to_clear = Vec::new();
        for (action, leaf) in [
            (std_1, TopoKind::Std1),
            (std_4, TopoKind::Std4),
            (std_b, TopoKind::StdB),
            (std_1f, TopoKind::Std1F),
            (ext_8, TopoKind::Ext8),
            (ext_1d, TopoKind::Ext1D),
            (ext_1e, TopoKind::Ext1E),
        ] {
            match action {
                TopoAction::Ignore => {}
                TopoAction::Clear => leaves_to_clear.push(leaf),
                TopoAction::Specialize => {
                    leaves_to_clear.push(leaf);
                    leaves_to_set.push(leaf);
                }
            }
        }

        Specializer::new()
            .with_cpu_topo(leaves_to_set.into_iter())
            .clear_cpu_topo(leaves_to_clear.into_iter())
            .execute(set, self.apic_id_layout(), vcpu)
    }

    /// The layout of the VM's vCPUs.
    pub fn apic_id_layout(&self) -> &ApicIdLayout {
        &self.apic_id_layout
    }
}

#[derive(Clone, Debug)]
pub(crate) struct BootSettings {
    pub name: SpecKey,
    pub order: Vec<BootOrderEntry>,
}

#[derive(Clone, Debug)]
pub(crate) struct BootOrderEntry {
    pub device_id: SpecKey,
}

impl
    From<propolis_api_types::instance_spec::components::devices::BootOrderEntry>
    for BootOrderEntry
{
    fn from(
        value: propolis_api_types::instance_spec::components::devices::BootOrderEntry,
    ) -> Self {
        Self { device_id: value.id.clone() }
    }
}

impl From<BootOrderEntry>
    for propolis_api_types::instance_spec::components::devices::BootOrderEntry
{
    fn from(value: BootOrderEntry) -> Self {
        Self { id: value.device_id }
    }
}

/// Describes the device half of a [`Disk`].
#[derive(Clone, Debug)]
pub enum StorageDevice {
    Virtio(VirtioDisk),
    Nvme(NvmeDisk),
}

impl StorageDevice {
    pub fn kind(&self) -> &'static str {
        match self {
            StorageDevice::Virtio(_) => "virtio",
            StorageDevice::Nvme(_) => "nvme",
        }
    }

    pub fn pci_path(&self) -> PciPath {
        match self {
            StorageDevice::Virtio(disk) => disk.pci_path,
            StorageDevice::Nvme(disk) => disk.pci_path,
        }
    }

    pub fn backend_id(&self) -> &SpecKey {
        match self {
            StorageDevice::Virtio(disk) => &disk.backend_id,
            StorageDevice::Nvme(disk) => &disk.backend_id,
        }
    }
}

impl From<StorageDevice> for latest::instance_spec::Component {
    fn from(value: StorageDevice) -> Self {
        match value {
            StorageDevice::Virtio(d) => Self::VirtioDisk(d),
            StorageDevice::Nvme(d) => Self::NvmeDisk(d),
        }
    }
}

impl TryFrom<Component> for StorageDevice {
    type Error = ComponentTypeMismatch;

    fn try_from(value: Component) -> Result<Self, Self::Error> {
        match value {
            Component::VirtioDisk(d) => Ok(Self::Virtio(d)),
            Component::NvmeDisk(d) => Ok(Self::Nvme(d)),
            _ => Err(ComponentTypeMismatch),
        }
    }
}

/// Describes the backend half of a [`Disk`].
#[derive(Clone, Debug)]
pub enum StorageBackend {
    Crucible(CrucibleStorageBackend),
    File(FileStorageBackend),
    Blob(BlobStorageBackend),
}

impl StorageBackend {
    pub fn kind(&self) -> &'static str {
        match self {
            StorageBackend::Crucible(_) => "crucible",
            StorageBackend::File(_) => "file",
            StorageBackend::Blob(_) => "backend",
        }
    }

    pub fn read_only(&self) -> bool {
        match self {
            StorageBackend::Crucible(be) => be.readonly,
            StorageBackend::File(be) => be.readonly,
            StorageBackend::Blob(be) => be.readonly,
        }
    }
}

impl From<StorageBackend> for Component {
    fn from(value: StorageBackend) -> Self {
        match value {
            StorageBackend::Crucible(be) => Self::CrucibleStorageBackend(be),
            StorageBackend::File(be) => Self::FileStorageBackend(be),
            StorageBackend::Blob(be) => Self::BlobStorageBackend(be),
        }
    }
}

impl TryFrom<Component> for StorageBackend {
    type Error = ComponentTypeMismatch;

    fn try_from(value: Component) -> Result<Self, Self::Error> {
        match value {
            Component::CrucibleStorageBackend(be) => Ok(Self::Crucible(be)),
            Component::FileStorageBackend(be) => Ok(Self::File(be)),
            Component::BlobStorageBackend(be) => Ok(Self::Blob(be)),
            _ => Err(ComponentTypeMismatch),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Disk {
    pub device_spec: StorageDevice,
    pub backend_spec: StorageBackend,
}

#[derive(Clone, Debug)]
pub struct Nic {
    pub device_spec: VirtioNic,
    pub backend_spec: VirtioNetworkBackend,
}

/// A kind of device to install as the listener on a COM port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerialPortDevice {
    Uart,

    #[cfg(feature = "falcon")]
    SoftNpu,
}

impl std::fmt::Display for SerialPortDevice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                SerialPortDevice::Uart => "uart",

                #[cfg(feature = "falcon")]
                SerialPortDevice::SoftNpu => "softnpu",
            }
        )
    }
}

#[derive(Clone, Debug)]
pub struct SerialPort {
    pub num: SerialPortNumber,
    pub device: SerialPortDevice,
}

#[derive(Clone, Debug)]
pub struct QemuPvpanic {
    #[allow(dead_code)]
    pub id: SpecKey,
    pub spec: QemuPvpanicDesc,
}

#[derive(Clone, Debug)]
pub struct VirtioSocket {
    pub id: SpecKey,
    pub spec: VirtioSocketDesc,
}

#[cfg(feature = "failure-injection")]
#[derive(Clone, Debug)]
pub struct MigrationFailure {
    pub id: SpecKey,
    pub spec: MigrationFailureInjector,
}

#[cfg(feature = "falcon")]
#[derive(Clone, Debug)]
pub struct SoftNpuPort {
    pub link_name: String,
    pub backend_name: SpecKey,
    pub backend_spec: DlpiNetworkBackend,
}

#[cfg(feature = "falcon")]
#[derive(Clone, Debug, Default)]
pub struct SoftNpu {
    pub pci_port: Option<SoftNpuPciPort>,
    pub ports: BTreeMap<SpecKey, SoftNpuPort>,
    pub p9_device: Option<SoftNpuP9>,
    pub p9fs: Option<P9fs>,
}

#[cfg(test)]
mod test {
    use super::*;

    use propolis::topology::Package;

    #[derive(Debug, PartialEq)]
    struct SmbiosParams {
        packages: Vec<Package>,
        smt: bool,
    }

    fn smbios_from_spec(
        cpus: u16,
        topo: CpuTopology,
    ) -> Result<SmbiosParams, TopologyError> {
        let vm_topo = VmTopology::new(cpus, topo)?;
        assert_eq!(vm_topo.as_spec(), topo);
        let layout = vm_topo.apic_id_layout();
        Ok(SmbiosParams { packages: layout.packages(), smt: layout.has_smt() })
    }

    fn packages(sockets: u16, num_cores: u16, num_vcpus: u16) -> Vec<Package> {
        (0..u32::from(sockets))
            .map(|index| Package { index, num_cores, num_vcpus })
            .collect()
    }

    #[test]
    fn legacy_topology() {
        // The legacy topology, including with odd vCPU counts, claims
        // vCPU-many sockets, but SMBIOS reports every vCPU as a core with no
        // hardware threads.
        for cpus in [1, 7, 8] {
            let topo = CpuTopology::legacy_single_thread_sockets(cpus);
            let vm_topo = VmTopology::new(cpus, topo).unwrap();
            assert!(vm_topo.is_legacy());
            assert_eq!(vm_topo.apic_id_layout().threads_per_l1l2(), 2);
            assert_eq!(
                smbios_from_spec(cpus, topo),
                Ok(SmbiosParams {
                    packages: packages(1, cpus, cpus),
                    smt: false,
                }),
                "Legacy Topology {cpus} vCPUs"
            );
        }
    }

    #[test]
    fn non_legacy_topologies() {
        let smt = CpuTopology::single_socket_zen3_zen5();
        assert!(!VmTopology::new(8, smt).unwrap().is_legacy());
        assert_eq!(
            smbios_from_spec(8, smt),
            Ok(SmbiosParams { packages: packages(1, 4, 8), smt: true })
        );
        assert_eq!(
            smbios_from_spec(7, smt),
            Err(TopologyError::InvalidThreadCount)
        );

        let no_smt = CpuTopology { has_smt: false, ..smt };
        assert_eq!(
            smbios_from_spec(7, no_smt),
            Ok(SmbiosParams { packages: packages(1, 7, 7), smt: false })
        );

        // Sockets must hold a power of two vCPUs, and with SMT at least two.
        let two_sockets = CpuTopology { sockets: 2, ..smt };
        assert_eq!(
            smbios_from_spec(8, two_sockets),
            Ok(SmbiosParams { packages: packages(2, 2, 4), smt: true })
        );
        assert_eq!(
            smbios_from_spec(12, two_sockets),
            Err(TopologyError::NonPowerOfTwoSockets)
        );
        assert_eq!(
            smbios_from_spec(2, two_sockets),
            Err(TopologyError::InvalidThreadCount)
        );
        assert_eq!(
            smbios_from_spec(12, CpuTopology { sockets: 2, ..no_smt }),
            Err(TopologyError::NonPowerOfTwoSockets)
        );
        assert_eq!(
            smbios_from_spec(2, CpuTopology { sockets: 2, ..no_smt }),
            Ok(SmbiosParams { packages: packages(2, 1, 1), smt: false })
        );
        assert_eq!(
            smbios_from_spec(6, CpuTopology { sockets: 4, ..smt }),
            Err(TopologyError::NonHomogeneousSockets)
        );
        assert_eq!(
            smbios_from_spec(8, CpuTopology { sockets: 0, ..smt }),
            Err(TopologyError::InvalidSocketCount)
        );
        assert_eq!(
            smbios_from_spec(0, smt),
            Err(TopologyError::InvalidCpuCount)
        );

        // A legacy topology for a different vCPU count is not legacy.
        let mismatched = CpuTopology::legacy_single_thread_sockets(4);
        let vm_topo = VmTopology::new(8, mismatched).unwrap();
        assert!(!vm_topo.is_legacy());
        assert_eq!(
            smbios_from_spec(8, mismatched),
            Ok(SmbiosParams { packages: packages(4, 1, 2), smt: true })
        );
    }

    #[test]
    fn l3_sharing_rules() {
        let topo = |has_smt, max_vcpus_sharing_l3| CpuTopology {
            has_smt,
            ..CpuTopology::single_socket_smt(max_vcpus_sharing_l3)
        };
        let threads_per_l3 = |cpus, topo| {
            VmTopology::new(cpus, topo)
                .map(|vm_topo| vm_topo.apic_id_layout().threads_per_l3())
        };

        assert_eq!(threads_per_l3(12, topo(true, 4)), Ok(4));
        assert_eq!(threads_per_l3(12, topo(true, 8)), Ok(8));

        // A cap >= socket size is only an upper bound: the whole socket shares
        // one L3, whether or not the cap is a power of two.
        assert_eq!(threads_per_l3(12, topo(true, 12)), Ok(12));
        assert_eq!(threads_per_l3(12, topo(true, 16)), Ok(12));

        assert_eq!(
            threads_per_l3(12, topo(true, 6)),
            Err(TopologyError::NonPowerOfTwoL3Sharing)
        );
        assert_eq!(
            threads_per_l3(12, topo(false, 6)),
            Err(TopologyError::NonPowerOfTwoL3Sharing)
        );

        assert_eq!(threads_per_l3(4, topo(false, 1)), Ok(1));
        assert_eq!(
            threads_per_l3(4, topo(true, 1)),
            Err(TopologyError::L3SmallerThanCore)
        );
        assert_eq!(threads_per_l3(4, topo(true, 2)), Ok(2));

        // With multiple sockets the rules apply per socket, and the L3 is
        // capped at the socket.
        let two_sockets =
            |has_smt, l3| CpuTopology { sockets: 2, ..topo(has_smt, l3) };
        assert_eq!(threads_per_l3(32, two_sockets(true, 8)), Ok(8));
        assert_eq!(threads_per_l3(32, two_sockets(true, 16)), Ok(16));
        assert_eq!(threads_per_l3(32, two_sockets(true, 32)), Ok(16));
        assert_eq!(
            threads_per_l3(32, two_sockets(true, 12)),
            Err(TopologyError::NonPowerOfTwoL3Sharing)
        );
    }
}
