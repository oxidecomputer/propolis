// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tests that run guest code on KVM.
//!
//! Each test needs to open `/dev/kvm` and is ignored by default. Run them
//! with `cargo test -p kvm_api -- --include-ignored`.

#![cfg(target_os = "linux")]

use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::Duration;

use kvm_api::{ExitKind, Resume, Vcpu, Vm};

const LOAD_ADDR: u64 = 0x1000;

/// A VM with one vCPU in real mode, about to execute the given code.
fn boot(code: &[u8]) -> (Vm, Arc<Vcpu>) {
    let vm = Vm::new().expect("KVM is available");
    vm.map_region(0, 0x10000, false).unwrap();
    vm.mem().write_all_at(code, LOAD_ADDR).unwrap();

    let vcpu = vm.vcpu(0).unwrap();
    {
        let fd = vcpu.hold();
        let supported = kvm_api::supported_cpuid().unwrap();
        let cpuid = kvm_api::bindings::CpuId::from_entries(&supported).unwrap();
        fd.set_cpuid2(&cpuid).unwrap();
        let mut sregs = fd.get_sregs().unwrap();
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        fd.set_sregs(&sregs).unwrap();
        let mut regs = fd.get_regs().unwrap();
        regs.rip = LOAD_ADDR;
        regs.rflags = 2;
        fd.set_regs(&regs).unwrap();
    }
    (vm, vcpu)
}

#[test]
#[ignore = "needs /dev/kvm"]
fn port_io() {
    // in al, 0xe0; inc al; out 0xe1, al; mov [0x8000], al; mov al, [0x9000];
    // out 0xe2, al; jmp $
    // The ports are ones the in-kernel devices do not claim.
    let code = [
        0xe4, 0xe0, 0xfe, 0xc0, 0xe6, 0xe1, 0xa2, 0x00, 0x80, 0xa0, 0x00, 0x90,
        0xe6, 0xe2, 0xeb, 0xfe,
    ];
    let (vm, vcpu) = boot(&code);

    let exit = vcpu.run(Resume::Continue, false).unwrap();
    assert_eq!(exit.kind, ExitKind::IoIn { port: 0xe0, bytes: 1 });

    let exit = vcpu.run(Resume::IoIn(0x41), false).unwrap();
    assert_eq!(
        exit.kind,
        ExitKind::IoOut { port: 0xe1, bytes: 1, value: 0x42 }
    );

    // The guest's store is visible in the memory file at the offset equal to
    // the guest-physical address.
    vm.mem().write_all_at(&[0x7f], 0x9000).unwrap();
    let exit = vcpu.run(Resume::Continue, false).unwrap();
    assert_eq!(
        exit.kind,
        ExitKind::IoOut { port: 0xe2, bytes: 1, value: 0x7f }
    );
    let mut stored = [0u8];
    vm.mem().read_exact_at(&mut stored, 0x8000).unwrap();
    assert_eq!(stored, [0x42]);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn mmio() {
    // mov al, [0xf000]; mov [0xf001], al; jmp $
    // The region below covers only the first 0x10000 bytes minus this page.
    let code = [0xa0, 0x00, 0xf0, 0xa2, 0x01, 0xf0, 0xeb, 0xfe];
    let vm = Vm::new().expect("KVM is available");
    vm.map_region(0, 0xf000, false).unwrap();
    vm.mem().write_all_at(&code, LOAD_ADDR).unwrap();
    let vcpu = vm.vcpu(0).unwrap();
    {
        let fd = vcpu.hold();
        let mut sregs = fd.get_sregs().unwrap();
        sregs.cs.base = 0;
        sregs.cs.selector = 0;
        fd.set_sregs(&sregs).unwrap();
        let mut regs = fd.get_regs().unwrap();
        regs.rip = LOAD_ADDR;
        regs.rflags = 2;
        fd.set_regs(&regs).unwrap();
    }

    let exit = vcpu.run(Resume::Continue, false).unwrap();
    assert_eq!(exit.kind, ExitKind::MmioRead { addr: 0xf000, bytes: 1 });
    let exit = vcpu.run(Resume::MmioRead(0x5a), false).unwrap();
    assert_eq!(
        exit.kind,
        ExitKind::MmioWrite { addr: 0xf001, bytes: 1, value: 0x5a }
    );
}

#[test]
#[ignore = "needs /dev/kvm"]
fn vcpu_keeps_guest_memory_after_the_vm_is_dropped() {
    // mov al, 0x42; mov [0x8000], al; mov al, [0x8000]; out 0xe1, al; jmp $
    let code = [
        0xb0, 0x42, 0xa2, 0x00, 0x80, 0xa0, 0x00, 0x80, 0xe6, 0xe1, 0xeb, 0xfe,
    ];
    let (vm, vcpu) = boot(&code);
    drop(vm);

    // The guest's code, its store and its load are all in guest memory.
    let exit = vcpu.run(Resume::Continue, false).unwrap();
    assert_eq!(
        exit.kind,
        ExitKind::IoOut { port: 0xe1, bytes: 1, value: 0x42 }
    );
}

#[test]
#[ignore = "needs /dev/kvm"]
fn guest_memory_file_cannot_shrink() {
    let vm = Vm::new().expect("KVM is available");
    vm.map_region(0, 0x10000, false).unwrap();
    let err = vm.mem().set_len(0x1000).unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EPERM));
}

