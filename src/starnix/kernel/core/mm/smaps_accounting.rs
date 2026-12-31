// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::memory::MemoryObject;
use crate::mm::{Mapping, MappingFlags, MappingNameRef, MlockShadowProcess, PAGE_SIZE};
use crate::vfs::MemoryRegularNode;
use rustc_hash::FxHashMap;
use starnix_uapi::errors::Errno;
use std::ops::AddAssign;

/// Fractional shift (12 bits, 1/4096-byte precision) used when dividing proportional byte counts
/// across shared mappings so summing many small shared mappings preserves sub-byte remainders
/// before converting to KiB.
pub(in crate::mm) const PSS_FRAC_BITS: u32 = 12;

/// Precision (63 fractional bits) of Zircon's `zx_info_maps_mapping_t` fractional scaled byte
/// fields (`committed_fractional_scaled_bytes` and `populated_fractional_scaled_bytes`).
const ZX_SCALED_FRAC_BITS: u32 = 63;

#[inline]
pub(in crate::mm) fn shifted_pss_to_kb(shifted: u128) -> u64 {
    (shifted >> (10 + PSS_FRAC_BITS)) as u64
}

/// Converts a Zircon `(integral, fractional_63bit)` scaled byte pair to `PSS_FRAC_BITS` fixed
/// point, rounding to nearest and clamping to `max_bytes << PSS_FRAC_BITS`.
#[inline]
fn zx_scaled_to_pss_shifted(integral: usize, fractional_63: u64, max_bytes: usize) -> u128 {
    const SHIFT: u32 = ZX_SCALED_FRAC_BITS - PSS_FRAC_BITS;
    const HALF: u64 = 1u64 << (SHIFT - 1);
    let max_shifted = (max_bytes as u128) << PSS_FRAC_BITS;
    let frac_shifted = (fractional_63.saturating_add(HALF) >> SHIFT) as u128;
    (((integral as u128) << PSS_FRAC_BITS) + frac_shifted).min(max_shifted)
}

/// Byte counts attributed to a Starnix mapping slice from Zircon `ZX_INFO_VMAR_MAPS`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::mm) struct ZxMappingSlice {
    pub committed_bytes: u64,
    pub cow_scaled_shifted: u128,
    pub cow_private_bytes: u64,
    pub swap_bytes: u64,
    pub cow_swap_scaled_shifted: u128,
}

