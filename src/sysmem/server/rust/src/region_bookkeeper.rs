// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Single-threaded `BTreeMap`/`BTreeSet`-backed contiguous region allocator for
//! `ContiguousPooledMemoryAllocator`.
//!
//! Standalone userspace implementation avoiding kernel allocator/locking dependencies (`kalloc`,
//! `ksync`) in `/bootstrap/sysmem`.
//!
//! Allocation policy: `O(log F)` best-fit with power-of-2 alignment, tie-breaking equal-sized free
//! regions by lowest base address (matching Zircon `RegionAllocator`).

use crate::utils::check_round_up_u64;
use std::collections::{BTreeMap, BTreeSet};

/// Half-open byte region `[base, base + size)`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Region {
    pub base: u64,
    pub size: u64,
}

impl Region {
    /// Returns the exclusive end offset `base + size`.
    pub const fn end(&self) -> u64 {
        self.base + self.size
    }

    /// Returns the intersection of `a` and `b` if they share at least one byte, or `None`.
    pub fn intersect(a: Region, b: Region) -> Option<Region> {
        let base = a.base.max(b.base);
        let end = a.end().min(b.end());
        if end <= base { None } else { Some(Region { base, size: end - base }) }
    }
}

/// Manages disjoint available and allocated byte regions within a contiguous address space.
///
/// Invariants:
/// * `available` holds non-empty, disjoint, maximally coalesced regions (`base -> size`): no two
///   entries overlap or touch (`prev.base + prev.size < next.base`).
/// * `by_size` indexes the exact same set of available regions ordered by `(size, base)`.
/// * `allocated` holds non-empty, disjoint regions (`base -> size`) disjoint from `available`,
///   with `allocated_bytes` tracking all bytes carved out via `subtract_region` or `get_region`.
#[derive(Debug, Default)]
pub struct RegionBookkeeper {
    available: BTreeMap<u64, u64>,
    by_size: BTreeSet<(u64, u64)>,
    allocated: BTreeMap<u64, u64>,
    allocated_bytes: u64,
}

impl RegionBookkeeper {
    /// Creates an empty bookkeeper with no available or allocated regions.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `region` to the available pool, coalescing with immediately adjacent available regions.
    ///
    /// Returns `Err(zx::Status::INVALID_ARGS)` if `region.size == 0`, overflows `u64`, or overlaps
    /// any existing available or allocated region.
    pub fn add_region(&mut self, region: Region) -> Result<(), zx::Status> {
        if region.size == 0 {
            return Err(zx::Status::INVALID_ARGS);
        }
        let end = region.base.checked_add(region.size).ok_or(zx::Status::INVALID_ARGS)?;
        if has_overlap(&self.available, region.base, end)
            || has_overlap(&self.allocated, region.base, end)
        {
            return Err(zx::Status::INVALID_ARGS);
        }
        self.insert_and_coalesce_available(region.base, end);
        Ok(())
    }

    /// Carves `region` out of the available pool (used for external guard regions).
    ///
    /// Returns `Err(zx::Status::INVALID_ARGS)` if `region` is empty, overflows, or is not
    /// completely contained in an available region.
    pub fn subtract_region(&mut self, region: Region) -> Result<(), zx::Status> {
        if region.size == 0 {
            return Err(zx::Status::INVALID_ARGS);
        }
        let end = region.base.checked_add(region.size).ok_or(zx::Status::INVALID_ARGS)?;
        let Some((&avail_base, &avail_size)) = self.available.range(..=region.base).next_back()
        else {
            return Err(zx::Status::INVALID_ARGS);
        };
        let avail_end = avail_base + avail_size;
        if avail_end < end {
            return Err(zx::Status::INVALID_ARGS);
        }

        self.remove_available(avail_base);
        if region.base > avail_base {
            self.insert_available(avail_base, region.base - avail_base);
        }
        if end < avail_end {
            self.insert_available(end, avail_end - end);
        }
        self.allocated_bytes += region.size;
        Ok(())
    }

