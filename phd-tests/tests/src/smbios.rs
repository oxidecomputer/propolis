// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use phd_framework::TestVm;
use phd_testcase::*;
use propolis_client::instance_spec::CpuTopology;

/// The core and thread counts of an SMBIOS Type 4 (Processor Information)
/// structure, in either their byte-sized or word-sized form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Counts<T> {
    core_count: T,
    core_enabled: T,
    thread_count: T,
}

impl<T> Counts<T> {
    fn map<U>(self, f: impl Fn(T) -> U) -> Counts<U> {
        Counts {
            core_count: f(self.core_count),
            core_enabled: f(self.core_enabled),
            thread_count: f(self.thread_count),
        }
    }
}

/// The fields of an SMBIOS Type 4 structure the topology tests care about.
struct Type4 {
    /// The original byte-sized counts which saturate at 0xff.
    counts: Counts<u8>,
    /// The word-sized counts added in SMBIOS 3.0.
    counts2: Option<Counts<u16>>,
    characteristics: u16,
}

impl Type4 {
    /// Processor Characteristics bit 4: the processor supports hardware
    /// threads (SMT).
    const HARDWARE_THREAD: u16 = 1 << 4;

    fn parse(raw: &[u8]) -> Self {
        assert_eq!(raw[0], 4, "structure type");
        let len = usize::from(raw[1]);
        assert!(len >= 0x28, "Type 4 is at least the SMBIOS 2.5 length");
        assert!(raw.len() >= len, "raw structure is at least its own length");

        let word = |off: usize| u16::from_le_bytes([raw[off], raw[off + 1]]);

        Self {
            counts: Counts {
                core_count: raw[0x23],
                core_enabled: raw[0x24],
                thread_count: raw[0x25],
            },
            counts2: (len >= 0x30).then(|| Counts {
                core_count: word(0x2a),
                core_enabled: word(0x2c),
                thread_count: word(0x2e),
            }),
            characteristics: word(0x26),
        }
    }

    #[track_caller]
    fn check_counts(&self, expected: Counts<u16>) {
        // The byte-sized fields hold the count when it fits and 0xff otherwise.
        let saturated =
            expected.map(|count| u8::try_from(count).unwrap_or(0xff));
        assert_eq!(self.counts, saturated);

        match self.counts2 {
            Some(counts2) => assert_eq!(counts2, expected),
            None => assert!(
                [
                    saturated.core_count,
                    saturated.core_enabled,
                    saturated.thread_count
                ]
                .iter()
                .all(|&count| count != 0xff),
                "saturated counts need the SMBIOS 3.0 fields"
            ),
        }
    }
}

/// Splits a raw SMBIOS structure table.
///
/// Each structure is a 4-byte header of type (1B), length (1B) and handle (2B),
/// followed by its formatted section (up to `length` bytes), and then a set of
/// NUL-terminated strings that terminate with 2 NULs.
fn structures(table: &[u8]) -> Vec<&[u8]> {
    const END_OF_TABLE: u8 = 127;
    let mut result = Vec::new();
    let mut offset = 0;
    while offset + 4 <= table.len() {
        let len = usize::from(table[offset + 1]);
        let formatted = &table[offset..offset + len];
        result.push(formatted);
        if formatted[0] == END_OF_TABLE {
            break;
        }

        // Skip the strings
        let mut strings = offset + len;
        while table[strings..strings + 2] != [0, 0] {
            strings += 1;
        }
        offset = strings + 2;
    }
    result
}