impl ZxMappingSlice {
    /// Extracts byte counts for an intersection slice `[prev_covered .. prev_covered +
    /// intersect_size]` of a Zircon mapping of total size `zx_size`.
    ///
    /// TODO(https://fxbug.dev/419882465): Zircon only reports aggregate counts per Zircon mapping,
    /// so when one Zircon mapping spans multiple Starnix mappings we split its totals across the
    /// intersecting Starnix mappings in proportion to address range, rounded to whole pages so
    /// slices always sum to the exact Zircon total. Because Zircon does not report which pages are
    /// resident at which offsets, a slice may be attributed pages that are actually resident
    /// elsewhere in the same Zircon mapping.
    pub(in crate::mm) fn from_zx_details(
        zx_details: &zx::MappingDetails,
        prev_covered: usize,
        intersect_size: usize,
        zx_size: usize,
    ) -> Self {
        let swap_raw = zx_details.populated_bytes.saturating_sub(zx_details.committed_bytes);
        let committed_shifted = zx_scaled_to_pss_shifted(
            zx_details.committed_scaled_bytes,
            zx_details.committed_fractional_scaled_bytes,
            zx_details.committed_bytes,
        );
        let populated_shifted = zx_scaled_to_pss_shifted(
            zx_details.populated_scaled_bytes,
            zx_details.populated_fractional_scaled_bytes,
            zx_details.populated_bytes,
        );
        let swap_shifted = populated_shifted
            .saturating_sub(committed_shifted)
            .min((swap_raw as u128) << PSS_FRAC_BITS);
        let cow_priv_raw = zx_details.committed_private_bytes.min(zx_details.committed_bytes);

        if zx_size == 0 {
            Self::default()
        } else if prev_covered == 0 && intersect_size == zx_size {
            Self {
                committed_bytes: zx_details.committed_bytes as u64,
                cow_scaled_shifted: committed_shifted,
                cow_private_bytes: cow_priv_raw as u64,
                swap_bytes: swap_raw as u64,
                cow_swap_scaled_shifted: swap_shifted,
            }
        } else {
            let unit = *PAGE_SIZE as usize;
            let prev = prev_covered.min(zx_size);
            let next = prev.saturating_add(intersect_size).min(zx_size);
            let cum_units = |total_units: u64, offset: usize| -> u64 {
                if offset == 0 {
                    0
                } else if offset == zx_size {
                    total_units
                } else {
                    (((total_units as u128 * offset as u128) + (zx_size as u128 / 2))
                        / zx_size as u128) as u64
                }
            };
            let apportion = |total: u128, prev_u: u64, next_u: u64, total_u: u64| -> u128 {
                (total * next_u as u128) / total_u as u128
                    - (total * prev_u as u128) / total_u as u128
            };

            // Apportion total populated (resident + compressed) pages across `[prev, next]` first,
            // then split committed vs. compressed pages within `[pop_prev, pop_next]` so
            // `committed_bytes + swap_bytes <= intersect_size` (`Rss + Swap <= Size`) holds on
            // every slice while all slices still sum to the exact Zircon totals.
            let total_c_units = (zx_details.committed_bytes / unit) as u64;
            let total_s_units = (swap_raw / unit) as u64;
            let total_pop_units = total_c_units + total_s_units;
            let (c_prev_units, c_next_units, s_prev_units, s_next_units) = if total_pop_units == 0 {
                (0, 0, 0, 0)
            } else {
                let pop_prev = cum_units(total_pop_units, prev);
                let pop_next = cum_units(total_pop_units, next);
                let c_prev =
                    ((total_c_units as u128 * pop_prev as u128) / total_pop_units as u128) as u64;
                let c_next =
                    ((total_c_units as u128 * pop_next as u128) / total_pop_units as u128) as u64;
                (c_prev, c_next, pop_prev - c_prev, pop_next - c_next)
            };
            let committed_units = c_next_units - c_prev_units;
            let committed = committed_units * unit as u64;

            let (cow_private_bytes, cow_scaled_shifted) = if committed_units == 0
                || total_c_units == 0
            {
                (0, 0)
            } else {
                let total_priv_units = (cow_priv_raw / unit) as u64;
                let p_prev = ((total_priv_units as u128 * c_prev_units as u128)
                    / total_c_units as u128) as u64;
                let p_next = ((total_priv_units as u128 * c_next_units as u128)
                    / total_c_units as u128) as u64;
                let priv_units = p_next - p_prev;
                let priv_bytes = (priv_units * unit as u64).min(committed);

                // Split `committed_shifted` into the private contribution (1:1 per private page)
                // and the shared remainder, apportioning only the shared remainder across each
                // slice's shared pages so `cow_private_bytes <= cow_scaled <= committed_bytes`
                // holds on every slice and slices still sum to the exact Zircon total.
                let priv_shifted_total = (cow_priv_raw as u128) << PSS_FRAC_BITS;
                let slice_priv_shifted = if total_priv_units == 0 {
                    0
                } else {
                    apportion(
                        committed_shifted.min(priv_shifted_total),
                        p_prev,
                        p_next,
                        total_priv_units,
                    )
                };
                let total_shared_units = total_c_units - total_priv_units;
                let slice_shared_shifted = if total_shared_units == 0 {
                    0
                } else {
                    let shared_shifted_total = committed_shifted.saturating_sub(priv_shifted_total);
                    let shared_prev = c_prev_units - p_prev;
                    let shared_next = c_next_units - p_next;
                    apportion(shared_shifted_total, shared_prev, shared_next, total_shared_units)
                };
                (
                    priv_bytes,
                    (slice_priv_shifted + slice_shared_shifted)
                        .min((committed as u128) << PSS_FRAC_BITS),
                )
            };

            let swap_units = s_next_units - s_prev_units;
            let swap = swap_units * unit as u64;
            let cow_swap_scaled_shifted = if swap_units == 0 || total_s_units == 0 {
                0
            } else {
                apportion(swap_shifted, s_prev_units, s_next_units, total_s_units)
                    .min((swap as u128) << PSS_FRAC_BITS)
            };

            Self {
                committed_bytes: committed,
                cow_scaled_shifted,
                cow_private_bytes,
                swap_bytes: swap,
                cow_swap_scaled_shifted,
            }
        }
    }
}

impl AddAssign for ZxMappingSlice {
    fn add_assign(&mut self, rhs: Self) {
        self.committed_bytes += rhs.committed_bytes;
        self.cow_scaled_shifted += rhs.cow_scaled_shifted;
        self.cow_private_bytes += rhs.cow_private_bytes;
        self.swap_bytes += rhs.swap_bytes;
        self.cow_swap_scaled_shifted += rhs.cow_swap_scaled_shifted;
    }
}

/// Per-mapping proportional, clean/dirty, anonymous, swap, and locked attribution.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(in crate::mm) struct MappingAccounting {
    pub pss_shifted: u128,
    pub pss_dirty_shifted: u128,
    pub shared_clean_bytes: u64,
    pub shared_dirty_bytes: u64,
    pub private_clean_bytes: u64,
    pub private_dirty_bytes: u64,
    pub anonymous_bytes: u64,
    pub swap_pss_shifted: u128,
    pub locked_pss_shifted: u128,
    pub stub_shared_writable_file: bool,
}

/// Classification of a [`Mapping`] used for `/proc/[pid]` resident and proportional accounting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::mm) struct MappingClassification {
    pub flags: MappingFlags,
    pub is_ram_shmem: bool,
    pub private_anonymous: bool,
    pub has_cow_modifications: bool,
}

