// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Conversions between [`propolis_api_types_versions::v9`] instance specs and
//! the internal [`super::Spec`] representation.

use std::collections::BTreeMap;

use propolis_api_types::instance_spec::SpecKey;
use propolis_api_types_versions::{v10, v6, v7, v9};

use super::{
    builder::SpecBuilder, ApiSpecError, LegacyApiSpecError, Spec, VmTopology,
};
use crate::migrate::MigrateError;
use crate::spec::{api_spec_latest, api_spec_v6};

impl TryFrom<Spec> for v9::instance_spec::InstanceSpec {
    type Error = LegacyApiSpecError;

    fn try_from(mut spec: Spec) -> Result<Self, Self::Error> {
        let (v6_spec, cpus, topo) = {
            // v9 adds a CpuTopology field to the instance's Board and expands
            // the max number of vCPUs. Remove the topology, use a smaller vCPU
            // count, convert the rest, then add them back.
            //
            // Picking "2" is rather rather vile. If we do *not* swap the CPU
            // count here, it could be a newly-permitted-in-v9 high vCPU count,
            // which would fail converting down at v1 as Spec is not
            // v1-expressible. We would have to convert the Spec's components to
            // v6 here, instead, but *that* conversion happens across v1, v2,
            // v3, and v6, and the integration of that conversion would have to
            // match here and across those versions.
            //
            // It doesn't seem like `From<Spec> for v*::InstanceSpec` can
            // robustly build on the previous conversions like this, after all..
            const V1_PLACEHOLDER_CPUS: u16 = 2;
            let placeholder_topo = VmTopology::new(
                V1_PLACEHOLDER_CPUS,
                v9::instance_spec::CpuTopology::legacy_single_thread_sockets(
                    V1_PLACEHOLDER_CPUS,
                ),
            )
            .expect("the legacy topology is valid for 2 vCPUs");
            let cpus =
                std::mem::replace(&mut spec.board.cpus, V1_PLACEHOLDER_CPUS);
            let topo =
                std::mem::replace(&mut spec.board.topology, placeholder_topo);
            let v6_spec: v6::instance_spec::InstanceSpec = spec.try_into()?;
            (v6_spec, cpus, topo)
        };

        let mut spec: v9::instance_spec::InstanceSpec = v6_spec.into();
        spec.board.cpus = cpus;
        spec.board.cpu_topology = topo.as_spec();

        Ok(spec)
    }
}

/// Parses a v9 instance spec into a [`SpecBuilder`], validating component
/// names, PCI paths, and backend references along the way. Callers can add
/// additional (non-v9) components to the builder before calling `finish()`.
pub(crate) fn v9_to_spec_builder(
    value: v9::instance_spec::InstanceSpec,
) -> Result<SpecBuilder, ApiSpecError> {
    // Converting v9 to v10 is lossless, so just do that and piggyback on the
    // latest `InstanceSpec->SpecBuilder`.
    let v10_spec: v10::instance_spec::InstanceSpec = value.into();
    api_spec_latest::latest_to_spec_builder(v10_spec)
}

pub(crate) fn amend(
    spec: &mut v9::instance_spec::InstanceSpec,
    replacements: &BTreeMap<SpecKey, v7::instance::ReplacementComponent>,
) -> Result<(), MigrateError> {
    for (id, replacement) in replacements {
        let Some(to_amend) = spec.components.get_mut(id) else {
            return Err(MigrateError::InstanceSpecsIncompatible(format!(
                "replacement component {id} not in source spec",
            )));
        };

        // v9 only changes `Board`, so the components which need amending are still the old v6
        // forms. That means we can just reuse the corresponding v6 `amend_component()`..
        api_spec_v6::amend_component(id, to_amend, replacement)?;
    }

    Ok(())
}

#[cfg(test)]
mod test {
    use propolis_api_types_versions::latest::components::board::{
        Board, Chipset, CpuTopology, Cpuid, GuestHypervisorInterface, I440Fx,
    };
    use propolis_api_types_versions::latest::{
        self,
        instance_spec::{CpuidVendor, SmbiosType1Input},
    };
    use propolis_api_types_versions::{v6, v9};

