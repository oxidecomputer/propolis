// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Snapshot of the CPUID leaves that [`VmTopology::specialize_cpuid`] produces
//! for the CPU topologies propolis-server accepts.
//!
//! Ideally a given instance spec produces the same guest-visible output.
//! This test includes profiles akin to what Nexus would for the product
//! which should remain pinned.
//!
//! Rerun with `EXPECTORATE=overwrite` to accept intended changes.

use std::collections::BTreeSet;
use std::fmt::Write;

use cpuid_utils::{CpuidIdent, CpuidSet, CpuidValues, CpuidVendor};
use propolis::common::VcpuId;
use propolis_api_types::instance_spec::components::board::CpuTopology;

use super::VmTopology;

struct Entry {
    leaf: u32,
    subleaf: Option<u32>,
    regs: [u32; 4],
}

const fn leaf(leaf: u32, eax: u32, ebx: u32, ecx: u32, edx: u32) -> Entry {
    Entry { leaf, subleaf: None, regs: [eax, ebx, ecx, edx] }
}

const fn subleaf(
    leaf: u32,
    subleaf: u32,
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
) -> Entry {
    Entry { leaf, subleaf: Some(subleaf), regs: [eax, ebx, ecx, edx] }
}

/// Omicron's Milan CPU platform (RFD 314)
const MILAN_RFD314_LEAVES: &[Entry] = &[
    leaf(0x0, 0x0000000D, 0x68747541, 0x444D4163, 0x69746E65),
    leaf(0x1, 0x00A00F11, 0x00000800, 0xF6D83203, 0x078BFBFF),
    leaf(0x5, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x6, 0x00000004, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0x7, 0x0, 0x00000000, 0x219803A9, 0x00000600, 0x00000010),
    subleaf(0x7, 0x1, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0xD, 0x0, 0x00000007, 0x00000340, 0x00000340, 0x00000000),
    subleaf(0xD, 0x1, 0x00000007, 0x00000340, 0x00000000, 0x00000000),
    subleaf(0xD, 0x2, 0x00000100, 0x00000240, 0x00000000, 0x00000000),
    leaf(0x80000000, 0x80000021, 0x68747541, 0x444D4163, 0x69746E65),
    leaf(0x80000001, 0x00A00F11, 0x40000000, 0x444001F9, 0x25D3FBFF),
    leaf(0x80000002, 0x20444D41, 0x43595045, 0x31373720, 0x36205033),
    leaf(0x80000003, 0x6F432D34, 0x50206572, 0x65636F72, 0x726F7373),
    leaf(0x80000004, 0x20202020, 0x20202020, 0x20202020, 0x00202020),
    leaf(0x80000005, 0xFF40FF40, 0xFF40FF40, 0x20080140, 0x20080140),
    leaf(0x80000006, 0x48002200, 0x68004200, 0x02006140, 0x08009140),
    leaf(0x80000007, 0x00000000, 0x00000000, 0x00000000, 0x00000100),
    leaf(0x80000008, 0x00003030, 0x00000005, 0x00000000, 0x00000000),
    leaf(0x8000000A, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x80000019, 0xF040F040, 0xF0400000, 0x00000000, 0x00000000),
    leaf(0x8000001A, 0x00000006, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001B, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001C, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0x8000001D, 0x0, 0x00000121, 0x0000003F, 0x00000000, 0x00000000),
    subleaf(0x8000001D, 0x1, 0x00000143, 0x0000003F, 0x00000000, 0x00000000),
    subleaf(0x8000001D, 0x2, 0x00000163, 0x0000003F, 0x00000000, 0x00000000),
    leaf(0x8000001E, 0x00000000, 0x00000100, 0x00000000, 0x00000000),
    leaf(0x8000001F, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x80000021, 0x00000045, 0x00000000, 0x00000000, 0x00000000),
];

