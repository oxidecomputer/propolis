// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use crate::latest::components::board::{CpuTopology, TopoAction, TopoLeaves};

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
}