    /// Allocates a region of `size` bytes aligned to `alignment` (must be a power of 2).
    ///
    /// Uses `O(log F)` best-fit across `by_size`, tie-breaking equal-sized free regions by lowest
    /// base address.
    pub fn get_region(&mut self, size: u64, alignment: u64) -> Result<Region, zx::Status> {
        if size == 0 || !alignment.is_power_of_two() {
            return Err(zx::Status::INVALID_ARGS);
        }

        let mut chosen: Option<(u64, u64, u64)> = None;
        for &(avail_size, avail_base) in self.by_size.range((size, 0)..) {
            let avail_end = avail_base + avail_size;
            let Some(aligned_base) = check_round_up_u64(avail_base, alignment) else {
                continue;
            };
            let Some(alloc_end) = aligned_base.checked_add(size) else {
                continue;
            };
            if alloc_end <= avail_end {
                chosen = Some((avail_base, avail_size, aligned_base));
                break;
            }
        }

        let Some((avail_base, avail_size, aligned_base)) = chosen else {
            return Err(zx::Status::NOT_FOUND);
        };
        let avail_end = avail_base + avail_size;
        let alloc_end = aligned_base + size;

        self.remove_available(avail_base);
        if aligned_base > avail_base {
            self.insert_available(avail_base, aligned_base - avail_base);
        }
        if alloc_end < avail_end {
            self.insert_available(alloc_end, avail_end - alloc_end);
        }

        let prev = self.allocated.insert(aligned_base, size);
        debug_assert!(prev.is_none());
        self.allocated_bytes += size;
        Ok(Region { base: aligned_base, size })
    }

    /// Returns a previously allocated `region` back to `available`, coalescing adjacent regions.
    pub fn return_region(&mut self, region: Region) {
        let removed = self.allocated.remove(&region.base);
        assert_eq!(
            removed,
            Some(region.size),
            "return_region called with unallocated region {region:?}"
        );
        self.allocated_bytes -= region.size;
        self.insert_and_coalesce_available(region.base, region.end());
    }

    /// Visits every available region in ascending base order until `callback` returns `false`.
    pub fn walk_available_regions(&self, mut callback: impl FnMut(Region) -> bool) {
        for (&base, &size) in &self.available {
            if !callback(Region { base, size }) {
                break;
            }
        }
    }

    /// Number of disjoint available regions.
    pub fn available_region_count(&self) -> usize {
        self.available.len()
    }

    /// Number of currently allocated regions.
    pub fn allocated_region_count(&self) -> usize {
        self.allocated.len()
    }

    /// Total bytes currently carved out via [`Self::get_region`] or [`Self::subtract_region`].
    pub fn allocated_bytes(&self) -> u64 {
        self.allocated_bytes
    }

    fn insert_available(&mut self, base: u64, size: u64) {
        debug_assert!(size > 0);
        let prev = self.available.insert(base, size);
        debug_assert!(prev.is_none());
        let inserted = self.by_size.insert((size, base));
        debug_assert!(inserted);
        debug_assert_eq!(self.available.len(), self.by_size.len());
    }

    fn remove_available(&mut self, base: u64) -> u64 {
        let size = self.available.remove(&base).expect("available region must exist");
        let removed = self.by_size.remove(&(size, base));
        debug_assert!(removed);
        debug_assert_eq!(self.available.len(), self.by_size.len());
        size
    }

    fn insert_and_coalesce_available(&mut self, mut base: u64, mut end: u64) {
        if let Some((&prev_base, &prev_size)) = self.available.range(..base).next_back()
            && prev_base + prev_size == base
        {
            self.remove_available(prev_base);
            base = prev_base;
        }
        if let Some((&next_base, &next_size)) = self.available.range(end..).next()
            && next_base == end
        {
            self.remove_available(next_base);
            end = next_base + next_size;
        }
        self.insert_available(base, end - base);
    }
}