impl Default for MappingClassification {
    fn default() -> Self {
        Self {
            flags: MappingFlags::empty(),
            is_ram_shmem: false,
            private_anonymous: false,
            has_cow_modifications: false,
        }
    }
}

impl MappingClassification {
    pub(in crate::mm) fn from_mapping(mapping: &Mapping) -> Self {
        let name = mapping.name();
        let private_anonymous = mapping.private_anonymous();
        let is_ram_shmem = match name {
            MappingNameRef::File(file) => {
                file.node().downcast_ops::<MemoryRegularNode>().is_some_and(|node| node.is_shmem())
            }
            MappingNameRef::Ashmem(_) => !private_anonymous,
            _ => false,
        };
        Self {
            flags: mapping.flags(),
            is_ram_shmem,
            private_anonymous,
            has_cow_modifications: mapping.has_cow_modifications(),
        }
    }

    /// Returns whether the backing VMO's address-space `share_count` must be queried.
    ///
    /// Only `private_anonymous` mappings are guaranteed to snapshot on `fork()` (even when
    /// read-only); non-anonymous CoW mappings can share the same backing VMO across address spaces
    /// after `mprotect(PROT_READ)` + `fork()`, so their VMO `share_count` is still queried.
    pub(in crate::mm) fn needs_vmo_share_count(self) -> bool {
        !self.private_anonymous
    }

    pub(in crate::mm) fn is_shmem(self) -> bool {
        self.is_ram_shmem || self.flags.contains(MappingFlags::SHARED | MappingFlags::ANONYMOUS)
    }
}

/// Cached user-space sharing and backing metadata for a VMO (excluding [`MlockShadowProcess`]
/// pins).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::mm) struct VmoShareInfo {
    pub share_count: u64,
    pub is_pager_backed: bool,
}

impl Default for VmoShareInfo {
    fn default() -> Self {
        Self { share_count: 1, is_pager_backed: false }
    }
}

impl MappingAccounting {
    pub(in crate::mm) fn compute(
        slice: ZxMappingSlice,
        vmo_info: VmoShareInfo,
        class: MappingClassification,
    ) -> Self {
        let share_count = vmo_info.share_count.max(1);
        let share_div = share_count as u128;
        let committed = slice.committed_bytes;
        let pss_shifted =
            (slice.cow_scaled_shifted / share_div).min((committed as u128) << PSS_FRAC_BITS);
        let priv_bytes = if share_count > 1 { 0 } else { slice.cow_private_bytes.min(committed) };
        let shared_bytes = committed - priv_bytes;
        let swap_pss_shifted = (slice.cow_swap_scaled_shifted / share_div)
            .min((slice.swap_bytes as u128) << PSS_FRAC_BITS);
        let locked_pss_shifted =
            if class.flags.contains(MappingFlags::LOCKED) { pss_shifted } else { 0 };

        let mut out =
            Self { pss_shifted, swap_pss_shifted, locked_pss_shifted, ..Default::default() };

        if class.private_anonymous || (class.has_cow_modifications && vmo_info.is_pager_backed) {
            // For pager-backed private file mappings, Zircon skips unmodified pages in the visible
            // parent file VMO and reports only Copy-on-Write modified anonymous pages in
            // `committed_bytes`, including pre-fork Copy-on-Write pages shared via a hidden parent.
            out.anonymous_bytes = committed;
            out.pss_dirty_shifted = pss_shifted;
            out.private_dirty_bytes = priv_bytes;
            out.shared_dirty_bytes = shared_bytes;
        } else if class.has_cow_modifications {
            // Non-pager Copy-on-Write children (e.g. tmpfs/memfd or plain-VMO files) include
            // unmodified parent pages in `committed_bytes`, so only pages private to the CoW VMO
            // (`slice.cow_private_bytes`) are known to be anonymous, even when the VMO itself is
            // shared across address spaces (`share_count > 1`).
            //
            // TODO(https://fxbug.dev/322874967): On non-pager VMOs, Zircon implements
            // `SNAPSHOT_AT_LEAST_ON_WRITE` / `SNAPSHOT_MODIFIED` via hidden parents, so:
            // - For `MAP_PRIVATE` `tmpfs`/`memfd` mappings, unmodified pages shared with the VFS
            //   inode's root VMO report `cow_private_bytes == 0` and scaled PSS divided by the
            //   root VMO as an extra owner, and pre-fork CoW pages lose `Anonymous` attribution.
            // - For non-pager, non-shmem `MAP_PRIVATE` regular files, `fork()` on a writable
            //   mapping drops `slice.cow_private_bytes` to 0 so pre-fork dirty CoW pages fall into
            //   `Shared_Clean` with `Anonymous: 0` and `Pss_Dirty: 0`.
            let cow_anon = slice.cow_private_bytes.min(committed);
            out.anonymous_bytes = cow_anon;
            if class.is_shmem() {
                out.pss_dirty_shifted = pss_shifted;
                out.private_dirty_bytes = priv_bytes;
                out.shared_dirty_bytes = shared_bytes;
            } else {
                out.pss_dirty_shifted =
                    (((cow_anon as u128) << PSS_FRAC_BITS) / share_div).min(pss_shifted);
                if share_count > 1 {
                    out.shared_dirty_bytes = cow_anon;
                } else {
                    out.private_dirty_bytes = cow_anon;
                }
                out.shared_clean_bytes = committed - cow_anon;
            }
        } else if class.is_shmem() {
            out.pss_dirty_shifted = pss_shifted;
            out.private_dirty_bytes = priv_bytes;
            out.shared_dirty_bytes = shared_bytes;
        } else {
            out.private_clean_bytes = priv_bytes;
            out.shared_clean_bytes = shared_bytes;
            out.stub_shared_writable_file =
                committed > 0 && class.flags.contains(MappingFlags::SHARED | MappingFlags::WRITE);
        }
        out
    }
}

