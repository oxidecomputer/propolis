// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

pub use phd_testcase;

mod acpi_shutdown;
mod boot_order;
mod cpuid;
mod crucible;
mod disk;
mod firmware;
mod framework;
mod hw;
mod hyperv;
mod migrate;
mod server_state_machine;
mod smbios;
mod smoke;
mod stats;
mod vsock;

// Beyond the tests above, this file contains some helpers to launch test VMs
// with specific parameterizations.

use phd_testcase::phd_framework::TestVm;
use phd_testcase::TestCtx;
use propolis_client::instance_spec::CpuTopology;

/// Launches a test VM with a specified CPU topology, but CPUID leaves otherwise
/// taken from the host system.
async fn launch_test_vm_with_topo(
    ctx: &TestCtx,
    vm_name: &str,
    guest_topo: CpuTopology,
) -> anyhow::Result<TestVm> {
    let mut cfg = ctx.vm_config_builder(vm_name);
    cfg.cpu_topology(guest_topo);
    let mut vm = ctx.spawn_vm(&cfg, None).await?;
    vm.launch().await?;
    vm.wait_to_boot().await?;

    Ok(vm)
}