    #[test]
    fn single_socket_cpu_topology() {
        let api_spec = latest::instance_spec::InstanceSpec {
            board: Board {
                cpus: 4,
                memory_mb: 512,
                chipset: Chipset::I440Fx(I440Fx { enable_pcie: false }),
                guest_hv_interface: GuestHypervisorInterface::default(),
                // Providing *any* CPUID settings keeps Propolis from querying
                // bhyve for defaults to use instead, which requires .. byhve
                // *and* VMM access. Provide a (useless) empty CPUID set so this
                // test can run on non-illumos test systems.
                cpuid: Some(Cpuid {
                    entries: vec![],
                    vendor: CpuidVendor::Amd,
                }),
                cpu_topology: CpuTopology::single_socket_zen3_zen5(),
            },
            components: Default::default(),
            smbios: Some(SmbiosType1Input {
                manufacturer: "a4x2".to_string(),
                product_name: "913-0000019".to_string(),
                serial_number: "2FAKE000".to_string(),
                version: 2,
            }),
        };

        let test_topo = api_spec.board.cpu_topology;

        let spec =
            crate::spec::api_spec_latest::latest_to_spec_builder(api_spec)
                .unwrap()
                .finish();

        let v9_spec =
            v9::instance_spec::InstanceSpec::try_from(spec.clone()).unwrap();
        assert_eq!(v9_spec.board.cpu_topology, test_topo);

        let v6_res = v6::instance_spec::InstanceSpec::try_from(spec.clone());
        assert!(v6_res.is_err());
    }

    #[test]
    fn single_thread_sockets_cpu_topology() {
        let api_spec = latest::instance_spec::InstanceSpec {
            board: Board {
                cpus: 4,
                memory_mb: 512,
                chipset: Chipset::I440Fx(I440Fx { enable_pcie: false }),
                guest_hv_interface: GuestHypervisorInterface::default(),
                // Providing *any* CPUID settings keeps Propolis from querying
                // bhyve for defaults to use instead, which requires .. byhve
                // *and* VMM access. Provide a (useless) empty CPUID set so this
                // test can run on non-illumos test systems.
                cpuid: Some(Cpuid {
                    entries: vec![],
                    vendor: CpuidVendor::Amd,
                }),
                cpu_topology: CpuTopology::legacy_single_thread_sockets(4),
            },
            components: Default::default(),
            smbios: Some(SmbiosType1Input {
                manufacturer: "a4x2".to_string(),
                product_name: "913-0000019".to_string(),
                serial_number: "2FAKE000".to_string(),
                version: 2,
            }),
        };

        let test_topo = api_spec.board.cpu_topology;

        let spec =
            crate::spec::api_spec_latest::latest_to_spec_builder(api_spec)
                .unwrap()
                .finish();

        let v9_spec =
            v9::instance_spec::InstanceSpec::try_from(spec.clone()).unwrap();
        assert_eq!(v9_spec.board.cpu_topology, test_topo);

        let v6_spec = v6::instance_spec::InstanceSpec::try_from(spec.clone())
            .expect("can convert legacy topo to v6 InstanceSpec");
        let v6_cpus: u16 = v6_spec.board.cpus.into();
        assert_eq!(v6_cpus, v9_spec.board.cpus);
    }

    #[test]
    fn many_cpus() {
        let api_spec = latest::instance_spec::InstanceSpec {
            board: Board {
                cpus: 512,
                memory_mb: 512,
                chipset: Chipset::I440Fx(I440Fx { enable_pcie: false }),
                guest_hv_interface: GuestHypervisorInterface::default(),
                // Providing *any* CPUID settings keeps Propolis from querying
                // bhyve for defaults to use instead, which requires .. byhve
                // *and* VMM access. Provide a (useless) empty CPUID set so this
                // test can run on non-illumos test systems.
                cpuid: Some(Cpuid {
                    entries: vec![],
                    vendor: CpuidVendor::Amd,
                }),
                cpu_topology: CpuTopology::single_socket_zen3_zen5(),
            },
            components: Default::default(),
            smbios: Some(SmbiosType1Input {
                manufacturer: "a4x2".to_string(),
                product_name: "913-0000019".to_string(),
                serial_number: "2FAKE000".to_string(),
                version: 2,
            }),
        };

        let test_topo = api_spec.board.cpu_topology;

        let spec =
            crate::spec::api_spec_latest::latest_to_spec_builder(api_spec)
                .unwrap()
                .finish();

        let v9_spec =
            v9::instance_spec::InstanceSpec::try_from(spec.clone()).unwrap();
        assert_eq!(v9_spec.board.cpu_topology, test_topo);

        let v6_res = v6::instance_spec::InstanceSpec::try_from(spec.clone());
        assert!(v6_res.is_err());
    }
}
