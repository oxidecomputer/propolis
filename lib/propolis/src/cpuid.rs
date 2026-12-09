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

/// Specialize a set of cpuid leafs for provided attributes.
///
/// This includes things such as a CPU topology (cores/threads/etc), a given
/// vCPU ID (APIC, core/thread ID, etc), or other info tidbits.
pub struct Specializer {
    num_vcpu: NonZeroU16,
    vcpuid: Option<i32>,
    has_smt: bool,
    max_vcpus_sharing_l3: NonZeroU16,
    cpu_topo_populate: BTreeSet<TopoKind>,
    cpu_topo_clear: BTreeSet<TopoKind>,
}
impl Specializer {
    pub fn new(count: NonZeroU16) -> Self {
        Self {
            num_vcpu: count,
            vcpuid: None,
            has_smt: false,
            max_vcpus_sharing_l3: count,
            cpu_topo_populate: BTreeSet::new(),
            cpu_topo_clear: BTreeSet::new(),
        }
    }

    /// Specify vCPU ID to specialize for
    pub fn with_vcpuid(self, vcpuid: i32) -> Self {
        Self { vcpuid: Some(vcpuid), ..self }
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
        Self { max_vcpus_sharing_l3, ..self }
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
            if vcpuid as usize >= crate::vcpu::MAXCPU {
                return Err(SpecializeError::IncompatibleTopology {
                    leaf: 0,
                    value: vcpuid as u32,
                    why: Some(
                        "More vCPUs than MAXCPU? This should have been checked \
                         when creating the Machine.",
                    ),
                });
            }

            if let Some(ent) = set.get_mut(CpuidIdent::leaf(1)) {
                // bits 31:24 contain initial APIC ID
                ent.ebx &= !0xff000000;

                let apic_id: u8 = vcpuid.try_into().map_err(|_| {
                    SpecializeError::IncompatibleTopology {
                        leaf: 1,
                        value: vcpuid as u32,
                        why: Some(
                            "Don't know how to set CPUID initial APIC ID \
                             if there are more than 255 IDs!",
                        ),
                    }
                })?;
                ent.ebx |= (apic_id as u32 & 0xff) << 24;
            }
        }

        // logical CPU count (if SMT is enabled)
        if self.has_smt {
            if let Some(ent) = set.get_mut(CpuidIdent::leaf(1)) {
                ent.edx |= 0x1 << 28;
            }
        }

