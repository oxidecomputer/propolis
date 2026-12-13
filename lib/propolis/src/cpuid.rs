// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::collections::BTreeSet;
use std::num::NonZeroU16;

use cpuid_utils::{CpuidIdent, CpuidMapInsertError, CpuidSet, CpuidValues};

/// Convert a [bhyve_api::vcpu_cpuid_entry] into an ([CpuidIdent],
/// [CpuidValues]) tuple, suitable for insertion into a [CpuidSet].
///
/// This would be implemented as a [From] trait if rust let us.
pub fn from_raw(
    value: bhyve_api::vcpu_cpuid_entry,
) -> (CpuidIdent, CpuidValues) {
    let subleaf = if value.vce_flags & bhyve_api::VCE_FLAG_MATCH_INDEX != 0 {
        Some(value.vce_index)
    } else {
        None
    };

    (
        CpuidIdent { leaf: value.vce_function, subleaf },
        CpuidValues {
            eax: value.vce_eax,
            ebx: value.vce_ebx,
            ecx: value.vce_ecx,
            edx: value.vce_edx,
        },
    )
}

#[derive(Debug, thiserror::Error)]
pub enum SpecializeError {
    #[error("unsupported cache level")]
    UnsupportedCacheLevel,
    #[error("missing vcpu id")]
    MissingVcpuId,
    #[error("unable to specialize leaf {leaf:08x}, {why:?} value={value:x}")]
    IncompatibleTopology { leaf: u32, value: u32, why: Option<&'static str> },
    #[error(transparent)]
    CpuidMapError {
        #[from]
        map_error: CpuidMapInsertError,
    },
}

/// Indicates how many vCPUs an L3 cache is shared across.
enum L3Sharing {
    All,
    Max(NonZeroU16),
}

/// Specialize a set of cpuid leafs for provided attributes.
///
/// This includes things such as a CPU topology (cores/threads/etc), a given
/// vCPU ID (APIC, core/thread ID, etc), or other info tidbits.
pub struct Specializer {
    num_vcpu: NonZeroU16,
    max_vcpuid: Option<u32>,
    vcpuid: Option<i32>,
    has_smt: bool,
    l3_sharing: L3Sharing,
    cpu_topo_populate: BTreeSet<TopoKind>,
    cpu_topo_clear: BTreeSet<TopoKind>,
}
impl Specializer {
    pub fn new(count: NonZeroU16) -> Self {
        Self {
            num_vcpu: count,
            max_vcpuid: None,
            vcpuid: None,
            has_smt: false,
            l3_sharing: L3Sharing::All,
            cpu_topo_populate: BTreeSet::new(),
            cpu_topo_clear: BTreeSet::new(),
        }
    }

    /// Specify the largest vCPU ID in the instance.
    ///
    /// bhyve uses a vCPU's ID as its APIC ID. If the instance's vCPU IDs are
    /// not contiguous from 0, the topology information must cover the whole
    /// range of APIC IDs rather than just the number of vCPUs.
    ///
    /// If this is not specified, vCPU IDs are assumed to be contiguous.
    pub fn with_max_vcpuid(self, max_vcpuid: i32) -> Self {
        let max_vcpuid =
            u32::try_from(max_vcpuid).expect("vCPU IDs are non-negative");
        Self { max_vcpuid: Some(max_vcpuid), ..self }
    }

    /// Specify vCPU ID to specialize for
    pub fn with_vcpuid(self, vcpuid: i32) -> Self {
        // bhyve vCPU IDs may be sparse, so this can't be checked against the
        // vCPU count.
        assert!(vcpuid >= 0);
        Self { vcpuid: Some(vcpuid), ..self }
    }

    /// The number of APIC IDs spanned by the instance's vCPUs: one more than
    /// the largest vCPU ID, or the number of vCPUs if IDs are contiguous.
    fn apic_id_span(&self) -> u32 {
        let num_vcpu = u32::from(self.num_vcpu.get());
        match self.max_vcpuid {
            Some(max) => num_vcpu.max(max + 1),
            None => num_vcpu,
        }
    }

    /// The number of bits needed to identify a vCPU within its package. This is
    /// the minimum number of bits needed to address [`Self::apic_id_span()`],
    /// with at least one bit for the thread level if SMT is enabled.
    fn apic_id_width(&self) -> u32 {
        let width = self.apic_id_span().next_power_of_two().trailing_zeros();
        if self.has_smt {
            width.max(1)
        } else {
            width
        }
    }

    /// Specify CPU topology types to render into the specialized [CpuidSet]
    ///
    /// Without an explicit CPU topology to be specialized for, the resulting
    /// CPUID leaves will indicate `num_vcpu`-many sockets each with one thread.
    pub fn with_cpu_topo(
        self,
        has_smt: bool,
        populate: impl Iterator<Item = TopoKind>,
    ) -> Self {
        let mut cpu_topo_populate = BTreeSet::new();

        for t in populate {
            cpu_topo_populate.insert(t);
        }

        Self { has_smt, cpu_topo_populate, ..self }
    }

    /// Specify cache topology to be used for the specialized [CpuidSet]
    ///
    /// Without an explicit cache topology to be specialized for, the resulting
    /// CPUID leaves will indicate L1/L2 caches shared according to SMT and an
    /// L3 cache shared across all vCPUs.
    pub fn with_cache_topo(self, max_vcpus_sharing_l3: NonZeroU16) -> Self {
        Self { l3_sharing: L3Sharing::Max(max_vcpus_sharing_l3), ..self }
    }

    /// Returns the max number of vCPUs sharing an L3 cache.
    ///
    /// By default we present a cache topology where the L3 cache is
    /// shared across all vCPUs, unless an explicit cap has been set
    /// with [`Self::with_cache_topo()`].
    fn max_vcpus_sharing_l3(&self) -> u32 {
        match self.l3_sharing {
            // Guests find the vCPUs sharing this cache by
            // masking off low bits of their APIC IDs, so this
            // must span all of them.
            L3Sharing::All => self.apic_id_span(),
            L3Sharing::Max(max) => u32::from(max.get()),
        }
    }

