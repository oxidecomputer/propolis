// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The layout of a VM's APIC IDs: which IDs its vCPUs have, and how a guest
//! should split those IDs into SMT thread, L3 cache domain, and package.

use std::collections::BTreeSet;
use std::fmt;
use std::num::NonZeroU16;

use crate::common::VcpuId;

use itertools::Itertools;

/// Whether a layout's cores have SMT sibling threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Smt {
    /// Every vCPU is a core of its own.
    Disabled,
    /// APIC IDs that differ only in bit 0 are the two threads of one core.
    /// A core may have one or both of its threads populated.
    Enabled,
}

impl Smt {
    /// Bits of an APIC ID that select a thread within its core.
    fn shift(self) -> u32 {
        match self {
            Smt::Disabled => 0,
            Smt::Enabled => 1,
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LayoutError {
    #[error("APIC ID layout must contain at least one ID")]
    Empty,
    #[error("APIC ID layout must contain the BSP (vCPU 0)")]
    MissingBsp,
    #[error("APIC ID {0} appears more than once")]
    Duplicate(VcpuId),
    #[error("APIC IDs cannot be split into {0} packages")]
    PackageCount(NonZeroU16),
}

/// The APIC IDs of a VM's vCPUs and how guests should decompose them.
///
/// bhyve uses a vCPU's ID as its APIC ID, and guests derive CPU topology from
/// bit fields of those IDs: the low `smt_shift` bits select a thread within a
/// core, the low `l3_shift` bits a vCPU within an L3 cache domain, and the low
/// `package_shift` bits a vCPU within a package. Each shift is cumulative from
/// bit 0 (`smt_shift <= l3_shift <= package_shift`), same as SHIFT_COUNT in
/// CPUID leaf 0Bh. The bits above `package_shift` number the package.
///
/// The IDs may be sparse: a layout can leave holes, for example to give
/// each L3 domain or package the same (power-of-two aligned) range of IDs
/// while populating only some of them, as hardware does. The counts reported
/// to guests account for this (see [`Self::threads_per_l3`] and
/// [`Self::threads_per_package`]).
///
/// Cache sharing is configured separately from the IDs, with
/// [`Self::with_max_vcpus_sharing_l3`] and [`Self::with_vcpus_sharing_l1l2`].
/// By default one L3 spans the package and L1/L2 are shared by the threads of
/// a core.
#[derive(Clone, PartialEq, Eq)]
pub struct ApicIdLayout {
    ids: BTreeSet<VcpuId>,
    smt: Smt,
    l3_shift: u32,
    package_shift: u32,
    threads_per_l3: u32,
    threads_per_package: u32,
    threads_per_l1l2: u32,
}

/// One package of an [`ApicIdLayout`]. See [`ApicIdLayout::packages`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Package {
    /// The package (socket) number: an APIC ID's bits above the package shift.
    pub index: u32,
    /// The number of cores with at least one vCPU populated.
    pub num_cores: u16,
    /// The number of vCPUs populated.
    pub num_vcpus: u16,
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
    /// * `ids`: the APIC IDs for whose layout to return.
    /// * `smt`: whether pairs of IDs differing only in bit 0 are SMT siblings
    ///   in one core. A core may have only one of its threads populated.
    ///
    /// The package covers the whole span of IDs, i.e. its shift is the minimum
    /// needed to address the largest ID. Use [`Self::from_ids_multi`] to
    /// create a multi-package layout.
    pub fn from_ids(
        ids: impl IntoIterator<Item = impl Into<VcpuId>>,
        smt: Smt,
    ) -> Result<Self, LayoutError> {
        Self::from_ids_multi(ids, smt, NonZeroU16::MIN)
    }

    /// Create a layout from the given APIC IDs.
    ///
    /// * `ids`: the APIC IDs for whose layout to return.
    /// * `smt`: whether pairs of IDs differing only in bit 0 are SMT siblings
    ///   in one core. A core may have only one of its threads populated.
    /// * `packages`: how many packages to split the IDs into. A package is a
    ///   power-of-two range of IDs no smaller than a core and the smallest one
    ///   that groups the IDs into exactly `packages` packages is used. One
    ///   package always spans all the IDs. Contiguous IDs can only form
    ///   power-of-two packages (and so split unevenly otherwise, which
    ///   [`Self::packages`] shows), while gaps allow other sizes.
    pub fn from_ids_multi(
        ids: impl IntoIterator<Item = impl Into<VcpuId>>,
        smt: Smt,
        packages: NonZeroU16,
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

        let smt_shift = smt.shift();
        // One package spanning all the IDs is the widest useful shift. The
        // number of packages only falls as the shift grows, so the first
        // shift to hit the requested count is the smallest.
        let widest = bits_for(max_id.apic_id()).max(smt_shift);
        let package_shift = (smt_shift..=widest)
            .find(|&shift| {
                let count = ids.iter().map(|id| id.apic_id() >> shift).dedup();
                count.count() == usize::from(packages.get())
            })
            .ok_or(LayoutError::PackageCount(packages))?;

        Ok(Self {
            ids,
            smt,
            l3_shift: package_shift,
            package_shift,
            threads_per_l3: 0,
            threads_per_package: 0,
            threads_per_l1l2: 1 << smt_shift,
        }
        .with_package_shift(package_shift))
    }

    /// Caps the number of vCPUs sharing an L3 cache. The L3 domain is the
    /// smallest power-of-two range of IDs that holds `max` vCPUs, capped at
    /// the package and no smaller than a core.
    pub fn with_max_vcpus_sharing_l3(self, max: NonZeroU16) -> Self {
        let l3_shift = bits_for(u32::from(max.get()) - 1)
            .clamp(self.smt_shift(), self.package_shift);
        self.with_l3_shift(l3_shift)
    }

    /// Reports L1 and L2 caches as shared by `vcpus` threads, rather than by
    /// the threads of a core.
    ///
    /// This exists for propolis-server's legacy topology, which has always
    /// specialized 8000_001D's L1/L2 NumSharingCache as 2 for single-thread
    /// vCPUs. Guests don't act on it (that topology also clears leaf B and
    /// TOPOEXT), but instances expect their CPUID to stay stable.
    pub fn with_vcpus_sharing_l1l2(self, vcpus: NonZeroU16) -> Self {
        Self { threads_per_l1l2: u32::from(vcpus.get()), ..self }
    }

    fn with_package_shift(mut self, package_shift: u32) -> Self {
        self.package_shift = package_shift;
        // Unlike L3 domains, guests get the package shift directly (leaf B.1
        // EAX, Ext8 ApicIdSize) rather than deriving it from a count, so the
        // reported count is the population.
        self.threads_per_package = self
            .packages()
            .iter()
            .map(|package| u32::from(package.num_vcpus))
            .max()
            .expect("layout is not empty");
        let l3_shift = self.l3_shift.min(package_shift);
        self.with_l3_shift(l3_shift)
    }

    fn with_l3_shift(mut self, l3_shift: u32) -> Self {
        self.l3_shift = l3_shift;
        // Guests map a given ID to its L3 domain by shifting off `⌈log2(N)⌉`
        // bits, where N is the reported count of vCPUs sharing an L3 cache.
        // With sparse IDs, each L3 domain may not be populated densely from
        // its start, so reporting the actual population as the count could
        // underestimate the required shift. Instead, we report one more than
        // the highest ID to cover the entire domain.
        self.threads_per_l3 = self
            .ids
            .iter()
            .map(|&id| low_bits(id, l3_shift) + 1)
            .max()
            .expect("layout is not empty");
        self
    }

    /// A single-package layout of APIC IDs `0..count`. See [`Self::from_ids`].
    pub fn contiguous(count: NonZeroU16, smt: Smt) -> Self {
        Self::from_ids(0..count.get(), smt)
            .expect("contiguous IDs from 0 are a valid single-package layout")
    }

    /// APIC ID layout for a single vCPU without SMT.
    pub fn single_vcpu() -> Self {
        Self::contiguous(NonZeroU16::MIN, Smt::Disabled)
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

    /// Whether the APIC IDs are exactly `0..num_vcpus()`, with no gaps.
    pub fn is_contiguous(&self) -> bool {
        // The IDs are distinct and include 0, so they are contiguous exactly
        // when the largest is one less than the count.
        let last = self.ids.last().expect("layout has at least the BSP");
        let count = u32::try_from(self.ids.len()).expect("count fits in u32");
        last.apic_id() + 1 == count
    }

    /// Whether the vCPUs are SMT siblings in pairs.
    pub fn smt(&self) -> Smt {
        self.smt
    }

    /// Whether the vCPUs are SMT siblings in pairs.
    pub fn has_smt(&self) -> bool {
        self.smt == Smt::Enabled
    }

    /// Bits of an APIC ID that select a thread within its core.
    pub fn smt_shift(&self) -> u32 {
        self.smt.shift()
    }

    /// The number of cores with at least one vCPU populated, across all
    /// packages.
    pub fn num_cores(&self) -> u16 {
        let shift = self.smt_shift();
        let cores = self.ids.iter().map(|id| id.apic_id() >> shift).dedup();
        u16::try_from(cores.count()).expect("core count fits in u16")
    }

    /// The number of packages with at least one vCPU populated.
    pub fn num_packages(&self) -> u16 {
        u16::try_from(self.packages().len()).expect("package count fits")
    }

    /// The packages with at least one vCPU populated, in ascending order.
    pub fn packages(&self) -> Vec<Package> {
        let smt_shift = self.smt_shift();
        let package_shift = self.package_shift;
        self.ids
            .iter()
            .map(|id| id.apic_id())
            .chunk_by(|id| id >> package_shift)
            .into_iter()
            .map(|(index, ids)| {
                let ids: Vec<u32> = ids.collect();
                let cores = ids.iter().map(|id| id >> smt_shift).dedup();
                Package {
                    index,
                    num_cores: u16::try_from(cores.count())
                        .expect("core count fits in u16"),
                    num_vcpus: u16::try_from(ids.len())
                        .expect("vCPU count fits in u16"),
                }
            })
            .collect()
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
    ///
    /// This is the addressable count, regardless of whether or not every core
    /// has both threads populated.
    pub fn threads_per_core(&self) -> u32 {
        1 << self.smt_shift()
    }

    /// The number of vCPUs to report as sharing an L1 or L2 cache: the
    /// threads of a core, unless overridden by
    /// [`Self::with_vcpus_sharing_l1l2`].
    pub fn threads_per_l1l2(&self) -> u32 {
        self.threads_per_l1l2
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
        1 << (self.package_shift - self.smt_shift())
    }

    /// The number of vCPUs to report as sharing an L3 cache.
    pub fn threads_per_l3(&self) -> u32 {
        self.threads_per_l3
    }

    /// The number of vCPUs to report per package: the population of the most
    /// populated package.
    pub fn threads_per_package(&self) -> u16 {
        u16::try_from(self.threads_per_package).expect("fits in u16")
    }
}

impl fmt::Debug for ApicIdLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use fmt::Write;

        fn write_ids(
            f: &mut fmt::Formatter<'_>,
            ids: impl Iterator<Item = VcpuId>,
        ) -> fmt::Result {
            let runs =
                ids.enumerate().chunk_by(|&(i, id)| id.apic_id() as usize - i);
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

        /// The IDs of each package, e.g. `[0-11;16-27]`.
        struct Packages<'a>(&'a ApicIdLayout);
        impl fmt::Debug for Packages<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let layout = self.0;
                let shift = layout.package_shift;
                let packages = layout
                    .ids
                    .iter()
                    .copied()
                    .chunk_by(|id| id.apic_id() >> shift);
                f.write_char('[')?;
                for (i, (_, ids)) in packages.into_iter().enumerate() {
                    if i != 0 {
                        f.write_char(';')?;
                    }
                    write_ids(f, ids)?;
                }
                f.write_char(']')?;
                Ok(())
            }
        }

        f.debug_struct("ApicIdLayout")
            .field("packages", &Packages(self))
            .field("smt", &self.smt)
            .field("l3_shift", &self.l3_shift)
            .field("package_shift", &self.package_shift)
            .field("threads_per_l3", &self.threads_per_l3)
            .field("threads_per_package", &self.threads_per_package)
            .field("threads_per_l1l2", &self.threads_per_l1l2)
            .finish()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn nz(n: u16) -> NonZeroU16 {
        NonZeroU16::new(n).unwrap()
    }

    #[test]
    fn contiguity() {
        assert!(ApicIdLayout::single_vcpu().is_contiguous());
        assert!(ApicIdLayout::contiguous(nz(7), Smt::Enabled).is_contiguous());
        assert!(ApicIdLayout::from_ids([0u16, 1, 2], Smt::Disabled)
            .unwrap()
            .is_contiguous());
        assert!(!ApicIdLayout::from_ids([0u16, 1, 3], Smt::Disabled)
            .unwrap()
            .is_contiguous());
    }

    #[test]
    fn single_package() {
        let layout = ApicIdLayout::contiguous(nz(24), Smt::Enabled)
            .with_max_vcpus_sharing_l3(nz(16));
        assert_eq!(layout.package_shift(), 5);
        assert_eq!(layout.num_packages(), 1);
        assert_eq!(layout.threads_per_package(), 24);
        assert_eq!(layout.threads_per_l3(), 16);
        assert_eq!(
            layout.packages(),
            [Package { index: 0, num_cores: 12, num_vcpus: 24 }]
        );

        // One package always spans everything, however sparse.
        let layout =
            ApicIdLayout::from_ids([0u16, 1, 254, 255, 256, 257], Smt::Enabled)
                .unwrap();
        assert_eq!(layout.package_shift(), 9);
        assert_eq!(layout.threads_per_package(), 6);
        assert_eq!(
            layout.packages(),
            [Package { index: 0, num_cores: 3, num_vcpus: 6 }]
        );
    }

    #[test]
    fn contiguous_packages() {
        // 32 vCPUs as two sockets of 16, each with two 8-vCPU L3s.
        let layout =
            ApicIdLayout::from_ids_multi(0u16..32, Smt::Enabled, nz(2))
                .unwrap()
                .with_max_vcpus_sharing_l3(nz(8));
        assert_eq!(layout.smt_shift(), 1);
        assert_eq!(layout.l3_shift(), 3);
        assert_eq!(layout.package_shift(), 4);
        assert_eq!(layout.num_packages(), 2);
        assert_eq!(layout.num_cores(), 16);
        assert_eq!(layout.threads_per_package(), 16);
        assert_eq!(layout.threads_per_l3(), 8);
        assert_eq!(
            layout.packages(),
            [
                Package { index: 0, num_cores: 8, num_vcpus: 16 },
                Package { index: 1, num_cores: 8, num_vcpus: 16 },
            ]
        );

        // Contiguous IDs only form power-of-two packages, so 24 as two
        // packages splits unevenly.
        let layout =
            ApicIdLayout::from_ids_multi(0u16..24, Smt::Enabled, nz(2))
                .unwrap();
        assert_eq!(layout.package_shift(), 4);
        assert_eq!(layout.threads_per_package(), 16);
        assert_eq!(
            layout.packages().iter().map(|p| p.num_vcpus).collect::<Vec<_>>(),
            [16, 8]
        );
    }

    #[test]
    fn package_bounds() {
        // The L3 cap is clamped to the package.
        let layout =
            ApicIdLayout::from_ids_multi(0u16..32, Smt::Enabled, nz(4))
                .unwrap()
                .with_max_vcpus_sharing_l3(nz(32));
        assert_eq!(layout.package_shift(), 3);
        assert_eq!(layout.l3_shift(), 3);
        assert_eq!(layout.threads_per_l3(), 8);
        assert_eq!(layout.num_packages(), 4);

        // A package is never smaller than a core, so SMT siblings can't be
        // split across packages.
        assert_eq!(
            ApicIdLayout::from_ids_multi(0u16..4, Smt::Enabled, nz(4))
                .unwrap_err(),
            LayoutError::PackageCount(nz(4))
        );
        let layout =
            ApicIdLayout::from_ids_multi(0u16..4, Smt::Enabled, nz(2)).unwrap();
        assert_eq!(layout.package_shift(), 1);
        assert_eq!(layout.num_packages(), 2);
    }

    #[test]
    fn sparse_packages() {
        // 0-11 and 16-27 as two packages of 12.
        let ids = (0u16..12).chain(16..28);
        let layout =
            ApicIdLayout::from_ids_multi(ids.clone(), Smt::Enabled, nz(2))
                .unwrap();
        assert_eq!(layout.package_shift(), 4);
        assert_eq!(layout.threads_per_package(), 12);
        assert_eq!(layout.threads_per_l3(), 12);
        assert_eq!(
            layout.packages(),
            [
                Package { index: 0, num_cores: 6, num_vcpus: 12 },
                Package { index: 1, num_cores: 6, num_vcpus: 12 },
            ]
        );
        assert_eq!(
            ApicIdLayout::from_ids_multi(ids, Smt::Enabled, nz(3)).unwrap_err(),
            LayoutError::PackageCount(nz(3))
        );

        // Unevenly populated packages report the largest population (while
        // L3 reports the extent), and a lone thread after a hole is its own
        // core.
        let layout = ApicIdLayout::from_ids_multi(
            [0u16, 3, 4, 5, 8],
            Smt::Enabled,
            nz(2),
        )
        .unwrap();
        assert_eq!(layout.package_shift(), 3);
        assert_eq!(layout.threads_per_package(), 4);
        assert_eq!(layout.threads_per_l3(), 6);
        assert_eq!(
            layout.packages(),
            [
                Package { index: 0, num_cores: 3, num_vcpus: 4 },
                Package { index: 1, num_cores: 1, num_vcpus: 1 },
            ]
        );
        assert_eq!(layout.num_cores(), 4);
    }
}
