// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use phd_framework::TestVm;
use phd_testcase::*;
use propolis_client::instance_spec::CpuTopology;

async fn check_type4_hardware_thread(
    vm: &TestVm,
    expected_threads: u16,
    has_smt: bool,
) -> Result<(), TestSkippedError> {
    // The SMBIOS checking is, for now, dependent on dmidecode (and so, Linux).
    if !vm.guest_os_kind().is_linux() {
        phd_skip!(format!(
            "guest topo test does not yet have support for {:?}",
            vm.guest_os_kind()
        ));
    }

    let dmidecode_path = vm
        .run_shell_command("which dmidecode")
        .ignore_status()
        .await
        .expect("can run which");

    if dmidecode_path.is_empty() {
        phd_skip!("guest SMBIOS table test currently requires dmidecode");
    }

    let dmi_lines = vm
        .run_shell_command("dmidecode -t 4")
        .await
        .expect("can run dmidecode");

    let dmi_lines: Vec<&str> = dmi_lines.split("\n").collect();

    fn get_field<'data>(
        lines: &[&'data str],
        field: &'static str,
    ) -> &'data str {
        let line = lines
            .iter()
            .find(|line| line.trim().starts_with(field))
            .expect("field is present");

        let prefix = format!("{field}: ");
        line.trim()
            .strip_prefix(&prefix)
            .expect("field is followed by a colon and space")
    }

    let core_count: u16 = get_field(&dmi_lines, "Core Count").parse().unwrap();
    let core_enabled: u16 =
        get_field(&dmi_lines, "Core Enabled").parse().unwrap();
    let thread_count: u16 =
        get_field(&dmi_lines, "Thread Count").parse().unwrap();

    let expected_cores =
        if has_smt { expected_threads / 2 } else { expected_threads };
    assert_eq!(core_count, expected_cores);
    assert_eq!(core_count, core_enabled);
    assert_eq!(thread_count, expected_threads);

    let characteristics: Vec<&str> = dmi_lines
        .into_iter()
        .skip_while(|line| !line.ends_with("Characteristics:"))
        .collect();

    let smbios_reports_smt =
        characteristics.iter().any(|line| line.contains("Hardware Thread"));

    assert_eq!(smbios_reports_smt, has_smt);

    Ok(())
}

#[phd_testcase]
async fn guest_smbios_single_socket_smt(ctx: &TestCtx) {
    let num_cpus = ctx.default_guest_cpus();
    let test_topo = CpuTopology::single_socket_zen3_zen5();

    let vm = super::launch_test_vm_with_topo(
        ctx,
        "guest_smbios_single_socket_smt",
        test_topo,
    )
    .await?;

    check_type4_hardware_thread(&vm, num_cpus, true).await?;
}

#[phd_testcase]
async fn guest_smbios_single_socket_no_smt(ctx: &TestCtx) {
    let num_cpus = ctx.default_guest_cpus();
    let mut test_topo = CpuTopology::single_socket_zen3_zen5();
    test_topo.has_smt = false;
    assert!(
        test_topo.max_vcpus_sharing_l3.is_multiple_of(2),
        "single_socket_zen3_zen5 max vCPUs sharing L3 is even"
    );
    test_topo.max_vcpus_sharing_l3 /= 2;

    // This is unconditional, and you'd think to just make phd_skip!()
    // top-level. It's hard to avoid unused code warnings from the macro
    // expansion that way, so this will do for now.
    if !test_topo.has_smt {
        phd_skip!(
            "propolis-server does not yet support \
             guest topologies with has_smt=false"
        );
    }

    let vm = super::launch_test_vm_with_topo(
        ctx,
        "guest_smbios_single_socket_no_smt",
        test_topo,
    )
    .await?;

    check_type4_hardware_thread(&vm, num_cpus, false).await?;
}

#[phd_testcase]
async fn guest_smbios_legacy_single_thread_sockets(ctx: &TestCtx) {
    let num_cpus = ctx.default_guest_cpus();
    let test_topo = CpuTopology::legacy_single_thread_sockets(num_cpus);

    let vm = super::launch_test_vm_with_topo(
        ctx,
        "guest_smbios_legacy_single_thread_sockets",
        test_topo,
    )
    .await?;

    check_type4_hardware_thread(&vm, num_cpus, false).await?;
}
