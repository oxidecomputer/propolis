// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Handles to a KVM virtual machine and its vCPUs.
//!
//! This crate does for KVM what `bhyve_api` does for bhyve. It is the part
//! of Propolis that calls the hypervisor's kernel interface, and it knows
//! nothing about the devices or the machine that Propolis builds on top. It
//! uses the rust-vmm `kvm-ioctls` and `kvm-bindings` crates for the ioctls
//! themselves. What it adds is the locking and signalling needed to use one
//! KVM vCPU from several threads.
//!
//! - A [`Vm`] owns the interrupt controllers and the timer that KVM
//!   emulates, and the file that holds guest memory.
//! - A [`Vcpu`] runs guest code on the thread that calls [`Vcpu::run`].
//!   `run` returns an [`Exit`] each time the guest stops. Another thread
//!   can interrupt `run` with [`Vcpu::kick`], or stop the vCPU and access
//!   its registers with [`Vcpu::hold`].
//!
//! KVM leaves some devices to userspace, and this crate does not provide
//! them. Only x86-64 Linux is supported.
//!
//! # Errors
//!
//! Functions return [`std::io::Error`], as `bhyve_api` does. When a KVM
//! ioctl fails, the error's kind is derived from the errno, and the error's
//! source is a [`RequestError`] that names the ioctl.
//!
//! # Signals
//!
//! [`Vcpu::kick`] interrupts a vCPU thread by sending it `SIGRTMIN + 5`.
//! When the first vCPU is created, the crate installs a handler for that
//! signal that does nothing. Signal handlers are process-wide. A process
//! that uses this crate must not use `SIGRTMIN + 5` for anything else.

#![cfg(target_os = "linux")]

mod vcpu;
mod vm;

pub use kvm_bindings as bindings;
pub use vcpu::{Exit, ExitKind, Resume, Vcpu, VcpuGuard};
pub use vm::{Region, Vm, IOAPIC_PINS};

/// A request to KVM that failed.
///
/// The [`std::io::Error`] that reports the failure has this as its source.
#[derive(Debug)]
pub struct RequestError {
    /// The name of the `kvm-ioctls` method that made the request.
    pub op: &'static str,
    /// The error number that KVM returned.
    pub errno: i32,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let os = std::io::Error::from_raw_os_error(self.errno);
        write!(f, "KVM {}: {os}", self.op)
    }
}

impl std::error::Error for RequestError {}

/// Returns a closure for `map_err` that converts the error of a `kvm-ioctls`
/// method into an IO error. `op` is the name of the method.
///
/// The IO error's kind is derived from the errno, and its source is a
/// [`RequestError`].
pub fn request_error(
    op: &'static str,
) -> impl Fn(kvm_ioctls::Error) -> std::io::Error {
    move |e| {
        let errno = e.errno();
        let kind = std::io::Error::from_raw_os_error(errno).kind();
        std::io::Error::new(kind, RequestError { op, errno })
    }
}

/// The only version of the KVM API. It has not changed since Linux 2.6.22.
pub const API_VERSION: u32 = 12;

/// Returns the API version that the KVM device reports.
pub fn api_version() -> std::io::Result<u32> {
    let kvm = kvm_ioctls::Kvm::new().map_err(request_error("open /dev/kvm"))?;
    Ok(kvm.get_api_version() as u32)
}

/// Returns the CPUID leaves that KVM can present to a guest on this host.
pub fn supported_cpuid() -> std::io::Result<Vec<bindings::kvm_cpuid_entry2>> {
    let kvm = kvm_ioctls::Kvm::new().map_err(request_error("open /dev/kvm"))?;
    let cpuid = kvm
        .get_supported_cpuid(bindings::KVM_MAX_CPUID_ENTRIES)
        .map_err(request_error("get_supported_cpuid"))?;
    Ok(cpuid.as_slice().to_vec())
}
