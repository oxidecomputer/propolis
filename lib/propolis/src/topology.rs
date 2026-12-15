// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The layout of a VM's APIC IDs: which IDs its vCPUs have, and how a guest
//! should split those IDs into SMT thread, L3 cache domain, and package.

use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU16;

use crate::common::VcpuId;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LayoutError {
    #[error("APIC ID layout must contain at least one ID")]
    Empty,
    #[error("APIC ID layout must contain the BSP (vCPU 0)")]
    MissingBsp,
    #[error("APIC ID {0} appears more than once")]
    Duplicate(VcpuId),
}

/// The APIC IDs of a VM's vCPUs and how guests should decompose them.
///
/// bhyve uses a vCPU's ID as its APIC ID, and guests derive CPU topology from
/// bit fields of those IDs: the low `smt_shift` bits select a thread within a
/// core, the low `l3_shift` bits a vCPU within an L3 cache domain, and the low
/// `package_shift` bits a vCPU within a package. Each shift is cumulative from
/// bit 0 (`smt_shift <= l3_shift <= package_shift`), same as SHIFT_COUNT in
/// CPUID leaf 0Bh.
///
/// The IDs may be sparse: a layout can leave holes, for example to give
/// each L3 domain the same (power-of-two aligned) range of IDs while
/// populating only some of them, as hardware does. The counts reported to
/// guests account for this (see [`Self::threads_per_l3`] and
/// [`Self::threads_per_package`]).
#[derive(Clone, PartialEq, Eq)]
pub struct ApicIdLayout {
    ids: BTreeSet<VcpuId>,
    smt_shift: u32,
    l3_shift: u32,
    package_shift: u32,
    threads_per_l3: u32,
}

fn bits_for(n: u32) -> u32 {
    u32::BITS - n.leading_zeros()
}

fn low_bits(id: VcpuId, shift: u32) -> u32 {
    id.apic_id() & ((1 << shift) - 1)
}

impl ApicIdLayout {
    /// A single-package layout of the given APIC IDs.
    ///
    /// * `smt`: whether pairs of IDs differing only in bit 0 are SMT siblings
    ///   in one core. A core may have only one of its threads populated.
    /// * `max_vcpus_sharing_l3`: the most vCPUs that share an L3 cache. The
    ///   L3 domain is the smallest power-of-two range of IDs that holds this
    ///   many, capped at the package. Passing `None` instead, shares one L3
    ///   across the whole package.
    ///
    /// The package covers the whole span of IDs, i.e. its shift is the minimum
    /// needed to address the largest ID.
    pub fn from_ids(
        ids: impl IntoIterator<Item = impl Into<VcpuId>>,
        smt: bool,
        max_vcpus_sharing_l3: Option<NonZeroU16>,
    ) -> Result<Self, LayoutError> {
        let mut set = BTreeSet::new();
        for id in ids {
            let id = id.into();
            if !set.insert(id) {
                return Err(LayoutError::Duplicate(id));
            }
        }
        let ids = set;
        let max_id = *ids.last().ok_or(LayoutError::Empty)?;
        if !ids.contains(&VcpuId::BSP) {
            return Err(LayoutError::MissingBsp);
        }

        let smt_shift = u32::from(smt);
        let package_shift = bits_for(max_id.apic_id()).max(smt_shift);
        let l3_shift = match max_vcpus_sharing_l3 {
            Some(max) => bits_for(u32::from(max.get()) - 1)
                .clamp(smt_shift, package_shift),
            None => package_shift,
        };

        // Guests map a given ID to its L3 domain by shifting off `⌈log2(N)⌉`
        // bits, where N is the reported count of vCPUs sharing an L3 cache.
        // With sparse IDs, each L3 domain may not be populated densely from
        // its start, so reporting the actual population as the count could
        // underestimate the required shift. Instead, we report one more than
        // the highest ID to cover the entire domain.
        let threads_per_l3 = ids
            .iter()
            .map(|&id| low_bits(id, l3_shift) + 1)
            .max()
            .expect("layout is not empty");

        Ok(Self { ids, smt_shift, l3_shift, package_shift, threads_per_l3 })
    }