/// Omicron's Turin V2 CPU platform
const TURIN_V2_LEAVES: &[Entry] = &[
    leaf(0x0, 0x0000000D, 0x68747541, 0x444D4163, 0x69746E65),
    leaf(0x1, 0x00B00F21, 0x00000800, 0xF6D83203, 0x078BFBFF),
    leaf(0x5, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x6, 0x00000004, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0x7, 0x0, 0x00000001, 0xF1BB03A9, 0x18005F42, 0x00000110),
    subleaf(0x7, 0x1, 0x00000030, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0xD, 0x0, 0x000000E7, 0x00000980, 0x00000980, 0x00000000),
    subleaf(0xD, 0x1, 0x00000007, 0x00000980, 0x00000000, 0x00000000),
    subleaf(0xD, 0x2, 0x00000100, 0x00000240, 0x00000000, 0x00000000),
    subleaf(0xD, 0x5, 0x00000040, 0x00000340, 0x00000000, 0x00000000),
    subleaf(0xD, 0x6, 0x00000200, 0x00000380, 0x00000000, 0x00000000),
    subleaf(0xD, 0x7, 0x00000400, 0x00000580, 0x00000000, 0x00000000),
    leaf(0x80000000, 0x80000021, 0x68747541, 0x444D4163, 0x69746E65),
    leaf(0x80000001, 0x00B00F21, 0x40000000, 0x440001F1, 0x25D3FBFF),
    leaf(0x80000002, 0x6469784F, 0x69562065, 0x61757472, 0x7554206C),
    leaf(0x80000003, 0x2D6E6972, 0x656B696C, 0x6F725020, 0x73736563),
    leaf(0x80000004, 0x2020726F, 0x20202020, 0x20202020, 0x00202020),
    leaf(0x80000005, 0xFF60FF40, 0xFF60FF40, 0x300C0140, 0x20080140),
    leaf(0x80000006, 0x40802040, 0x60804040, 0x04006140, 0x00409140),
    leaf(0x80000007, 0x00000000, 0x00000000, 0x00000000, 0x00000100),
    leaf(0x80000008, 0x00003030, 0x20000005, 0x00000000, 0x00000000),
    leaf(0x8000000A, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001A, 0x0000000A, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001B, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001C, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001F, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x80000021, 0x411D8C47, 0x00000000, 0x00000000, 0x00000000),
];

