// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! VM mainboard components. Every VM has a board, even if it has no other
//! peripherals.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::v1::components::board::{Chipset, Cpuid, GuestHypervisorInterface};

/// The action to take when considering the topology information included in a
/// particular CPUID leaf.
#[derive(Copy, Clone, PartialEq, Deserialize, Serialize, Debug, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TopoAction {
    Clear,
    Ignore,
    Specialize,
}

/// A collection of CPUID leaves to specialize for a board's `CpuTopology`.
///
/// Leaves may be selected here without being present in `Cpuid`, in which case
/// the extra selected topology leaves are ignored. Conversely, `Cpuid` leaves
/// with topology information that are not mentioned here probably indicate a
/// bug (at best, those leaves will probably indicate collection of single-core
/// sockets in the machine.)
#[derive(Copy, Clone, PartialEq, Deserialize, Serialize, Debug, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TopoLeaves {
    pub std_1: TopoAction,
    pub std_4: TopoAction,
    pub std_b: TopoAction,
    pub std_1f: TopoAction,
    pub ext_8: TopoAction,
    pub ext_1d: TopoAction,
    pub ext_1e: TopoAction,
}

/// A *very* simple topology for a VM's vCPUs.
///
/// Typically this will be configured as `has_smt: true` and one socket. Each
/// socket has the same number of vCPUs, so `Board::cpus` should evenly divide
/// by the number of sockets chosen here.
// TODO: Should this express a NUMA topology as well? Probably! Though an
// explicit topology would make migration trickier..
// TODO: How does this describe CPU bindings? Should it? Probably. Nexus will
// eventually make decisions about what VM's vCPUs are placed where on sleds,
// and we'll want to faithfully indicate information about what processors are
// physically adjacent .... *probably*; doing that makes it harder to migrate
// without starting to lie.
#[derive(Copy, Clone, PartialEq, Deserialize, Serialize, Debug, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CpuTopology {
    pub has_smt: bool,
    pub sockets: u16,
    pub max_vcpus_sharing_l3: u16,
    // One might imagine TopoLeaves on either `Cpuid` or here, with topology
    // information. I settled on Board->CpuTopology->TopoLeaves because
    // CpuTopology ultimately decides aspects like "how many sockets does the
    // guest think this board has", so the topology leaves we specialize are
    // more "part of the board" than "part of the CPUs going in the board".
    // Since a reasonable interpretation of CPUID leaves are that they come
    // "from" a CPU in a socket, it is a little funky that these aren't part of
    // `Cpuid`.
    //
    // Metaphysically speaking, there are kind of `MAX_CPUS *
    // permutations(TopoLeaves)` distinct "CPU SKUs" that could be present, so
    // what's really important is that the specialization `(Cpuid, vcpus,
    // CpuTopology) -> CpuidSet` is stable.
    pub topo_leaves: TopoLeaves,
}

impl CpuTopology {
    /// A `CpuTopology` describing the initial (and unintended) structure of
    /// "single-thread-per-socket" for a VM.
    ///
    /// This further implies vCPU-many single-thread sockets, which many guests
    /// either begrudgingly tolerate or worse, particularly for high socket
    /// counts. The worst cases here are OSes with fixed 64-entry arrays where a
    /// "socket 65" or above causes stray memory accesses! This constructor is
    /// exclusively to support VMs on the "initial" virtual platform, in
    /// contrast to the "generic" virtual platform with a more normal
    /// 2-threads-per-core single-socket topology.
    pub fn legacy_single_thread_sockets(cpus: u16) -> Self {
        Self {
            has_smt: true,
            sockets: cpus,
            // The initial CPU topology as presented was even funkier than
            // simply "vCPU-many single-thread sockets"; leaf 1
            // LogicalProcessorCount would be the number of vCPUs, pass a
            // pre-defined leaf Ext8 as-is that has a zeroed NC. Topology
            // information was zeroed, describing subleaves under Bh and leaf
            // 8000_001Eh.
            //
            // Worse, L3 caches were described as shared across all vCPUs, while
            // each vCPU appeared to be in a distinct package.
            //
            // Intel-only CPUID leaf 4h would be specialized when this initial
            // CPU topology was the default - it is only included here for
            // completeness in describing the "before explicit virtual
            // platforms" state of a propolis-server VM. The value of `std_4`
            // has no bearing on the behavior of an Oxide rack's VMs.
            max_vcpus_sharing_l3: cpus,
            topo_leaves: TopoLeaves {
                std_1: TopoAction::Specialize,
                std_4: TopoAction::Specialize,
                std_b: TopoAction::Clear,
                std_1f: TopoAction::Clear,
                ext_8: TopoAction::Ignore,
                ext_1d: TopoAction::Specialize,
                ext_1e: TopoAction::Clear,
            },
        }
    }

    pub fn single_socket_smt(max_vcpus_sharing_l3: u16) -> Self {
        Self {
            has_smt: true,
            sockets: 1,
            max_vcpus_sharing_l3,
            topo_leaves: TopoLeaves {
                std_1: TopoAction::Specialize,
                std_4: TopoAction::Specialize,
                std_b: TopoAction::Specialize,
                // This Intel-only leaf is not yet supported for specializing.
                std_1f: TopoAction::Clear,
                ext_8: TopoAction::Specialize,
                ext_1d: TopoAction::Specialize,
                ext_1e: TopoAction::Specialize,
            },
        }
    }

    /// The topology we expect to present for VMs that look like Zen 3 through
    /// Zen 5 systems. This indicates all vCPUs are in a single socket, with L3
    /// caches shared across up to 16 vCPUs.
    ///
    /// Outside an Oxide rack, this description happens to be appropriate for
    /// single-socket Zen 2 systems as well.
    ///
    /// While VMs may start and run without issue on Intel, the cache topology
    /// from this preset differs from any actual Intel processor; even in
    /// Granite Rapids with multiple chiplets, the L3 cache is logically unified
    /// across a package.
    pub fn single_socket_zen3_zen5() -> Self {
        Self::single_socket_smt(16)
    }
}

/// A VM's mainboard.
#[derive(Clone, Deserialize, Serialize, Debug, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Board {
    /// The number of virtual logical processors attached to this VM.
    pub cpus: u16,

    /// The amount of guest RAM attached to this VM.
    pub memory_mb: u64,

    /// The chipset to expose to guest software.
    pub chipset: Chipset,

    /// The hypervisor platform to expose to the guest. The default is a
    /// bhyve-compatible interface with no additional features.
    ///
    /// For compatibility with older versions of Propolis, this field is only
    /// serialized if it specifies a non-default interface.
    #[serde(
        default,
        skip_serializing_if = "GuestHypervisorInterface::is_default"
    )]
    pub guest_hv_interface: GuestHypervisorInterface,

    /// The CPUID values to expose to the guest. If `None`, bhyve will derive
    /// default values from the host's CPUID values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpuid: Option<Cpuid>,

    /// A *very* simplistic description of this VM's CPU topology.
    pub cpu_topology: CpuTopology,
}