/// Returns the user address-space `share_count` (`>= 1`) and `is_pager_backed` flag for `memory`,
/// caching per-VMO lookups in `cache` and discounting any mapping held by `shadow_process`.
pub(in crate::mm) fn memory_user_share_count(
    shadow_process: Option<&MlockShadowProcess>,
    memory: &MemoryObject,
    cache: &mut FxHashMap<zx::Koid, VmoShareInfo>,
) -> Result<VmoShareInfo, Errno> {
    if memory.is_clock() {
        return Ok(VmoShareInfo::default());
    }
    let koid = memory.get_koid();
    if let Some(&info) = cache.get(&koid) {
        return Ok(info);
    }
    let vmo_info = memory.info()?;
    let mut share_count = (vmo_info.share_count as u64).max(1);
    // `memory.info()` and `MlockShadowProcess::is_vmo_pinned()` are queried separately, so a
    // concurrent `mlock()` or `munlock()` landing in between can transiently skew `share_count` by
    // 1 for a single `/proc/[pid]` read (for example, an `mlock()` right after `info()` can
    // discount a share that was not yet included). This is acceptable for best-effort `/proc`
    // accounting, but callers must not rely on this helper for exact share counts.
    if share_count > 1 && shadow_process.is_some_and(|sp| sp.is_vmo_pinned(koid)) {
        share_count = share_count.saturating_sub(1).max(1);
    }
    let result = VmoShareInfo {
        share_count,
        is_pager_backed: vmo_info.flags.contains(zx::VmoInfoFlags::PAGER_BACKED),
    };
    let _ = cache.insert(koid, result);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::{DesiredAddress, MappingName, MappingOptions, ProtectionFlags};
    use crate::testing::spawn_kernel_and_run;
    use crate::vfs::{FileMapping, FsNodeInfo, NamespaceNode, OpenAccessCheck, anon_fs, new_memfd};
    use starnix_uapi::auth::FsCred;
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::seal_flags::SealFlags;
    use std::sync::Arc;

    #[::fuchsia::test]
    fn slice_sums_to_total_in_whole_pages() {
        let page_size = *PAGE_SIZE as usize;
        let page_kb = (page_size / 1024) as u64;
        let mut details = zx::MappingDetails::default();
        details.committed_bytes = page_size;
        details.committed_scaled_bytes = page_size / 2;
        details.committed_private_bytes = 0;
        details.populated_bytes = 3 * page_size;
        details.populated_scaled_bytes = (3 * page_size) / 2;

        // Five 1-page slices of a 5-page Zircon mapping must each receive whole-page multiples
        // while summing to the exact Zircon total.
        let mut total = ZxMappingSlice::default();
        let mut sum_rss_kb = 0u64;
        for i in 0..5 {
            let slice =
                ZxMappingSlice::from_zx_details(&details, i * page_size, page_size, 5 * page_size);
            assert_eq!(slice.committed_bytes % page_size as u64, 0);
            assert_eq!(slice.swap_bytes % page_size as u64, 0);
            sum_rss_kb += slice.committed_bytes / 1024;
            total += slice;
        }
        assert_eq!(sum_rss_kb, page_kb);
        assert_eq!(
            total,
            ZxMappingSlice {
                committed_bytes: page_size as u64,
                cow_scaled_shifted: ((page_size / 2) as u128) << PSS_FRAC_BITS,
                cow_private_bytes: 0,
                swap_bytes: (2 * page_size) as u64,
                cow_swap_scaled_shifted: (page_size as u128) << PSS_FRAC_BITS,
            }
        );

        // A 2-page locked slice at the start of a 6-page VMAR with 2 committed pages receives a
        // non-zero whole-page slice rather than rounding down to zero.
        let mut split_locked = zx::MappingDetails::default();
        split_locked.committed_bytes = 2 * page_size;
        split_locked.committed_scaled_bytes = 2 * page_size;
        let locked_slice =
            ZxMappingSlice::from_zx_details(&split_locked, 0, 2 * page_size, 6 * page_size);
        assert_eq!(locked_slice.committed_bytes, page_size as u64);

        // Zero-size Zircon mapping returns zero even when `prev_covered == 0 && intersect_size == 0`.
        assert_eq!(ZxMappingSlice::from_zx_details(&details, 0, 0, 0), ZxMappingSlice::default());
    }

    #[::fuchsia::test]
    fn slice_rss_plus_swap_never_exceeds_slice_size() {
        let page_size = *PAGE_SIZE as usize;

        // 2-page Zircon mapping with 1 committed page + 1 compressed (swapped) page split into
        // two 1-page slices: each slice must satisfy `committed_bytes + swap_bytes <= page_size`.
        let mut two_pages = zx::MappingDetails::default();
        two_pages.committed_bytes = page_size;
        two_pages.committed_scaled_bytes = page_size;
        two_pages.committed_private_bytes = page_size;
        two_pages.populated_bytes = 2 * page_size;
        two_pages.populated_scaled_bytes = 2 * page_size;
        let mut two_sum = ZxMappingSlice::default();
        for i in 0..2 {
            let s = ZxMappingSlice::from_zx_details(
                &two_pages,
                i * page_size,
                page_size,
                2 * page_size,
            );
            assert!(s.committed_bytes + s.swap_bytes <= page_size as u64);
            two_sum += s;
        }
        assert_eq!(
            two_sum,
            ZxMappingSlice::from_zx_details(&two_pages, 0, 2 * page_size, 2 * page_size)
        );

        // 5-page Zircon mapping with 1 committed + 3 compressed pages split into five 1-page
        // slices: no slice may receive both a committed page and a swap page.
        let mut five_pages = zx::MappingDetails::default();
        five_pages.committed_bytes = page_size;
        five_pages.committed_scaled_bytes = page_size / 2;
        five_pages.populated_bytes = 4 * page_size;
        five_pages.populated_scaled_bytes = 2 * page_size;
        let mut five_sum = ZxMappingSlice::default();
        for i in 0..5 {
            let s = ZxMappingSlice::from_zx_details(
                &five_pages,
                i * page_size,
                page_size,
                5 * page_size,
            );
            assert!(s.committed_bytes + s.swap_bytes <= page_size as u64);
            five_sum += s;
        }
        assert_eq!(
            five_sum,
            ZxMappingSlice::from_zx_details(&five_pages, 0, 5 * page_size, 5 * page_size)
        );
    }

    #[::fuchsia::test]
    fn slice_apportions_mixed_private_and_shared_pages() {
        let page_size = *PAGE_SIZE as usize;
        let page_kb = (page_size / 1024) as u64;

        // 2-page Zircon mapping with 1 private page + 1 two-way shared page split into two 1-page
        // slices: the shared slice gets Pss = page/2 and the private slice gets Pss = page (never
        // Pss < Private_Dirty or Pss > Shared / 2).
        let mut mixed = zx::MappingDetails::default();
        mixed.committed_bytes = 2 * page_size;
        mixed.committed_private_bytes = page_size;
        mixed.committed_scaled_bytes = page_size + page_size / 2;

        let s0 = ZxMappingSlice::from_zx_details(&mixed, 0, page_size, 2 * page_size);
        let s1 = ZxMappingSlice::from_zx_details(&mixed, page_size, page_size, 2 * page_size);
        assert_eq!(s0.committed_bytes, page_size as u64);
        assert_eq!(s0.cow_private_bytes, 0);
        assert_eq!(shifted_pss_to_kb(s0.cow_scaled_shifted), page_kb / 2);
        assert_eq!(s1.committed_bytes, page_size as u64);
        assert_eq!(s1.cow_private_bytes, page_size as u64);
        assert_eq!(shifted_pss_to_kb(s1.cow_scaled_shifted), page_kb);
        let mut sum = s0;
        sum += s1;
        assert_eq!(sum, ZxMappingSlice::from_zx_details(&mixed, 0, 2 * page_size, 2 * page_size));

        // All-private Zircon mapping (`total_shared_units == 0`) split into two 1-page slices.
        let mut all_priv = zx::MappingDetails::default();
        all_priv.committed_bytes = 2 * page_size;
        all_priv.committed_private_bytes = 2 * page_size;
        all_priv.committed_scaled_bytes = 2 * page_size;
        for i in 0..2 {
            let s =
                ZxMappingSlice::from_zx_details(&all_priv, i * page_size, page_size, 2 * page_size);
            assert_eq!(s.committed_bytes, page_size as u64);
            assert_eq!(s.cow_private_bytes, page_size as u64);
            assert_eq!(s.cow_scaled_shifted, (page_size as u128) << PSS_FRAC_BITS);
        }
    }

    #[::fuchsia::test]
    fn fractional_scaled_rounding() {
        let page_size = *PAGE_SIZE as usize;
        let page_kb = (page_size / 1024) as u64;
        // Zircon 63-bit fractional scaled bytes (e.g. 3 pages shared 3 ways -> 4095 bytes + ~1.0
        // fractional byte) must round cleanly in `PSS_FRAC_BITS` without losing 1 KiB.
        let mut frac_details = zx::MappingDetails::default();
        frac_details.committed_bytes = 3 * page_size;
        frac_details.committed_scaled_bytes = page_size - 1;
        frac_details.committed_fractional_scaled_bytes = (1u64 << 63) - 2;
        let frac_slice =
            ZxMappingSlice::from_zx_details(&frac_details, 0, 3 * page_size, 3 * page_size);
        assert_eq!(shifted_pss_to_kb(frac_slice.cow_scaled_shifted), page_kb);
    }

    #[::fuchsia::test]
    fn anon_cow_accounting() {
        let page_size = *PAGE_SIZE as usize;
        let page_kb = (page_size / 1024) as u64;
        let slice = ZxMappingSlice {
            committed_bytes: page_size as u64,
            cow_scaled_shifted: ((page_size / 2) as u128) << PSS_FRAC_BITS,
            cow_private_bytes: 0,
            swap_bytes: (2 * page_size) as u64,
            cow_swap_scaled_shifted: (page_size as u128) << PSS_FRAC_BITS,
        };
        let anon_acc = MappingAccounting::compute(
            slice,
            VmoShareInfo::default(),
            MappingClassification {
                flags: MappingFlags::READ | MappingFlags::WRITE | MappingFlags::ANONYMOUS,
                private_anonymous: true,
                ..Default::default()
            },
        );
        assert_eq!(shifted_pss_to_kb(anon_acc.pss_shifted), page_kb / 2);
        assert_eq!(shifted_pss_to_kb(anon_acc.pss_dirty_shifted), page_kb / 2);
        assert_eq!(anon_acc.shared_dirty_bytes, page_size as u64);
        assert_eq!(anon_acc.private_dirty_bytes, 0);
        assert_eq!(shifted_pss_to_kb(anon_acc.swap_pss_shifted), page_kb);
    }

    #[::fuchsia::test]
    fn file_cow_is_dirty_anonymous_and_respects_share_count() {
        let page_size = *PAGE_SIZE as usize;
        let page_kb = (page_size / 1024) as u64;
        let class = MappingClassification {
            flags: MappingFlags::READ | MappingFlags::WRITE,
            has_cow_modifications: true,
            ..Default::default()
        };
        assert!(class.needs_vmo_share_count());

        // Forked pager-backed Copy-on-Write file mappings keep pre-fork dirty CoW pages in
        // `Pss_Dirty`, `Shared_Dirty`, and `Anonymous` rather than misclassifying them as clean.
        let forked_file_cow = MappingAccounting::compute(
            ZxMappingSlice {
                committed_bytes: (4 * page_size) as u64,
                cow_scaled_shifted: (((2 * page_size + page_size / 2) as u128) << PSS_FRAC_BITS),
                cow_private_bytes: page_size as u64,
                ..Default::default()
            },
            VmoShareInfo { share_count: 1, is_pager_backed: true },
            class,
        );
        assert_eq!(shifted_pss_to_kb(forked_file_cow.pss_shifted), 2 * page_kb + page_kb / 2);
        assert_eq!(shifted_pss_to_kb(forked_file_cow.pss_dirty_shifted), 2 * page_kb + page_kb / 2);
        assert_eq!(forked_file_cow.private_dirty_bytes, page_size as u64);
        assert_eq!(forked_file_cow.shared_dirty_bytes, (3 * page_size) as u64);
        assert_eq!(forked_file_cow.anonymous_bytes, (4 * page_size) as u64);

        // A read-only CoW child VMO shared across two address spaces (e.g. mprotect(PROT_READ)
        // followed by fork) must divide scaled PSS by share_count and report Shared_Dirty.
        let shared_ro_cow = MappingAccounting::compute(
            ZxMappingSlice {
                committed_bytes: (2 * page_size) as u64,
                cow_scaled_shifted: ((2 * page_size) as u128) << PSS_FRAC_BITS,
                cow_private_bytes: (2 * page_size) as u64,
                ..Default::default()
            },
            VmoShareInfo { share_count: 2, is_pager_backed: true },
            class,
        );
        assert_eq!(shifted_pss_to_kb(shared_ro_cow.pss_shifted), page_kb);
        assert_eq!(shifted_pss_to_kb(shared_ro_cow.pss_dirty_shifted), page_kb);
        assert_eq!(shared_ro_cow.private_dirty_bytes, 0);
        assert_eq!(shared_ro_cow.shared_dirty_bytes, (2 * page_size) as u64);
        assert_eq!(shared_ro_cow.anonymous_bytes, (2 * page_size) as u64);
    }

    #[::fuchsia::test]
    fn non_pager_cow_preserves_unmodified_pages_and_shared_anon() {
        let page_size = *PAGE_SIZE as usize;
        let page_kb = (page_size / 1024) as u64;

        // Non-pager regular file CoW (e.g. plain-VMO or FUSE-passthrough file): only
        // `cow_private_bytes` is anonymous/dirty; unmodified parent pages remain clean.
        let plain_file_cow = MappingAccounting::compute(
            ZxMappingSlice {
                committed_bytes: (4 * page_size) as u64,
                cow_scaled_shifted: ((page_size as u128) << PSS_FRAC_BITS)
                    + (((3 * page_size) as u128) << PSS_FRAC_BITS) / 2,
                cow_private_bytes: page_size as u64,
                ..Default::default()
            },
            VmoShareInfo { share_count: 1, is_pager_backed: false },
            MappingClassification {
                flags: MappingFlags::READ | MappingFlags::WRITE,
                has_cow_modifications: true,
                ..Default::default()
            },
        );
        assert_eq!(plain_file_cow.anonymous_bytes, page_size as u64);
        assert_eq!(plain_file_cow.private_dirty_bytes, page_size as u64);
        assert_eq!(plain_file_cow.shared_dirty_bytes, 0);
        assert_eq!(plain_file_cow.shared_clean_bytes, (3 * page_size) as u64);
        assert_eq!(shifted_pss_to_kb(plain_file_cow.pss_dirty_shifted), page_kb);

        // Shared (`share_count == 2`) non-pager shmem CoW (e.g. `mprotect(PROT_READ)` + `fork()`):
        // `Anonymous` still reflects VMO-private CoW pages even though `Private_Dirty` is 0.
        let shared_shmem_cow = MappingAccounting::compute(
            ZxMappingSlice {
                committed_bytes: (4 * page_size) as u64,
                cow_scaled_shifted: ((page_size as u128) << PSS_FRAC_BITS)
                    + (((3 * page_size) as u128) << PSS_FRAC_BITS) / 2,
                cow_private_bytes: page_size as u64,
                ..Default::default()
            },
            VmoShareInfo { share_count: 2, is_pager_backed: false },
            MappingClassification {
                flags: MappingFlags::READ,
                is_ram_shmem: true,
                has_cow_modifications: true,
                ..Default::default()
            },
        );
        assert_eq!(shared_shmem_cow.anonymous_bytes, page_size as u64);
        assert_eq!(shared_shmem_cow.private_dirty_bytes, 0);
        assert_eq!(shared_shmem_cow.shared_dirty_bytes, (4 * page_size) as u64);
    }

    #[::fuchsia::test]
    fn shared_writable_file_and_non_anon_device_mapping_are_clean() {
        let page_size = *PAGE_SIZE as usize;
        let page_kb = (page_size / 1024) as u64;
        // `MAP_SHARED | PROT_WRITE` mappings of regular files or non-anonymous device mappings
        // (lacking `MappingFlags::ANONYMOUS`) are not shmem; they remain clean and flag the stub.
        let class = MappingClassification {
            flags: MappingFlags::READ | MappingFlags::WRITE | MappingFlags::SHARED,
            ..Default::default()
        };
        assert!(!class.is_shmem());

        let shared_writable_file = MappingAccounting::compute(
            ZxMappingSlice {
                committed_bytes: (2 * page_size) as u64,
                cow_scaled_shifted: ((2 * page_size) as u128) << PSS_FRAC_BITS,
                cow_private_bytes: (2 * page_size) as u64,
                ..Default::default()
            },
            VmoShareInfo { share_count: 2, is_pager_backed: true },
            class,
        );
        assert_eq!(shifted_pss_to_kb(shared_writable_file.pss_shifted), page_kb);
        assert_eq!(shifted_pss_to_kb(shared_writable_file.pss_dirty_shifted), 0);
        assert_eq!(shared_writable_file.shared_clean_bytes, (2 * page_size) as u64);
        assert!(shared_writable_file.stub_shared_writable_file);

        // `MAP_SHARED | MAP_ANONYMOUS` mappings are classified as shmem.
        let shared_anon = MappingClassification {
            flags: MappingFlags::READ
                | MappingFlags::WRITE
                | MappingFlags::SHARED
                | MappingFlags::ANONYMOUS,
            ..Default::default()
        };
        assert!(shared_anon.is_shmem());
    }

    #[::fuchsia::test]
    async fn memory_user_share_count_discounts_mlock_shadow_pins() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let page_size = *PAGE_SIZE as usize;
            let vmo = zx::Vmo::create(2 * page_size as u64).expect("vmo");
            let mem = Arc::new(MemoryObject::from(vmo));
            let raw_vmo = mem.as_vmo().expect("as_vmo");

            let _addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    Arc::clone(&mem),
                    0,
                    2 * page_size,
                    ProtectionFlags::READ | ProtectionFlags::WRITE,
                    MappingOptions::SHARED,
                    MappingName::None,
                )
                .expect("map_memory");

            let shadow = MlockShadowProcess::get_or_try_init(current_task.kernel())
                .expect("get_or_try_init");
            let pin1 = shadow.pin_pages(raw_vmo, 0, page_size).expect("pin1");
            assert_eq!(mem.info().expect("info").share_count, 2);

            {
                // Exercise LockDep ordering under `mm.state.read()`.
                let _state = mm.state.read();
                let peeked = MlockShadowProcess::peek(current_task.kernel());
                let mut cache = FxHashMap::default();
                let info = memory_user_share_count(peeked.as_deref(), &mem, &mut cache)
                    .expect("share_count");
                assert_eq!(info.share_count, 1);
            }

            // A second pin in the same shadow process still adds only one address space.
            let pin2 = pin1.pin_in_same_vmar(raw_vmo, page_size as u64, page_size).expect("pin2");
            assert_eq!(mem.info().expect("info").share_count, 2);
            {
                let _state = mm.state.read();
                let mut cache = FxHashMap::default();
                let info =
                    memory_user_share_count(Some(&shadow), &mem, &mut cache).expect("share_count");
                assert_eq!(info.share_count, 1);
            }

            drop(pin1);
            drop(pin2);
            assert_eq!(mem.info().expect("info").share_count, 1);
            let mut cache = FxHashMap::default();
            let info =
                memory_user_share_count(Some(&shadow), &mem, &mut cache).expect("share_count");
            assert_eq!(info.share_count, 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn from_memory_node_is_not_classified_as_shmem() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();

            // A `MemoryRegularNode::from_memory` node (such as `/sys/fs/selinux/status`) is not
            // shmem, so both `MAP_PRIVATE` and `MAP_SHARED` mappings must report `!is_ram_shmem`,
            // `!is_shmem()`, and clean accounting.
            let ro_mem = Arc::new(MemoryObject::from(zx::Vmo::create(page_size as u64).unwrap()));
            let ro_node = anon_fs(current_task.kernel()).create_node_and_allocate_node_id(
                MemoryRegularNode::from_memory(ro_mem.clone()),
                FsNodeInfo::new(mode!(IFREG, 0o444), FsCred::root()),
            );
            let ro_file = NamespaceNode::new_anonymous_unrooted(current_task, ro_node)
                .open(current_task, OpenAccessCheck::skip(OpenFlags::RDONLY))
                .expect("open ro_node");
            let ro_file_mapping = FileMapping::new(ro_file, None).expect("ro_file_mapping");
            let ro_priv_addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    ro_mem.clone(),
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::empty(),
                    MappingName::File(ro_file_mapping.clone()),
                )
                .expect("map ro_mem private");
            let ro_shared_addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    ro_mem,
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                    MappingName::File(ro_file_mapping),
                )
                .expect("map ro_mem shared");

            // By contrast, a `memfd` `MemoryRegularNode` reports `is_ram_shmem` and `is_shmem()`.
            let memfd = new_memfd(
                current_task,
                "shmem_classification".into(),
                SealFlags::empty(),
                OpenFlags::RDWR,
            )
            .expect("new_memfd");
            let shmem_mem =
                Arc::new(MemoryObject::from(zx::Vmo::create(page_size as u64).unwrap()));
            let shmem_file_mapping = FileMapping::new(memfd, None).expect("shmem_file_mapping");
            let shmem_addr = mm
                .map_memory(
                    DesiredAddress::Any,
                    shmem_mem,
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::empty(),
                    MappingName::File(shmem_file_mapping),
                )
                .expect("map shmem");

            let slice = ZxMappingSlice {
                committed_bytes: page_size as u64,
                cow_scaled_shifted: (page_size as u128) << PSS_FRAC_BITS,
                cow_private_bytes: page_size as u64,
                ..Default::default()
            };

            let state = mm.state.read();
            for addr in [ro_priv_addr, ro_shared_addr] {
                let (_, ro_mapping) = state.mappings.get(addr).expect("ro mapping present");
                let ro_class = MappingClassification::from_mapping(ro_mapping);
                assert!(!ro_class.is_ram_shmem);
                assert!(!ro_class.is_shmem());
                let acc = MappingAccounting::compute(slice, VmoShareInfo::default(), ro_class);
                assert_eq!(acc.pss_dirty_shifted, 0);
                assert_eq!(acc.private_dirty_bytes, 0);
                assert_eq!(acc.shared_dirty_bytes, 0);
                assert_eq!(acc.private_clean_bytes + acc.shared_clean_bytes, slice.committed_bytes);
            }

            let (_, shmem_mapping) = state.mappings.get(shmem_addr).expect("shmem mapping present");
            let shmem_class = MappingClassification::from_mapping(shmem_mapping);
            assert!(shmem_class.is_ram_shmem);
            assert!(shmem_class.is_shmem());
        })
        .await;
    }
}