    /// A single-package layout of APIC IDs `0..count`. See [`Self::from_ids`].
    pub fn contiguous(
        count: NonZeroU16,
        smt: bool,
        max_vcpus_sharing_l3: Option<NonZeroU16>,
    ) -> Self {
        Self::from_ids(0..count.get(), smt, max_vcpus_sharing_l3)
            .expect("contiguous IDs from 0 are a valid layout")
    }

    /// APIC ID layout for a single vCPU without SMT.
    pub fn single_vcpu() -> Self {
        Self::contiguous(NonZeroU16::MIN, false, None)
    }

    /// The IDs (and so APIC IDs) of the VM's vCPUs, in ascending order.
    pub fn vcpu_ids(&self) -> impl ExactSizeIterator<Item = VcpuId> + '_ {
        self.ids.iter().copied()
    }

    /// The number of vCPUs (populated APIC IDs).
    pub fn num_vcpus(&self) -> usize {
        self.ids.len()
    }

    /// Whether `id` is one of the layout's APIC IDs.
    pub fn contains(&self, id: VcpuId) -> bool {
        self.ids.contains(&id)
    }

    /// Bits of an APIC ID that select a thread within its core.
    pub fn smt_shift(&self) -> u32 {
        self.smt_shift
    }

    /// Bits of an APIC ID that select a vCPU within its L3 cache domain.
    pub fn l3_shift(&self) -> u32 {
        self.l3_shift
    }

    /// Bits of an APIC ID that select a vCPU within its package.
    pub fn package_shift(&self) -> u32 {
        self.package_shift
    }

    /// Threads per core: 2 with SMT, otherwise 1.
    pub fn threads_per_core(&self) -> u32 {
        1 << self.smt_shift
    }

    /// Addressable APIC IDs in an L3 cache domain: `2^l3_shift`.
    pub fn ids_per_l3(&self) -> u32 {
        1 << self.l3_shift
    }

    /// Addressable APIC IDs in a package: `2^package_shift`.
    pub fn ids_per_package(&self) -> u32 {
        1 << self.package_shift
    }

    /// Addressable core IDs in a package: `2^(package_shift - smt_shift)`.
    pub fn core_ids_per_package(&self) -> u32 {
        1 << (self.package_shift - self.smt_shift)
    }

    /// The number of vCPUs to report as sharing an L3 cache.
    pub fn threads_per_l3(&self) -> u32 {
        self.threads_per_l3
    }

    /// The number of vCPUs in a package.
    pub fn threads_per_package(&self) -> u32 {
        // XXX: layouts are currently always a single package
        u32::try_from(self.ids.len()).expect("vCPU count fits in u32")
    }
}

impl fmt::Debug for ApicIdLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct ApicIds<'a>(&'a BTreeSet<VcpuId>);
        impl fmt::Debug for ApicIds<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                use itertools::Itertools;
                let runs = self
                    .0
                    .iter()
                    .copied()
                    .enumerate()
                    .chunk_by(|&(i, id)| id.apic_id() as usize - i);
                for (i, (_, mut run)) in runs.into_iter().enumerate() {
                    let sep = if i == 0 { "" } else { "," };
                    let (_, start) = run.next().unwrap();
                    match run.last() {
                        None => write!(f, "{sep}{start}")?,
                        Some((_, end)) => write!(f, "{sep}{start}-{end}")?,
                    }
                }
                Ok(())
            }
        }

        f.debug_struct("ApicIdLayout")
            .field("ids", &ApicIds(&self.ids))
            .field("smt_shift", &self.smt_shift)
            .field("l3_shift", &self.l3_shift)
            .field("package_shift", &self.package_shift)
            .finish()
    }
}