/// Reads the guest's SMBIOS Type 4 structures from sysfs.
async fn guest_type4_structures(
    vm: &TestVm,
) -> Result<Vec<Type4>, TestSkippedError> {
    // The SMBIOS checking is, for now, dependent on the raw structure table
    // Linux exposes as /sys/firmware/dmi/tables/DMI.
    if !vm.guest_os_kind().is_linux() {
        phd_skip!(format!(
            "guest SMBIOS test does not yet have support for {:?}",
            vm.guest_os_kind()
        ));
    }

    let hex = vm
        .run_shell_command("xxd -p /sys/firmware/dmi/tables/DMI")
        .ignore_status()
        .await
        .expect("can dump the DMI table");
    if hex.contains("No such file or directory") {
        phd_skip!("guest SMBIOS test requires a kernel with CONFIG_DMI");
    }
    let hex: String = hex.split_whitespace().collect();
    let table = hex::decode(hex).expect("DMI table dump is hex");

    Ok(structures(&table)
        .into_iter()
        .filter(|structure| structure[0] == 4)
        .map(Type4::parse)
        .collect())
}

/// Checks that the guest sees one Type 4 structure per socket, each with
/// `expected_threads` threads.
async fn check_type4_hardware_thread(
    vm: &TestVm,
    expected_sockets: u16,
    expected_threads: u16,
    has_smt: bool,
) -> Result<(), TestSkippedError> {
    let structures = guest_type4_structures(vm).await?;
    assert_eq!(
        structures.len(),
        usize::from(expected_sockets),
        "Type 4 structures"
    );

    let expected_cores =
        if has_smt { expected_threads / 2 } else { expected_threads };
    for type4 in structures {
        type4.check_counts(Counts {
            core_count: expected_cores,
            core_enabled: expected_cores,
            thread_count: expected_threads,
        });

        let smbios_reports_smt =
            (type4.characteristics & Type4::HARDWARE_THREAD) != 0;
        assert_eq!(smbios_reports_smt, has_smt);
    }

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

    check_type4_hardware_thread(&vm, 1, num_cpus, true).await?;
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

    let vm = super::launch_test_vm_with_topo(
        ctx,
        "guest_smbios_single_socket_no_smt",
        test_topo,
    )
    .await?;

    check_type4_hardware_thread(&vm, 1, num_cpus, false).await?;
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

    // The legacy topology's SMBIOS describes one package of single-thread
    // cores, even though its CPUID leaves describe vCPU-many sockets.
    check_type4_hardware_thread(&vm, 1, num_cpus, false).await?;
}

#[phd_testcase]
async fn guest_smbios_two_sockets_smt(ctx: &TestCtx) {
    // Two sockets of two SMT cores each.
    const CPUS: u16 = 8;
    const SOCKETS: u16 = 2;
    let mut test_topo = CpuTopology::single_socket_zen3_zen5();
    test_topo.sockets = SOCKETS;
    test_topo.max_vcpus_sharing_l3 = CPUS / SOCKETS;

    let mut cfg = ctx.vm_config_builder("guest_smbios_two_sockets_smt");
    cfg.cpus(CPUS);
    cfg.cpu_topology(test_topo);
    let mut vm = ctx.spawn_vm(&cfg, None).await?;
    vm.launch().await?;
    vm.wait_to_boot().await?;

    check_type4_hardware_thread(&vm, SOCKETS, CPUS / SOCKETS, true).await?;
}

#[phd_testcase]
async fn guest_smbios_large_vcpu_count(ctx: &TestCtx) {
    // 256 single-thread cores in one socket. The byte-sized Type 4 counts
    // saturate at 255, so the guest has to read the word-sized SMBIOS 3.0
    // counts instead.
    const CPUS: u16 = 256;
    let mut test_topo = CpuTopology::single_socket_zen3_zen5();
    test_topo.has_smt = false;
    test_topo.max_vcpus_sharing_l3 /= 2;

    let mut cfg = ctx.vm_config_builder("guest_smbios_large_vcpu_count");
    cfg.cpus(CPUS);
    cfg.cpu_topology(test_topo);
    // Give the guest kernel room for its per-CPU allocations.
    cfg.memory_mib(2048);
    let mut vm = ctx.spawn_vm(&cfg, None).await?;
    vm.launch().await?;
    vm.wait_to_boot().await?;

    check_type4_hardware_thread(&vm, 1, CPUS, false).await?;
}