/// Omicron's Turin V3 CPU platform
const TURIN_V3_LEAVES: &[Entry] = &[
    leaf(0x0, 0x0000000D, 0x68747541, 0x444D4163, 0x69746E65),
    leaf(0x1, 0x00B00F21, 0x00000800, 0xF6F83203, 0x078BFBFF),
    leaf(0x5, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x6, 0x00000004, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0x7, 0x0, 0x00000001, 0xF1BB03A9, 0x18005F42, 0x00000110),
    subleaf(0x7, 0x1, 0x00000030, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0xB, 0x0, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0xB, 0x1, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0xB, 0x2, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0xD, 0x0, 0x000000E7, 0x00000980, 0x00000980, 0x00000000),
    subleaf(0xD, 0x1, 0x00000007, 0x00000980, 0x00000000, 0x00000000),
    subleaf(0xD, 0x2, 0x00000100, 0x00000240, 0x00000000, 0x00000000),
    subleaf(0xD, 0x5, 0x00000040, 0x00000340, 0x00000000, 0x00000000),
    subleaf(0xD, 0x6, 0x00000200, 0x00000380, 0x00000000, 0x00000000),
    subleaf(0xD, 0x7, 0x00000400, 0x00000580, 0x00000000, 0x00000000),
    leaf(0x80000000, 0x80000021, 0x68747541, 0x444D4163, 0x69746E65),
    leaf(0x80000001, 0x00B00F21, 0x40000000, 0x440001F1, 0x25D3FBFF),
    leaf(0x80000002, 0x6469784F, 0x69562065, 0x61757472, 0x7554206C),
    leaf(0x80000003, 0x2D6E6972, 0x656B696C, 0x6F725020, 0x73736563),
    leaf(0x80000004, 0x2020726F, 0x20202020, 0x20202020, 0x00202020),
    leaf(0x80000005, 0xFF60FF40, 0xFF60FF40, 0x300C0140, 0x20080140),
    leaf(0x80000006, 0x40802040, 0x60804040, 0x04008140, 0x00409140),
    leaf(0x80000007, 0x00000000, 0x00000000, 0x00000000, 0x00000100),
    leaf(0x80000008, 0x00003030, 0x20000005, 0x00000000, 0x00000000),
    leaf(0x8000000A, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001A, 0x0000000A, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001B, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001C, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    subleaf(0x8000001D, 0x0, 0x00000121, 0x02C0003F, 0x0000003F, 0x00000000),
    subleaf(0x8000001D, 0x1, 0x00000122, 0x01C0003F, 0x0000003F, 0x00000000),
    subleaf(0x8000001D, 0x2, 0x00000143, 0x03C0003F, 0x000003FF, 0x00000002),
    subleaf(0x8000001D, 0x3, 0x00000163, 0x03C0003F, 0x00001FFF, 0x00000001),
    leaf(0x8000001E, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x8000001F, 0x00000000, 0x00000000, 0x00000000, 0x00000000),
    leaf(0x80000021, 0x411DCC47, 0x00000000, 0x00000000, 0x00000000),
];

struct Profile {
    name: &'static str,
    entries: &'static [Entry],
}

impl Profile {
    fn cpuid(&self) -> CpuidSet {
        let mut set = CpuidSet::new(CpuidVendor::Amd);
        for e in self.entries {
            let [eax, ebx, ecx, edx] = e.regs;
            let ident = match e.subleaf {
                Some(sl) => CpuidIdent::subleaf(e.leaf, sl),
                None => CpuidIdent::leaf(e.leaf),
            };
            set.insert(ident, CpuidValues { eax, ebx, ecx, edx }).unwrap();
        }
        set
    }
}

const MILAN: Profile =
    Profile { name: "milan-rfd314", entries: MILAN_RFD314_LEAVES };
const TURIN_V2: Profile =
    Profile { name: "turin-v2", entries: TURIN_V2_LEAVES };
const TURIN_V3: Profile =
    Profile { name: "turin-v3", entries: TURIN_V3_LEAVES };

fn ident(id: CpuidIdent) -> String {
    match id.subleaf {
        Some(sl) => format!("{:08x}.{sl:02x}", id.leaf),
        None => format!("{:08x}   ", id.leaf),
    }
}

fn render(set: &CpuidSet) -> String {
    let mut out = String::new();
    for (id, v) in set.iter() {
        writeln!(
            out,
            "{}  {:08x} {:08x} {:08x} {:08x}",
            ident(id),
            v.eax,
            v.ebx,
            v.ecx,
            v.edx
        )
        .unwrap();
    }
    out
}

fn write_diff(out: &mut String, before: &CpuidSet, after: &CpuidSet) {
    let (before, after) = (render(before), render(after));
    let diff = similar::TextDiff::from_lines(&before, &after);
    let mut changed = false;
    for change in diff.iter_all_changes() {
        if change.tag() != similar::ChangeTag::Equal {
            changed = true;
            write!(out, "{} {change}", change.tag()).unwrap();
        }
    }
    if !changed {
        writeln!(out, "  (unchanged)").unwrap();
    }
}

fn sample_vcpus(cpus: u16) -> Vec<u16> {
    if cpus <= 8 {
        return (0..cpus).collect();
    }
    let last = cpus - 1;
    [0, 1, 2, 7, 8, 15, 16, 17, 255, 256, 257, last]
        .into_iter()
        .filter(|&id| id <= last)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn write_case(
    out: &mut String,
    profile: &Profile,
    topo_name: &str,
    cpus: u16,
    topo: CpuTopology,
) {
    writeln!(out, "=== {} / {topo_name} / cpus={cpus}", profile.name).unwrap();
    let vm_topo = match VmTopology::new(cpus, topo) {
        Ok(t) => t,
        Err(e) => {
            writeln!(out, "  topology rejected: {e}\n").unwrap();
            return;
        }
    };
    writeln!(
        out,
        "  {:<11}  {:<8} {:<8} {:<8} {:<8}",
        "leaf[.sub]", "eax", "ebx", "ecx", "edx"
    )
    .unwrap();
    let before = profile.cpuid();
    for vcpu in sample_vcpus(cpus) {
        writeln!(out, "vcpu {vcpu}:").unwrap();
        match vm_topo.specialize_cpuid(VcpuId::from(vcpu), before.clone()) {
            Ok(after) => write_diff(out, &before, &after),
            Err(e) => writeln!(out, "  specialization failed: {e}").unwrap(),
        }
    }
    out.push('\n');
}

#[test]
fn cpuid_topology_snapshot() {
    let v9 = CpuTopology::single_socket_zen3_zen5();
    let v9_l3_4 = CpuTopology::single_socket_smt(4);
    let v9_no_smt = CpuTopology { has_smt: false, ..v9 };
    let v9_two_sockets = CpuTopology { sockets: 2, ..v9 };

    let mut out = String::new();

    for profile in [&MILAN, &TURIN_V2] {
        for cpus in [1, 2, 3, 6, 64] {
            let topo = CpuTopology::legacy_single_thread_sockets(cpus);
            write_case(&mut out, profile, "legacy", cpus, topo);
        }
    }

    for (profile, large) in
        [(&MILAN, false), (&TURIN_V2, false), (&TURIN_V3, true)]
    {
        let large_cpus: &[u16] =
            if large { &[64, 128, 256, 384, 512] } else { &[] };
        for &cpus in [2, 6, 24, 32].iter().chain(large_cpus) {
            write_case(&mut out, profile, "single_socket_zen3_zen5", cpus, v9);
        }
        write_case(&mut out, profile, "single_socket_smt(4)", 8, v9_l3_4);
        let name = "zen3_zen5, has_smt=false";
        write_case(&mut out, profile, name, 4, v9_no_smt);
        if large {
            write_case(&mut out, profile, name, 300, v9_no_smt);
        }
        for cpus in [12, 16] {
            write_case(
                &mut out,
                profile,
                "zen3_zen5, sockets=2",
                cpus,
                v9_two_sockets,
            );
        }
    }

    expectorate::assert_contents(
        "tests/output/cpuid-topology-snapshot.txt",
        &out,
    );
}