    /// Specify CPU topology types to clear from the specialized [CpuidSet]
    ///
    /// Some leafs in the provided set may not match expectations for the given
    /// CPU vendor.  Without populating it with generated data (via
    /// [`Self::with_cpu_topo()`]), those leafs can be cleared out.
    pub fn clear_cpu_topo(self, clear: impl Iterator<Item = TopoKind>) -> Self {
        let mut cpu_topo_clear = BTreeSet::new();
        for t in clear {
            cpu_topo_clear.insert(t);
        }

        Self { cpu_topo_clear, ..self }
    }

    /// Given the attributes and modifiers specified in this [Specializer],
    /// render an updated [CpuidSet] reflecting those data.
    pub fn execute(
        self,
        mut set: CpuidSet,
    ) -> Result<CpuidSet, SpecializeError> {
        // apply any requested topo info fixups
        self.fix_cpu_topo(&mut set)?;

        // APIC ID based on vcpuid
        if let Some(vcpuid) = self.vcpuid {
            if let Some(ent) = set.get_mut(CpuidIdent::leaf(1)) {
                // bits 31:24 contain initial APIC ID. With x2APIC IDs above
                // 255, this holds only the low 8 bits, as on hardware; guests
                // use leaf B (or 1F) for the full x2APIC ID.
                ent.ebx &= !0xff000000;
                ent.ebx |= ((vcpuid as u32) & 0xff) << 24;
            }
        }

        Ok(set)
    }