#[test]
#[ignore = "needs /dev/kvm"]
fn kick_interrupts_a_spinning_guest() {
    // jmp $
    let (_vm, vcpu) = boot(&[0xeb, 0xfe]);

    let kicker = vcpu.clone();
    let thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        kicker.kick();
    });
    let exit = vcpu.run(Resume::Continue, false).unwrap();
    assert_eq!(exit.kind, ExitKind::Interrupted);
    assert_eq!(exit.rip, LOAD_ADDR);
    thread.join().unwrap();
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_read_must_be_answered_with_its_value() {
    // in al, 0xe0; out 0xe1, al; jmp $
    let (_vm, vcpu) = boot(&[0xe4, 0xe0, 0xe6, 0xe1, 0xeb, 0xfe]);
    let exit = vcpu.run(Resume::Continue, false).unwrap();
    assert_eq!(exit.kind, ExitKind::IoIn { port: 0xe0, bytes: 1 });

    let err = vcpu.run(Resume::Continue, false).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

    // The call with the wrong resume changed nothing, and the read still
    // accepts its value.
    let exit = vcpu.run(Resume::IoIn(0x5a), false).unwrap();
    assert_eq!(
        exit.kind,
        ExitKind::IoOut { port: 0xe1, bytes: 1, value: 0x5a }
    );
}

#[test]
#[ignore = "needs /dev/kvm"]
fn a_waiting_thread_gets_a_vcpu_which_is_run_in_a_loop() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // jmp $
    let (_vm, vcpu) = boot(&[0xeb, 0xfe]);
    let stop = Arc::new(AtomicBool::new(false));

    // This is the loop that a caller's vCPU thread runs: it calls run again
    // immediately after every interruption.
    let runner = {
        let (vcpu, stop) = (vcpu.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let exit = vcpu.run(Resume::Continue, false).unwrap();
                assert_eq!(exit.kind, ExitKind::Interrupted);
            }
        })
    };

    for _ in 0..200 {
        assert_eq!(vcpu.hold().get_regs().unwrap().rip, LOAD_ADDR);
    }
    stop.store(true, Ordering::Relaxed);
    vcpu.kick();
    runner.join().unwrap();
}

#[test]
#[ignore = "needs /dev/kvm"]
fn reset_restores_registers() {
    let (_vm, vcpu) = boot(&[0xeb, 0xfe]);
    let created_rip = 0xfff0;
    assert_eq!(vcpu.hold().get_regs().unwrap().rip, LOAD_ADDR);
    vcpu.reset().unwrap();
    assert_eq!(vcpu.hold().get_regs().unwrap().rip, created_rip);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn restart_tsc_restarts_every_vcpu_together() {
    const MSR_TSC: u32 = 0x10;
    fn tsc(vcpu: &Vcpu) -> u64 {
        let entry = kvm_api::bindings::kvm_msr_entry {
            index: MSR_TSC,
            ..Default::default()
        };
        let mut msrs = kvm_api::bindings::Msrs::from_entries(&[entry]).unwrap();
        assert_eq!(vcpu.hold().get_msrs(&mut msrs).unwrap(), 1);
        msrs.as_slice()[0].data
    }

    let (vm, first) = boot(&[0xeb, 0xfe]);
    let second = vm.vcpu(1).unwrap();
    let ticks_per_sec = u64::from(first.hold().get_tsc_khz().unwrap()) * 1000;

    // Wait out the window in which KVM would match the restart to the value
    // it wrote when it created the vCPUs.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(tsc(&first) > ticks_per_sec);
    assert!(tsc(&second) > ticks_per_sec);

    vm.restart_tsc().unwrap();
    let (first, second) = (tsc(&first), tsc(&second));
    // Both counters ran for more than a second before the restart. The
    // bounds leave room for a busy host to delay the reads.
    assert!(first < ticks_per_sec / 2, "first vCPU TSC is {first}");
    assert!(
        second.abs_diff(first) < ticks_per_sec / 20,
        "TSCs differ: {first} and {second}"
    );
}

#[test]
#[ignore = "needs /dev/kvm"]
fn immediate_run_does_not_execute() {
    let (_vm, vcpu) = boot(&[0xeb, 0xfe]);
    let exit = vcpu.run(Resume::Continue, true).unwrap();
    assert_eq!(exit.kind, ExitKind::Interrupted);
}

#[test]
#[ignore = "needs /dev/kvm"]
fn reset_restores_msrs() {
    use kvm_api::bindings::{kvm_msr_entry, Msrs};

    const MSR_LSTAR: u32 = 0xc000_0082;
    const MSR_KVM_SYSTEM_TIME_NEW: u32 = 0x4b56_4d01;
    const MSR_MTRR_DEF_TYPE: u32 = 0x2ff;
    let indices = [MSR_LSTAR, MSR_KVM_SYSTEM_TIME_NEW, MSR_MTRR_DEF_TYPE];
    let read = |vcpu: &Vcpu| {
        let entries =
            indices.map(|index| kvm_msr_entry { index, ..Default::default() });
        let mut msrs = Msrs::from_entries(&entries).unwrap();
        assert_eq!(vcpu.hold().get_msrs(&mut msrs).unwrap(), indices.len());
        [0, 1, 2].map(|i| msrs.as_slice()[i].data)
    };

    let (_vm, vcpu) = boot(&[0xeb, 0xfe]);
    let created = read(&vcpu);

    // The system time MSR holds a guest-physical address and an enable bit.
    let dirty = [0xffff_8000_0000_1000, 0x8000 | 1, 0xc06];
    let entries = [0, 1, 2].map(|i| kvm_msr_entry {
        index: indices[i],
        data: dirty[i],
        ..Default::default()
    });
    let msrs = Msrs::from_entries(&entries).unwrap();
    assert_eq!(vcpu.hold().set_msrs(&msrs).unwrap(), indices.len());
    assert_eq!(read(&vcpu), dirty);

    vcpu.reset().unwrap();
    assert_eq!(read(&vcpu), created);
}