fn has_overlap(map: &BTreeMap<u64, u64>, base: u64, end: u64) -> bool {
    if let Some((&prev_base, &prev_size)) = map.range(..base).next_back()
        && prev_base + prev_size > base
    {
        return true;
    }
    if let Some((&next_base, _)) = map.range(base..).next()
        && next_base < end
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn sequential_allocate_fragment_and_coalesce() {
        let mut bk = RegionBookkeeper::new();
        bk.add_region(Region { base: 0, size: 16384 }).unwrap();

        let r0 = bk.get_region(4096, 4096).unwrap();
        let r1 = bk.get_region(4096, 4096).unwrap();
        let r2 = bk.get_region(4096, 4096).unwrap();
        let r3 = bk.get_region(4096, 4096).unwrap();
        assert_eq!(r0, Region { base: 0, size: 4096 });
        assert_eq!(r1, Region { base: 4096, size: 4096 });
        assert_eq!(r2, Region { base: 8192, size: 4096 });
        assert_eq!(r3, Region { base: 12288, size: 4096 });
        assert_eq!(bk.get_region(4096, 4096), Err(zx::Status::NOT_FOUND));

        // Free alternating regions: fragmented so 8192 cannot fit.
        bk.return_region(r0);
        bk.return_region(r2);
        assert_eq!(bk.available_region_count(), 2);
        assert_eq!(bk.get_region(8192, 4096), Err(zx::Status::NOT_FOUND));

        // Free r1 between r0 and r2 -> coalesces into [0, 12288).
        bk.return_region(r1);
        assert_eq!(bk.available_region_count(), 1);
        let big = bk.get_region(12288, 4096).unwrap();
        assert_eq!(big, Region { base: 0, size: 12288 });

        bk.return_region(big);
        bk.return_region(r3);
        assert_eq!(bk.available_region_count(), 1);
        assert_eq!(bk.allocated_region_count(), 0);
    }

    #[fuchsia::test]
    fn alignment_and_subtract_region() {
        let mut bk = RegionBookkeeper::new();
        bk.add_region(Region { base: 0, size: 4 * 1024 * 1024 }).unwrap();

        // Carve out external guard regions at beginning and end.
        bk.subtract_region(Region { base: 0, size: 4096 }).unwrap();
        bk.subtract_region(Region { base: 4 * 1024 * 1024 - 4096, size: 4096 }).unwrap();

        let aligned = bk.get_region(4096, 1024 * 1024).unwrap();
        assert_eq!(aligned.base, 1024 * 1024);
        assert_eq!(aligned.size, 4096);
        // Leading [4096, 1MiB) and trailing [1MiB+4096, 4MiB-4096) remain available.
        assert_eq!(bk.available_region_count(), 2);

        bk.return_region(aligned);
        assert_eq!(bk.available_region_count(), 1);
        assert_eq!(bk.allocated_bytes(), 2 * 4096);
    }

    #[fuchsia::test]
    fn best_fit_prefers_smaller_region_and_lowest_base_on_tie() {
        let mut bk = RegionBookkeeper::new();
        // Total pool: 8 pages = 32768 bytes.
        bk.add_region(Region { base: 0, size: 8 * 4096 }).unwrap();

        // Lay out:
        // - r_large:  3 pages at [0, 12288)
        // - pin_a:    1 page  at [12288, 16384) (kept allocated as separator)
        // - r_tight1: 1 page  at [16384, 20480)
        // - pin_b:    1 page  at [20480, 24576) (kept allocated as separator)
        // - r_tight2: 1 page  at [24576, 28672)
        // - pin_c:    1 page  at [28672, 32768) (kept allocated as separator)
        let r_large = bk.get_region(3 * 4096, 4096).unwrap();
        let pin_a = bk.get_region(4096, 4096).unwrap();
        let r_tight1 = bk.get_region(4096, 4096).unwrap();
        let pin_b = bk.get_region(4096, 4096).unwrap();
        let r_tight2 = bk.get_region(4096, 4096).unwrap();
        let pin_c = bk.get_region(4096, 4096).unwrap();
        assert_eq!(bk.allocated_bytes(), 8 * 4096);

        // Free the 3-page region at base 0 and both 1-page regions at higher addresses.
        bk.return_region(r_large);
        bk.return_region(r_tight1);
        bk.return_region(r_tight2);
        assert_eq!(bk.available_region_count(), 3);
        assert_eq!(bk.allocated_bytes(), 3 * 4096);

        // Requesting 1 page must select `r_tight1` (best-fit 4096 over 12288 at base 0, and lowest
        // base 16384 over 24576 on the size tie), preserving the 3-page hole at base 0 intact!
        let first_1p = bk.get_region(4096, 4096).unwrap();
        assert_eq!(first_1p, r_tight1);

        let second_1p = bk.get_region(4096, 4096).unwrap();
        assert_eq!(second_1p, r_tight2);

        // The 3-page hole at base 0 is still completely unfragmented and satisfies a 3-page alloc.
        let full_3p = bk.get_region(3 * 4096, 4096).unwrap();
        assert_eq!(full_3p, r_large);
        assert_eq!(bk.allocated_bytes(), 8 * 4096);

        for r in [pin_a, pin_b, pin_c, first_1p, second_1p, full_3p] {
            bk.return_region(r);
        }
        assert_eq!(bk.allocated_bytes(), 0);
        assert_eq!(bk.available_region_count(), 1);
    }
}