    fn fix_cpu_topo(&self, set: &mut CpuidSet) -> Result<(), SpecializeError> {
        // APM volume 3, "CPUID Fn8000_0008_ECX Size Identifiers". Mask of both
        // ApicIdSize and NC. Note that starting with AMD Family 1Ah (Turin),
        // NC was widened from ECX[7:0] to ECX[11:0] to accomodate Dense Turin
        // parts with more than 256 threads.
        const EXT8_ECX_TOPO_FIELDS_MASK: u32 = 0x00_00_ff_ff;
        // APM volume 3, "CPUID Fn8000_001D_EAX_x[N:0] Cache Properties". Mask
        // of NumSharingCache.
        const EXT1D_EAX_NUM_SHARING_CACHE_MASK: u32 = 0x03_ff_c0_00;

        // The number of logical threads available to the guest.
        let num_vcpu = u32::from(self.num_vcpu.get());

        // The number of APIC IDs spanned by the guest's vCPUs. This is
        // `num_vcpu` unless the vCPU IDs are sparse.
        let apic_id_span = self.apic_id_span();

        for topo in self.cpu_topo_populate.union(&self.cpu_topo_clear) {
            let leaf = *topo as u32;

            if !self.cpu_topo_populate.contains(topo) {
                // We aren't fixing up this leaf, we're just asked to entirely
                // discard it.
                match topo {
                    TopoKind::Std1 => {
                        return Err(SpecializeError::IncompatibleTopology {
                            leaf: 1,
                            value: 0,
                            why: Some(
                                "CPUID leaf 1 topology action must \
                                 be Ignore or Specialize",
                            ),
                        });
                    }
                    TopoKind::Std4 | TopoKind::StdB => {
                        // To "clear" the topology indicated by leaves 4 or Bh,
                        // we'll remove all subleaves.
                        set.remove_leaf(leaf);
                    }
                    TopoKind::Std1F => {
                        // TODO: Handle Std1F topo info. Zeroing the values here
                        // is *probably* okay for Intel: EBX[15:0] being zero
                        // is said explicitly by the SDM to mean invalid, and
                        // ECX[15:0] report DOMAIN_TYPE where 0 is invalid.
                        //
                        // Simply removing the leaf is probably not sufficient,
                        // since the missing-leaf fallback behavior is to return
                        // the previous existing leaf. A guest would get leaf 1E
                        // (or other!) as the 1F topology information.
                        let leaf_ident = CpuidIdent::leaf(leaf);
                        if let Some(leaf) = set.get_mut(leaf_ident) {
                            leaf.eax = 0;
                            leaf.ebx = 0;
                            leaf.ecx = 0;
                            leaf.edx = 0;
                        }
                    }
                    TopoKind::Ext8 => {
                        // We can't just remove leaf 8000_0008 if we're
                        // "clearing" the topology: if it's included by the
                        // extended leaf limit then the address size identifiers
                        // in EAX are likely needed by guests, and the bits in
                        // EBX may be interesting.
                        let leaf_ident = CpuidIdent::leaf(0x8000_0008);
                        if let Some(features) = set.get_mut(leaf_ident) {
                            features.ecx &= !EXT8_ECX_TOPO_FIELDS_MASK;
                        }
                    }
                    TopoKind::Ext1D => {
                        let mut subleaf = 0;
                        while let Some(entry) =
                            set.get_mut(CpuidIdent::subleaf(leaf, subleaf))
                        {
                            subleaf += 1;
                            let cache_type = entry.eax & 0b11111;

                            // From the APM: "Null; no more caches."
                            if cache_type == 0x00 {
                                break;
                            }

                            // Whatever NumSharingCache *was*, we've been asked
                            // to clear it.
                            entry.eax &= !EXT1D_EAX_NUM_SHARING_CACHE_MASK;
                        }
                    }
                    TopoKind::Ext1E => {
                        set.remove_leaf(leaf);

                        let ext_features = CpuidIdent::leaf(0x8000_0001);
                        // If the CPUID profile defines leaf 0x8000_0001, Extended
                        // Processor and Feature Identifier, make sure the bit that
                        // would indicate leaf Ext1E support is clear. We've just
                        // discarded the leaf, so there's no meaningful data here.
                        if let Some(features) = set.get_mut(ext_features) {
                            // APM volume 3, "CPUID Fn8000_0001_ECX Feature
                            // Identifiers"
                            const TOPO_EXTENSIONS_BIT: u32 = 1 << 22;
                            features.ecx &= !TOPO_EXTENSIONS_BIT;
                        }
                    }
                }

                continue;
            }

            if !set.contains_leaf(leaf) {
                // If the leaf isn't present at all, we won't try to specialize
                // it. This lets callers request specializing any/all leaves
                // related to CPU topology without us inventing Intel-only
                // leaves on AMD or AMD-only leaves on Intel.
                continue;
            }

            match topo {
                TopoKind::Std1 => {
                    let vendor = set.vendor();
                    let ent = set
                        .get_mut(CpuidIdent::leaf(leaf))
                        .expect("leaf to specialize exists");

                    const LEAF1_EDX_HTT: u32 = 1 << 28;
                    const LEAF1_EBX_LPROC_MASK: u32 = 0xff << 16;

                    // The "HTT" bit, which some documents have in the past called
                    // "Hyper-Threading Technology". It turns out this bit actually has
                    // almost nothing to do with HyperThreading or SMT generally - it
                    // instead communicates if the package *might* support more than one
                    // logical processor. Both the SDM and APM indicate that EBX[23:16]
                    // is only valid if the HTT bit is set.
                    //
                    // This is functionally always set: even with `!has_smt` or
                    // `num_vcpu == 1`, an operating system can discover that there
                    // is only one logical processor in many ways, including via
                    // leaf 1's LogicalProcessorCount being one.
                    //
                    // A guest may instead refer to the extended topology leaves (StdB,
                    // Std1F, Ext26) to determine SMT/Thread levels. Not to mention,
                    // if a processor does *not* have SMT enabled, other leaves (Std4,
                    // Ext1E) will instead simply read as L1/L2 caches inhabited by one
                    // core, rather than two.
                    ent.edx |= LEAF1_EDX_HTT;
                    // EBX[23:16] - Maximum number of addressable IDs for logical
                    // CPUs in this package, covering the span of their APIC IDs
                    // (saturated to 255).
                    //
                    // On Intel, the addressable IDs are reported as powers-of-2
                    // (e.g., a 6-core, 12 thread would report 16 here). AMD
                    // refers to this field as LogicalProcessorCount and reports
                    // the actual count.
                    let lproc = if vendor.is_intel() {
                        1 << self.apic_id_width()
                    } else {
                        apic_id_span
                    };
                    ent.ebx &= !LEAF1_EBX_LPROC_MASK;
                    ent.ebx |= lproc.min(0xff) << 16;
                }
                TopoKind::Std4 => {
                    // Leaf 4 is reserved by AMD, but Intel includes some
                    // topology information here that OSes may use. From the
                    // Intel SDM vol. 2A on
                    //
                    // > Deterministic Cache Parameters Leaf
                    // > (Initial EAX Value = 04H)
                    //
                    // Bits 25-14 are the maximum number of addressable IDs for
                    // logical processors sharing this cache (e.g. "1" for L1
                    // and L2 caches, and "all" for L3)
                    //
                    // Bits 31-26 are the maximum number of addressable IDs for
                    // processor cores in the package. This is constant for all
                    // valid subleaves.

                    // Leaf 1 EBX[23:16] reports the maximum number of
                    // addressable IDs for logical CPUs in this package, while
                    // leaf 4 EAX[31:26] reports the same but for physical cores
                    // in the package (zero-based). Again, we want this to cover
                    // the whole (possibly sparse) span of APIC IDs.
                    //
                    // When SMT is enabled, sibling threads in a core differ in
                    // their APIC IDs in just the last bit. We currently enforce
                    // sparse APIC ID layouts with SMT always provide sibling
                    // threads in pairs (2n, 2n + 1) but legacy layouts always
                    // provided `has_smt: true` even with odd vCPU counts. But
                    // since this field is not a direct count but rather the
                    // _addressable_ IDs, we're dealing with powers-of-two.
                    let smt_width = u32::from(self.has_smt);
                    let cores = 1u32 << (self.apic_id_width() - smt_width);

                    // Bits 31-26 can only express up to 64 cores. Hardware
                    // with more cores than that saturates the field, and OSes
                    // consult leaf B (or 1F) for the real topology instead;
                    // leaf 4's count is only a fallback for when those are
                    // absent. Do the same here.
                    const LEAF4_MAX_CORES: u32 = 0b100_0000;

                    // Cache types come in any order, but type 0 means there are
                    // no more caches, so iterate and adjust as needed until we
                    // see that.
                    for i in 0..cpuid_utils::bits::MAX_REASONABLE_SUBLEAVES {
                        let subleaf = set.get_mut(CpuidIdent::subleaf(4, i));
                        let Some(subleaf) = subleaf else {
                            // We've reached the end of provided subleaves, so
                            // we're done here.
                            break;
                        };

                        const LEAF4_EAX_CACHE_TYPE: u32 = 0x00_00_00_1f;
                        const LEAF4_EAX_CACHE_LEVEL: u32 = 0x00_00_00_e0;
                        // EAX bits 13-8 are reserved or not consulted here.
                        const LEAF4_EAX_VCPU_MASK: u32 = 0x03_ff_c0_00;
                        const LEAF4_EAX_VPROC_MASK: u32 = 0xfc_00_00_00;

                        let ty = subleaf.eax & LEAF4_EAX_CACHE_TYPE;
                        let level = (subleaf.eax & LEAF4_EAX_CACHE_LEVEL) >> 5;

                        if ty == 0 {
                            // "Null" cache. This is not a cache, and there are
                            // no more caches. We're done here.
                            break;
                        }

                        // Zero out the prior processor core count.
                        subleaf.eax &= !LEAF4_EAX_VPROC_MASK;
                        // The processor count is encoded as one less than the
                        // real count (e.g. 0x3f is 64 processors, 0x00 is 1
                        // processor)
                        subleaf.eax |= (cores.min(LEAF4_MAX_CORES) - 1) << 26;

                        // L1/L2 shared by SMT siblings, L3 shared by whole VM.
                        //
                        // Per Intel SDM, EAX[25:14] is "Maximum number of
                        // addressable IDs for logical processors sharing this
                        // cache". Add one to get the actual count; the nearest
                        // power of 2 >= that value gives the APIC ID mask width.
                        if level < 3 {
                            subleaf.eax &= !LEAF4_EAX_VCPU_MASK;
                            if self.has_smt {
                                // 2 logical processors share L1/L2 so (1 + 1) = 2
                                subleaf.eax |= 1 << 14;
                            }
                        } else {
                            subleaf.eax &= !LEAF4_EAX_VCPU_MASK;
                            // Like the core count, this is a number of
                            // addressable IDs, which hardware reports as a
                            // power of two.
                            let max_vcpus_sharing_l3 =
                                self.max_vcpus_sharing_l3().next_power_of_two();
                            let shifted_vcpu = (max_vcpus_sharing_l3 - 1) << 14;
                            if shifted_vcpu & !LEAF4_EAX_VCPU_MASK != 0 {
                                return Err(
                                    SpecializeError::IncompatibleTopology {
                                        leaf,
                                        value: max_vcpus_sharing_l3,
                                        why: Some(
                                            "more vCPUs sharing L3 than \
                                            leaf 4 can express",
                                        ),
                                    },
                                );
                            }
                            subleaf.eax |= shifted_vcpu;
                        }
                    }
                }
                TopoKind::StdB => {
                    let Some(vcpuid) = self.vcpuid.map(|id| id as u32) else {
                        return Err(SpecializeError::MissingVcpuId);
                    };

                    // The defined bits in leaf B EAX and EBX agree across Intel
                    // and AMD, but the exact names differ.
                    //
                    // From Intel:
                    // * EAX[4:0] is SHIFT_COUNT,
                    // * EBX[15:0] is NEXT_LEVEL_NUM_LP
                    //
                    // From AMD, subleaves are documented individually:
                    // * EAX[4:0] - ThreadMaskWidth (ECX=0 SMT / Thread Level)
                    //            - CoreMaskWidth   (ECX=1 Core / Package Level)
                    // * EBX[15:0] - NumLogProc
                    //

                    // Subleaf 0 is the "Logical Processor" (thread) level:
                    // EAX indicates the number of bits in an APIC ID shared
                    // by threads on the same core and EBX, the number of
                    // threads per core.
                    //
                    // Without SMT, there's one thread per core and nothing
                    // to shift off.
                    let (smt_shift, threads_per_core) = if self.has_smt {
                        (1, 2)
                    } else {
                        // Note that setting smt_shift=0 here means that
                        // leaf B.0 EAX will be all-zero. The APM and SDM both
                        // say that querying an invalid leaf returns EAX=0, but
                        // neither document says that EAX=0 itself implies an
                        // invalid leaf. The SDM *does* state that EBX[15:0]=0
                        // implies an invalid leaf.
                        //
                        // For AMD's part, PPRs and CPUID dumps online agree
                        // about hardware behavior: if SMT is disabled, subleaf
                        // 0 returns 0 for `smt_shift`.
                        (0, 1)
                    };
                    set.insert(
                        CpuidIdent::subleaf(leaf, 0),
                        CpuidValues {
                            eax: smt_shift,
                            ebx: threads_per_core,
                            ecx: 0x100,
                            edx: vcpuid,
                        },
                    )?;

                    // Subleaf 1 is the "Core" level: EAX indicates the number
                    // of bits in an APIC ID shared by cores within a package.
                    // This is also the last level described by this leaf and
                    // so covers the whole range of (possibly sparse) APIC IDs.
                    let core_shift = self.apic_id_width();
                    if core_shift > 0b1_1111 {
                        return Err(SpecializeError::IncompatibleTopology {
                            leaf,
                            value: core_shift,
                            why: Some("Leaf B.1 CoreMaskWidth above 31 bits?"),
                        });
                    }
                    set.insert(
                        CpuidIdent::subleaf(leaf, 1),
                        CpuidValues {
                            eax: core_shift,
                            ebx: num_vcpu,
                            ecx: 0x201,
                            edx: vcpuid,
                        },
                    )?;

                    // Queries with ecx beyond the defined leaves get all-zeroes
                    // in EAX, EBX, and ECX[15:8] to indicate an invalid subleaf
                    // and terminate the topology enumeration. But we still echo
                    // the queried subleaf in ECX[7:0] and x2APIC ID in EDX.
                    set.insert(
                        CpuidIdent::subleaf(leaf, 2),
                        CpuidValues { eax: 0, ebx: 0, ecx: 2, edx: vcpuid },
                    )?;
                }
                TopoKind::Std1F => {
                    // TODO: add 0x1f topo info
                }
                TopoKind::Ext8 => {
                    let ext_features = CpuidIdent::leaf(0x8000_0008);
                    let ext_8h = set
                        .get_mut(ext_features)
                        .expect("leaf to specialize exists");
                    ext_8h.ecx &= !EXT8_ECX_TOPO_FIELDS_MASK;
                    // NC (ECX[11:0]) is the number of threads in the package
                    // minus one. Previously an 8-bit field, with Dense Turin
                    // this was extended to 12 bits. Guests presumably tolerate
                    // this and derive the APIC ID layout from ApicIdSize below
                    // when it is non-zero, and prefer leaf B over this leaf
                    // entirely when it is present.
                    ext_8h.ecx |= num_vcpu.min(0x1000) - 1;
                    // Like leaf B's core shift, this must cover the whole range
                    // of (possibly sparse) APIC IDs, not just the vCPU count.
                    let apic_id_size = self.apic_id_width();
                    if apic_id_size > 0b1111 {
                        return Err(SpecializeError::IncompatibleTopology {
                            leaf,
                            value: apic_id_size,
                            why: Some(
                                "APIC ID size is larger than leaf Ext8 ECX \
                                 can express?",
                            ),
                        });
                    }
                    ext_8h.ecx |= apic_id_size << 12;
                }
                TopoKind::Ext1D => {
                    let mut subleaf = 0;
                    while let Some(entry) =
                        set.get_mut(CpuidIdent::subleaf(leaf, subleaf))
                    {
                        subleaf += 1;
                        let cache_type = entry.eax & 0b11111;
                        let cache_level = (entry.eax >> 5) & 0b111;

                        // From the APM: "Null; no more caches."
                        if cache_type == 0x00 {
                            break;
                        }

                        let num_sharing_cache = match cache_level {
                            // CacheLevel = Level 1 or Level 2
                            0b001 | 0b010 => {
                                if self.has_smt {
                                    2
                                } else {
                                    1
                                }
                            }
                            // CacheLevel = Level 3
                            0b011 => {
                                // Clamp only for L3 caches to preserve existing
                                // 2-way shared L1/L2 for instances that had
                                // Ext1D, 1 vCPU, and also have has_smt=true.
                                std::cmp::min(
                                    self.max_vcpus_sharing_l3(),
                                    apic_id_span,
                                )
                            }
                            other => {
                                return Err(
                                    SpecializeError::IncompatibleTopology {
                                        leaf: 0x8000_001d,
                                        value: other,
                                        why: Some(
                                            "Unknown extended cache level",
                                        ),
                                    },
                                );
                            }
                        };

                        let shifted_num_sharing_cache =
                            (num_sharing_cache - 1) << 14;

                        if shifted_num_sharing_cache
                            & !EXT1D_EAX_NUM_SHARING_CACHE_MASK
                            != 0
                        {
                            return Err(
                                SpecializeError::IncompatibleTopology {
                                    leaf: 0x8000_001d,
                                    value: num_sharing_cache,
                                    why: Some(
                                        "Computed NumSharingCache beyond what \
                                        8000_001d can express",
                                    ),
                                },
                            );
                        }

                        entry.eax &= !EXT1D_EAX_NUM_SHARING_CACHE_MASK;
                        entry.eax |= shifted_num_sharing_cache;
                    }
                }
                TopoKind::Ext1E => {
                    let id = self.vcpuid.unwrap_or(0) as u32;
                    // EBX bits 15:8 hold the zero-based threads per compute
                    // unit, and bits 7:0 the compute unit ID. A "compute unit"
                    // is "one or more physical cores", so it is an arbitrary
                    // choice to pick the upper bits of APIC IDs (those above
                    // the SMT sibling bit, if any) as the compute unit ID.
                    //
                    // The compute unit ID is only 8 bits wide, so with sparse
                    // APIC IDs or more than 256 cores, keep only its low 8
                    // bits, as leaf 1 does for initial APIC IDs. The full
                    // x2APIC ID is in EAX, and guests take the topology from
                    // leaf B when it is present. A coarser compute unit would
                    // not help: guests read the threads per compute unit as the
                    // number of SMT siblings.
                    let (threads_per_cu, compute_unit_id) =
                        if self.has_smt { (2, id >> 1) } else { (1, id) };
                    let ebx =
                        ((threads_per_cu - 1) << 8) | (compute_unit_id & 0xff);
                    set.insert(
                        CpuidIdent::leaf(leaf),
                        CpuidValues {
                            eax: id,
                            ebx,
                            // ECX set to 0 indicates that there is one node in
                            // the virtual CPU socket, and that the current
                            // logical processor is in node 0. Until we support
                            // core scheduling and can meaningfully communicate
                            // NUMA topology to guests this is an OK default.
                            ecx: 0,
                            edx: 0,
                        },
                    )?;

                    let ext_features = CpuidIdent::leaf(0x8000_0001);
                    // If the CPUID profile defines leaf 0x8000_001E, we should
                    // also set the bit in Extended Processor and Feature
                    // Identifier that indicates the extended topology leaves
                    // are meaningful.
                    if let Some(features) = set.get_mut(ext_features) {
                        // APM volume 3, "CPUID Fn8000_0001_ECX Feature
                        // Identifiers"
                        const TOPO_EXTENSIONS_BIT: u32 = 1 << 22;
                        features.ecx |= TOPO_EXTENSIONS_BIT;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Flavors of CPU topology information
#[derive(
    Clone, Copy, Debug, Ord, PartialOrd, Eq, PartialEq, strum::EnumIter,
)]
pub enum TopoKind {
    /// Leaf 0x1 (AMD and Intel `LogicalProcessorCount`)
    Std1 = 0x1,
    /// Leaf 0x4 (legacy Intel cache topology with some CPU information)
    Std4 = 0x4,
    /// Leaf 0xB AMD (and legacy on Intel)
    StdB = 0xb,
    /// Leaf 0x1F (Intel)
    Std1F = 0x1f,
    /// LEAF 0x80000008 (AMD)
    Ext8 = 0x80000008,
    /// LEAF 0x8000001D (AMD)
    Ext1D = 0x8000001d,
    /// LEAF 0x8000001E (AMD)
    Ext1E = 0x8000001e,
}

impl TopoKind {
    /// Return an iterator of the CPU topology information that Propolis
    /// supports specializing. This is intended as a "reasonable default" for
    /// CPUID profile specialization.
    pub fn supported() -> std::array::IntoIter<Self, 6> {
        // Topology leaf 1Fh is entirely TODO, so we can't specialize it.
        [
            TopoKind::Std1,
            TopoKind::Std4,
            TopoKind::StdB,
            TopoKind::Ext8,
            TopoKind::Ext1D,
            TopoKind::Ext1E,
        ]
        .into_iter()
    }
}

/// Parse the Processor Brand String (aka ProcName) from extended leafs
/// 0x8000_0002 - 0x8000_0004.
pub fn parse_brand_string(
    leafs: [CpuidValues; 3],
) -> Result<String, std::str::Utf8Error> {
    let mut buf = Vec::with_capacity(16 * 3);
    for ent in leafs {
        buf.extend_from_slice(&ent.eax.to_le_bytes());
        buf.extend_from_slice(&ent.ebx.to_le_bytes());
        buf.extend_from_slice(&ent.ecx.to_le_bytes());
        buf.extend_from_slice(&ent.edx.to_le_bytes());
    }
    // remove NUL and trailing chars
    if let Some(nul_pos) = buf.iter().position(|c| *c == 0) {
        buf.truncate(nul_pos);
    }
    let untrimmed = std::str::from_utf8(&buf)?;

    // trim any bounding whitespace which remains
    Ok(untrimmed.trim().to_string())
}

#[cfg(test)]
mod test {
    use super::*;
    use cpuid_utils::CpuidVendor;

    const VENDORS: [CpuidVendor; 2] = [CpuidVendor::Intel, CpuidVendor::Amd];

    /// L1 data cache and unified L3 cache descriptors.
    ///
    /// Intel's leaf 4 and AMD's leaf 8000_001D encode cache type (`EAX[4:0]`)
    /// and level (`EAX[7:5]`) the same way, as well as the number of APIC IDs
    /// sharing a cache (`EAX[25:14]`).
    const CACHE_L1D_EAX: u32 = 0x21;
    const CACHE_L3_EAX: u32 = 0x63;

    fn cache_leaf(vendor: CpuidVendor) -> (u32, TopoKind) {
        match vendor {
            CpuidVendor::Intel => (4, TopoKind::Std4),
            CpuidVendor::Amd => (0x8000_001d, TopoKind::Ext1D),
        }
    }

    fn base_set(vendor: CpuidVendor) -> CpuidSet {
        let mut set = CpuidSet::new(vendor);
        set.insert(CpuidIdent::leaf(1), CpuidValues::default()).unwrap();
        let (leaf, _) = cache_leaf(vendor);
        for (i, eax) in [CACHE_L1D_EAX, CACHE_L3_EAX, 0].into_iter().enumerate()
        {
            set.insert(
                CpuidIdent::subleaf(leaf, i as u32),
                CpuidValues { eax, ..Default::default() },
            )
            .unwrap();
        }
        set.insert(CpuidIdent::subleaf(0xb, 0), CpuidValues::default())
            .unwrap();
        if vendor.is_amd() {
            for leaf in [0x8000_0001, 0x8000_0008, 0x8000_001e] {
                set.insert(CpuidIdent::leaf(leaf), CpuidValues::default())
                    .unwrap();
            }
        }
        set
    }

    fn specialize(
        vendor: CpuidVendor,
        num_vcpu: u16,
        max_vcpuid: Option<i32>,
        id: i32,
    ) -> CpuidSet {
        specialize_smt(vendor, num_vcpu, true, max_vcpuid, id)
    }

    fn specialize_smt(
        vendor: CpuidVendor,
        num_vcpu: u16,
        has_smt: bool,
        max_vcpuid: Option<i32>,
        id: i32,
    ) -> CpuidSet {
        let (_, cache_kind) = cache_leaf(vendor);
        specialize_smt_topo(
            vendor,
            num_vcpu,
            has_smt,
            max_vcpuid,
            [TopoKind::Std1, TopoKind::StdB, cache_kind].into_iter(),
            id,
        )
    }

    fn specialize_smt_topo(
        vendor: CpuidVendor,
        num_vcpu: u16,
        has_smt: bool,
        max_vcpuid: Option<i32>,
        topo: impl Iterator<Item = TopoKind>,
        id: i32,
    ) -> CpuidSet {
        let mut spec = Specializer::new(NonZeroU16::new(num_vcpu).unwrap())
            .with_vcpuid(id)
            .with_cpu_topo(has_smt, topo);
        if let Some(max) = max_vcpuid {
            spec = spec.with_max_vcpuid(max);
        }
        spec.execute(base_set(vendor)).unwrap()
    }

    /// The number of APIC IDs the vendor's cache leaf reports sharing an L3
    /// shared by `n` vCPUs.
    fn expected_l3_sharing(vendor: CpuidVendor, n: u32) -> u32 {
        if vendor.is_intel() {
            // Intel Leaf 4 reports power-of-two addressable IDs
            n.next_power_of_two()
        } else {
            // AMD Ext1D reports the count directly
            n
        }
    }

    /// A digest of the CPU/cache topology described by a set of CPUID leaves.
    #[derive(Debug, Copy, Clone, PartialEq)]
    struct TopoDesc {
        /// The xAPIC ID from leaf 1.
        xapic_id: u32,
        /// The leaf B core-level shift.
        core_shift: u32,
        /// The leaf B x2APIC ID.
        x2apic_id: u32,
        /// The number of APIC IDs sharing an L3 cache. This either comes from
        /// leaf 4 (Intel) or leaf 8000_001D (AMD)
        l3_sharing: u32,
    }

    fn topo(vendor: CpuidVendor, set: &CpuidSet) -> TopoDesc {
        let (cache_leaf, _) = cache_leaf(vendor);
        let leaf1 = set.get(CpuidIdent::leaf(1)).unwrap();
        let leafb = set.get(CpuidIdent::subleaf(0xb, 1)).unwrap();
        // double-check we're reading the "core" `HierarchyLevel`/`DOMAIN_TYPE`
        assert_eq!((leafb.ecx >> 8) & 0xff, 2);
        let l3 = set.get(CpuidIdent::subleaf(cache_leaf, 1)).unwrap();
        // double-check we're reading an L3 cache description (leaves 4 and
        // 8000_001D use the same type/level encoding)
        assert_eq!(l3.eax & 0x7f, 0x63);

        TopoDesc {
            xapic_id: leaf1.ebx >> 24,
            core_shift: leafb.eax,
            x2apic_id: leafb.edx,
            l3_sharing: ((l3.eax >> 14) & 0xfff) + 1,
        }
    }

    /// The number of low APIC ID bits a guest masks off to find the vCPUs
    /// sharing a cache shared by `sharing` APIC IDs.
    fn sharing_bits(sharing: u32) -> u32 {
        u32::BITS - (sharing - 1).leading_zeros()
    }

    #[test]
    fn contiguous_ids_unchanged_by_max_vcpuid() {
        // Specifying the max vCPU ID for a contiguous set of IDs must not
        // change what guests see.
        for vendor in VENDORS {
            for id in 0..4 {
                let implicit = specialize(vendor, 4, None, id);
                let explicit = specialize(vendor, 4, Some(3), id);
                implicit.is_equivalent_to(&explicit).unwrap();
                assert_eq!(
                    topo(vendor, &explicit),
                    TopoDesc {
                        xapic_id: id as u32,
                        core_shift: 2,
                        x2apic_id: id as u32,
                        l3_sharing: 4,
                    },
                    "{vendor} vCPU {id}"
                );
            }
        }
    }

    #[test]
    fn sparse_ids_share_l3() {
        // If we have sparse IDs spanning fewer APIC IDs than an L3 can be
        // shared by, that should be reflected in the cache topology.
        for vendor in VENDORS {
            for id in [0, 2, 4, 6] {
                let set = specialize(vendor, 4, Some(6), id);
                let TopoDesc { x2apic_id, l3_sharing, .. } = topo(vendor, &set);

                assert_eq!(
                    l3_sharing,
                    expected_l3_sharing(vendor, 7),
                    "{vendor} vCPU {id}"
                );
                let share_id = sharing_bits(l3_sharing);
                assert_eq!(x2apic_id >> share_id, 0, "{vendor} vCPU {id}");
            }
        }
    }

    #[test]
    fn sparse_ids_span_all_apic_ids() {
        for vendor in VENDORS {
            for id in [0, 1, 256, 257] {
                let set = specialize(vendor, 4, Some(257), id);
                let TopoDesc { xapic_id, core_shift, x2apic_id, l3_sharing } =
                    topo(vendor, &set);

                // Leaf 1 can only report the low 8 bits of the APIC ID.
                assert_eq!(xapic_id, id as u32 & 0xff, "{vendor} vCPU {id}");
                assert_eq!(x2apic_id, id as u32, "{vendor} vCPU {id}");

                // All vCPUs must appear to be in the same package...
                assert_eq!(core_shift, 9, "{vendor} vCPU {id}");
                assert_eq!(x2apic_id >> core_shift, 0, "{vendor} vCPU {id}");

                // ...and without an explicit cache topology, sharing one L3
                // spanning all their APIC IDs.
                assert_eq!(
                    l3_sharing,
                    expected_l3_sharing(vendor, 258),
                    "{vendor} vCPU {id}"
                );
                let share_id = sharing_bits(l3_sharing);
                assert_eq!(x2apic_id >> share_id, 0, "{vendor} vCPU {id}");
            }
        }
    }

    #[test]
    fn sparse_ids_capped_l3() {
        for vendor in VENDORS {
            for id in [0, 1, 256, 257] {
                let (_, cache_kind) = cache_leaf(vendor);
                let set = Specializer::new(NonZeroU16::new(4).unwrap())
                    .with_vcpuid(id)
                    .with_cpu_topo(
                        true,
                        [TopoKind::StdB, cache_kind].into_iter(),
                    )
                    .with_cache_topo(NonZeroU16::new(16).unwrap())
                    .with_max_vcpuid(257)
                    .execute(base_set(vendor))
                    .unwrap();
                let TopoDesc { x2apic_id, l3_sharing, .. } = topo(vendor, &set);
                assert_eq!(l3_sharing, 16, "{vendor} vCPU {id}");
                let share_id = sharing_bits(l3_sharing);
                assert_eq!(
                    x2apic_id >> share_id,
                    id as u32 >> share_id,
                    "{vendor} vCPU {id}"
                );
            }
        }
    }

    #[test]
    fn leaf_b_smt_level() {
        for vendor in VENDORS {
            for (has_smt, shift, threads) in [(true, 1, 2), (false, 0, 1)] {
                for id in [0, 1, 256, 257] {
                    let set = specialize_smt(vendor, 4, has_smt, Some(257), id);
                    let smt = set.get(CpuidIdent::subleaf(0xb, 0)).unwrap();
                    assert_eq!(smt.eax, shift);
                    assert_eq!(smt.ebx, threads);
                    assert_eq!((smt.ecx >> 8) & 0xff, 1);
                    assert_eq!(smt.edx, id as u32);
                }
            }
        }
    }

    #[test]
    fn apic_id_width_is_minimal() {
        // (num_vcpu, has_smt, max_vcpuid, expected width)
        let cases = [
            (1, false, None, 0),
            (1, true, None, 1),
            (2, false, None, 1),
            (2, true, None, 1),
            (4, true, None, 2),
            (6, true, None, 3),
            (4, true, Some(6), 3),
            (4, true, Some(257), 9),
        ];
        for vendor in VENDORS {
            let topo_leaves = match vendor {
                CpuidVendor::Amd => {
                    [TopoKind::Std1, TopoKind::StdB, TopoKind::Ext8].as_slice()
                }
                CpuidVendor::Intel => {
                    [TopoKind::Std1, TopoKind::StdB].as_slice()
                }
            };
            for (num_vcpu, has_smt, max_vcpuid, width) in cases {
                let set = specialize_smt_topo(
                    vendor,
                    num_vcpu,
                    has_smt,
                    max_vcpuid,
                    topo_leaves.iter().copied(),
                    0,
                );
                let leafb = set.get(CpuidIdent::subleaf(0xb, 1)).unwrap();
                assert_eq!(
                    leafb.eax, width,
                    "{vendor} {num_vcpu} {has_smt} {max_vcpuid:?}"
                );
                if vendor.is_amd() {
                    let ext8 = set.get(CpuidIdent::leaf(0x8000_0008)).unwrap();
                    assert_eq!(
                        (ext8.ecx >> 12) & 0xf,
                        width,
                        "{vendor} {num_vcpu} {has_smt} {max_vcpuid:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn leaf_1_logical_processor_count() {
        // Intel and AMD slightly differ in how Leaf 1 EBX[23:16] is
        // interpreted:
        //   Intel: Max Addressable IDs as power-of-two
        //   AMD: The actual count
        // e.g., for a 6-core, 12 thread, Intel returns 16 and AMD 12.
        // Both saturate at 0xff.
        //
        // (num_vcpu, has_smt, max_vcpuid, expected AMD, expected Intel)
        let cases = [
            (1, false, None, 1, 1),
            (1, true, None, 1, 2),
            (4, true, None, 4, 4),
            (6, true, None, 6, 8),
            (12, true, None, 12, 16),
            (4, true, Some(129), 130, 0xff),
            (4, false, Some(257), 0xff, 0xff),
            (300, false, None, 0xff, 0xff),
            (300, true, Some(511), 0xff, 0xff),
        ];
        for vendor in VENDORS {
            for (num_vcpu, has_smt, max_vcpuid, amd, intel) in cases {
                let set =
                    specialize_smt(vendor, num_vcpu, has_smt, max_vcpuid, 0);
                let leaf1 = set.get(CpuidIdent::leaf(1)).unwrap();
                let count = if vendor.is_intel() { intel } else { amd };
                let case =
                    format!("{vendor} {num_vcpu} {has_smt} {max_vcpuid:?}");
                assert_ne!(leaf1.edx & (1 << 28), 0, "HTT must be set: {case}");
                assert_eq!((leaf1.ebx >> 16) & 0xff, count, "{case}");
            }
        }
    }

    #[test]
    fn leaf_4_core_count() {
        // (num_vcpu, has_smt, max_vcpuid, expected cores)
        let cases = [
            (1, false, None, 1),
            (1, true, None, 1),
            (4, false, None, 4),
            (4, true, None, 2),
            (3, true, None, 2),
            (6, false, None, 8),
            (12, true, None, 8),
            (4, false, Some(6), 8),
            (4, true, Some(6), 4),
            (4, true, Some(257), 64),
        ];
        for (num_vcpu, has_smt, max_vcpuid, cores) in cases {
            let set = specialize_smt_topo(
                CpuidVendor::Intel,
                num_vcpu,
                has_smt,
                max_vcpuid,
                [TopoKind::Std4].into_iter(),
                0,
            );
            for subleaf in 0..2 {
                let leaf4 = set.get(CpuidIdent::subleaf(4, subleaf)).unwrap();
                assert_eq!(
                    (leaf4.eax >> 26) + 1,
                    cores,
                    "{num_vcpu} {has_smt} {max_vcpuid:?} subleaf {subleaf}"
                );
            }
        }
    }

    #[test]
    fn ext8_nc_is_12_bits() {
        // 8000_0008 ECX from a 384-thread EPYC 9965 (NC[11:0] = 383,
        // ApicIdSize = 9), and PerfTscSize (ECX[17:16]) to check that bits
        // outside the topology fields are left alone.
        const PERF_TSC_SIZE: u32 = 0x0003_0000;
        const TEST_ECX: u32 = PERF_TSC_SIZE | 0x917f;

        let mut base = base_set(CpuidVendor::Amd);
        base.get_mut(CpuidIdent::leaf(0x8000_0008)).unwrap().ecx = TEST_ECX;
        let ext8_ecx =
            |set: CpuidSet| set.get(CpuidIdent::leaf(0x8000_0008)).unwrap().ecx;

        for (num_vcpu, ecx) in [
            (4, PERF_TSC_SIZE | (2 << 12) | 3),
            (384, PERF_TSC_SIZE | (9 << 12) | 383),
        ] {
            let set = Specializer::new(NonZeroU16::new(num_vcpu).unwrap())
                .with_vcpuid(0)
                .with_cpu_topo(true, [TopoKind::Ext8].into_iter())
                .execute(base.clone())
                .unwrap();
            assert_eq!(ext8_ecx(set), ecx, "{num_vcpu} vCPUs");
        }

        // Make sure we clear extended NC bits too
        let set = Specializer::new(NonZeroU16::new(4).unwrap())
            .with_vcpuid(0)
            .clear_cpu_topo([TopoKind::Ext8].into_iter())
            .execute(base)
            .unwrap();
        assert_eq!(ext8_ecx(set), PERF_TSC_SIZE);
    }

    #[test]
    fn large_vcpu_counts() {
        for vendor in VENDORS {
            for (num_vcpu, core_shift) in
                [(255u16, 8), (256, 8), (257, 9), (512, 9)]
            {
                for has_smt in [true, false] {
                    let last = i32::from(num_vcpu) - 1;
                    for id in [0, 1, 255, last] {
                        let topo_leaves = match vendor {
                            CpuidVendor::Amd => [
                                TopoKind::Std1,
                                TopoKind::StdB,
                                TopoKind::Ext8,
                                TopoKind::Ext1D,
                                TopoKind::Ext1E,
                            ]
                            .as_slice(),
                            CpuidVendor::Intel => {
                                [TopoKind::Std1, TopoKind::Std4, TopoKind::StdB]
                                    .as_slice()
                            }
                        };

                        let set = specialize_smt_topo(
                            vendor,
                            num_vcpu,
                            has_smt,
                            None,
                            topo_leaves.iter().copied(),
                            id,
                        );

                        // First check leaves valid on both Intel and AMD:
                        // Std1, StdB
                        let leaf1 = set.get(CpuidIdent::leaf(1)).unwrap();
                        assert_eq!(
                            (leaf1.ebx >> 16) & 0xff,
                            u32::from(num_vcpu.min(255))
                        );
                        let leafb =
                            set.get(CpuidIdent::subleaf(0xb, 1)).unwrap();
                        assert_eq!(leafb.eax, core_shift);
                        assert_eq!(leafb.ebx, u32::from(num_vcpu));
                        assert_eq!(leafb.edx, id as u32);
                        assert_eq!(leafb.edx >> core_shift, 0);

                        // Next the vendor-specific cache topology leaves:
                        // Std4 (Intel), Ext1D (AMD)
                        let TopoDesc { x2apic_id, l3_sharing, .. } =
                            topo(vendor, &set);
                        assert_eq!(
                            l3_sharing,
                            expected_l3_sharing(vendor, u32::from(num_vcpu))
                        );
                        assert_eq!(x2apic_id >> sharing_bits(l3_sharing), 0,);

                        if vendor.is_intel() {
                            // Intel: Std4 also encodes the number of
                            // addressable IDs (as a power-of-two),
                            // saturated at 0xff.
                            let leaf4 =
                                set.get(CpuidIdent::subleaf(0x4, 1)).unwrap();
                            assert_eq!((leaf4.eax >> 26) + 1, 64);
                            continue;
                        }

                        // AMD: Ext8, Ext1E
                        let ext8 =
                            set.get(CpuidIdent::leaf(0x8000_0008)).unwrap();
                        assert_eq!((ext8.ecx & 0xfff) + 1, u32::from(num_vcpu));
                        assert_eq!((ext8.ecx >> 12) & 0xf, core_shift);

                        let ext1e =
                            set.get(CpuidIdent::leaf(0x8000_001e)).unwrap();
                        let id = id as u32;
                        assert_eq!(ext1e.eax, id);
                        let (threads, cu) =
                            if has_smt { (2, id >> 1) } else { (1, id) };
                        assert_eq!(((ext1e.ebx >> 8) & 0xff) + 1, threads);
                        assert_eq!(ext1e.ebx & 0xff, cu & 0xff);
                    }
                }
            }
        }
    }
}