        Ok(set)
    }

    fn fix_cpu_topo(&self, set: &mut CpuidSet) -> Result<(), SpecializeError> {
        // APM volume 3, "CPUID Fn8000_0008_ECX Size Identifiers". Mask of both
        // ApicIdSize and NC.
        const EXT8_ECX_TOPO_FIELDS_MASK: u32 = 0x00_00_f0_ff;
        // APM volume 3, "CPUID Fn8000_001D_EAX_x[N:0] Cache Properties". Mask
        // of NumSharingCache.
        const EXT1D_EAX_NUM_SHARING_CACHE_MASK: u32 = 0x03_ff_c0_00;

        // The number of logical threads available to the guest.
        let num_vcpu = u32::from(self.num_vcpu.get());

        // The number of logical processors the guest should see. If we
        // indicate that SMT is enabled, then vCPUs are presented as pairs
        // of sibling threads on vproc-many processors.
        let num_vproc = if self.has_smt {
            // If vCPUs are not even but we're asked to indicate SMT, we'll have
            // one leftover core which won't have an SMT sibling. We should
            // reject this situation, but we're in a bit of a pickle: guests are
            // set up with `has_smt: true`, with no even-vCPUs constraint, which
            // seems to have been OK in practice due to #940.
            //
            // One remaining question here is: what topology information is
            // communicated for a single-processor system?  There have not been
            // single-processor x86 systems since at *least* Zen, so there's no
            // hardware to compare against here.
            if num_vcpu == 1 {
                // Round up to one virtual processor and hope that guest OSes
                // handle this cleanly.
                1
            } else {
                num_vcpu >> 1
            }
        } else {
            num_vcpu
        };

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
                    let Some(ent) = set.get_mut(CpuidIdent::leaf(leaf)) else {
                        // It is weird, but not necessarily illegal, to not have
                        // a CPUID leaf 1?
                        continue;
                    };
                    // bits 23:16 contain max IDs for logical CPUs in package
                    // TODO: what is in this leaf when `num_vcpu` saturates u8?
                    let logical_procs: u8 =
                        self.num_vcpu.get().try_into().map_err(|_| {
                            SpecializeError::IncompatibleTopology {
                                leaf: 1,
                                value: self.num_vcpu.get() as u32,
                                why: Some(
                                    "Don't know how to set CPUID leaf 1 \
                                     processor count if there are more than \
                                     254 threads!",
                                ),
                            }
                        })?;
                    ent.ebx &= !0xff0000;
                    ent.ebx |= u32::from(logical_procs) << 16;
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

                    // If the number of vCPUs is more than bits 31-26 can
                    // represent, I don't know what to do! This is probably an
                    // all-bits-set-and-use-another-topo-method condition, but
                    // bail out here and demand someone take a look.
                    if num_vproc >= 0b100_0000 {
                        return Err(SpecializeError::IncompatibleTopology {
                            leaf,
                            value: num_vcpu,
                            why: Some(
                                "Don't know how to set CPUID leaf 4 processor \
                                 count if there are more than 64 processors!",
                            ),
                        });
                    } else if num_vproc == 0 {
                        return Err(SpecializeError::IncompatibleTopology {
                            leaf,
                            value: num_vcpu,
                            why: Some(
                                "Cannot specialize CPUID leaf 4 \
                                 for 0 processor VM",
                            ),
                        });
                    }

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
                        subleaf.eax |= (num_vproc - 1) << 26;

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
                            let max_vcpus_sharing_l3 =
                                u32::from(self.max_vcpus_sharing_l3.get());
                            let shifted_vcpu = (max_vcpus_sharing_l3 - 1) << 14;

                            if shifted_vcpu & !LEAF4_EAX_VCPU_MASK != 0 {
                                return Err(
                                    SpecializeError::IncompatibleTopology {
                                        leaf,
                                        value: max_vcpus_sharing_l3,
                                        why: Some("too many vCPUs"),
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

                    if self.has_smt {
                        set.insert(
                            CpuidIdent::subleaf(leaf, 0),
                            CpuidValues {
                                eax: 0x1,
                                ebx: 0x2,
                                ecx: 0x100,
                                edx: vcpuid,
                            },
                        )?;
                    } else {
                        // We notionally want to insert a leaf like
                        // CpuidValues {
                        //     eax: 0x0,
                        //     ebx: 0x1,
                        //     ecx: 0x100,
                        //     edx: vcpuid,
                        // }
                        // here, but EAX=0 implies the leaf is invalid, rather
                        // than the desired "shift x2APIC ID right by 0 to get
                        // to the topology ID of processor cores"
                        //
                        // The question here is: what does this leaf look like
                        // with hyperthreading disabled? Does this leaf return 0
                        // in EAX implying that it is invalid, or is it 1, with
                        // x2APIC IDs skipping every other entry for the
                        // disabled SMT siblings? Whatever hardware does here is
                        // least likely to surprise guest OSes.
                        return Err(SpecializeError::IncompatibleTopology {
                            leaf,
                            value: num_vcpu,
                            why: Some("Leaf B.0 would have EAX=0"),
                        });
                    }
                    // TODO: Not wholly clear if we should just set this to
                    // `ceil(log2(num_vcpu))` (which should guarantee that the
                    // VM is conceptually one socket) or set this to 7 or 8 like
                    // a "normal" processor.
                    //
                    // Go with 8 for now and error if num_vcpu is above that:
                    // you should trip over this quickly if you've bumped up
                    // VM_MAXCPU and you may have hardware to compare against at
                    // that point.
                    if num_vcpu >= 256 {
                        return Err(SpecializeError::IncompatibleTopology {
                            leaf,
                            value: num_vcpu,
                            why: Some(
                                "Don't know how to specialize CPUID leaf \
                                       B for more than 256 processors!",
                            ),
                        });
                    }
                    set.insert(
                        CpuidIdent::subleaf(leaf, 1),
                        CpuidValues {
                            eax: 0x8,
                            ebx: num_vcpu,
                            ecx: 0x201,
                            edx: vcpuid,
                        },
                    )?;

                    // Queries with ecx beyond the defined leaves get all-zeroes
                    set.insert(
                        CpuidIdent::subleaf(leaf, 2),
                        CpuidValues::default(),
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
                    if num_vcpu >= 256 {
                        return Err(SpecializeError::IncompatibleTopology {
                            leaf,
                            value: num_vcpu,
                            why: Some(
                                "Don't know how to specialize CPUID leaf \
                                 8000_0008 for more than 256 processors!",
                            ),
                        });
                    }
                    ext_8h.ecx |= num_vcpu - 1;
                    let apic_id_size =
                        num_vcpu.next_power_of_two().trailing_zeros();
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
                                    u32::from(self.max_vcpus_sharing_l3.get()),
                                    num_vcpu,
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
                    let mut ebx = 0;
                    if self.has_smt {
                        // bits 15:8 hold the zero-based threads-per-compute-unit
                        ebx |= 0x100;
                        // bits 7:0 hold the compute-unit-id. a "compute unit"
                        // is "one or more physical cores", so it is an
                        // arbitrary choice to pick the upper bits of APIC IDs
                        // as the compute unit ID.
                        let compute_unit_id: u8 =
                            (id >> 1).try_into().map_err(|_| {
                                SpecializeError::IncompatibleTopology {
                                    leaf: 0x8000_001e,
                                    value: id,
                                    why: Some(
                                        "Need a more coarse compute unit ID \
                                     for leaf 8000_001e and more than \
                                     256 processors!",
                                    ),
                                }
                            })?;
                        ebx |= compute_unit_id as u32;
                    } else {
                        // No SMT means the zero-based threads-per-compute-unit is 0.
                        ebx &= !0x0000ff00;
                        // bits 7:0 hold the compute-unit-id. Like above, the
                        // compute unit ID selection is arbitrary (that we know
                        // of).
                        let compute_unit_id: u8 =
                            id.try_into().map_err(|_| {
                                SpecializeError::IncompatibleTopology {
                                    leaf: 0x8000_001e,
                                    value: id,
                                    why: Some(
                                        "Need a more coarse compute unit ID \
                                     for leaf 8000_001e and more than \
                                     256 processors!",
                                    ),
                                }
                            })?;
                        ebx |= compute_unit_id as u32;
                    }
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
