// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Representation of a VM's hardware and kernel structures.

pub mod hdl;
#[cfg(target_os = "linux")]
mod kvm;
pub mod machine;
pub mod mem;
pub mod time;

pub use hdl::*;
pub use machine::*;
pub use mem::*;

/// Check that available vmm API matches expectations of propolis crate
#[cfg(not(target_os = "linux"))]
pub(crate) fn check_api_version() -> Result<(), crate::api_version::Error> {
    let ctl = bhyve_api::VmmCtlFd::open()?;
    let vers = ctl.api_version()?;

    // propolis only requires the bits provided by V8, currently
    let want = bhyve_api::ApiVersion::V8 as u32;

    if vers < want {
        return Err(crate::api_version::Error::TooLow { have: vers, want });
    }

    Ok(())
}

/// Check that KVM is present and speaks the stable API
#[cfg(target_os = "linux")]
pub(crate) fn check_api_version() -> Result<(), crate::api_version::Error> {
    let have = kvm_api::api_version()?;
    let want = kvm_api::API_VERSION;
    if have < want {
        return Err(crate::api_version::Error::TooLow { have, want });
    }
    Ok(())
}
