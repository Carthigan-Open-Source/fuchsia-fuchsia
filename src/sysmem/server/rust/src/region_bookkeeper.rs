// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Contiguous region allocator wrapper for `ContiguousPooledMemoryAllocator`.
//!
//! Standalone userspace implementation avoiding kernel allocator/locking dependencies (`kalloc`,
//! `ksync`) in `/bootstrap/sysmem`.
//!
//! Delegates all bookkeeping logic to the Lean 4 formally verified core crate
//! [`sysmem_region_bookkeeper_core`], adapting [`BookkeeperError`] to [`zx::Status`].

use sysmem_region_bookkeeper_core::{BookkeeperError, RegionBookkeeper as CoreRegionBookkeeper};

pub use sysmem_region_bookkeeper_core::Region;

fn map_err(err: BookkeeperError) -> zx::Status {
    match err {
        BookkeeperError::InvalidArgs => zx::Status::INVALID_ARGS,
        BookkeeperError::NotFound => zx::Status::NOT_FOUND,
    }
}

/// Manages disjoint available and allocated byte regions within a contiguous address space.
#[derive(Debug, Default)]
pub struct RegionBookkeeper {
    inner: CoreRegionBookkeeper,
}

impl RegionBookkeeper {
    /// Creates an empty bookkeeper with no available or allocated regions.
    pub fn new() -> Self {
        Self { inner: CoreRegionBookkeeper::new() }
    }

    /// Adds `region` to the available pool, coalescing with immediately adjacent available regions.
    ///
    /// Returns `Err(zx::Status::INVALID_ARGS)` if `region.size == 0`, overflows `u64`, or overlaps
    /// any existing available or allocated region.
    pub fn add_region(&mut self, region: Region) -> Result<(), zx::Status> {
        self.inner.add_region(region).map_err(map_err)
    }

    /// Carves `region` out of the available pool (used for external guard regions).
    ///
    /// Returns `Err(zx::Status::INVALID_ARGS)` if `region` is empty, overflows, or is not
    /// completely contained in an available region.
    pub fn subtract_region(&mut self, region: Region) -> Result<(), zx::Status> {
        self.inner.subtract_region(region).map_err(map_err)
    }

    /// Allocates a region of `size` bytes aligned to `alignment` (must be a power of 2).
    ///
    /// Uses best-fit across available regions, tie-breaking equal-sized free regions by lowest
    /// base address (matching Zircon `RegionAllocator`).
    pub fn get_region(&mut self, size: u64, alignment: u64) -> Result<Region, zx::Status> {
        self.inner.get_region(size, alignment).map_err(map_err)
    }

    /// Returns a previously allocated `region` back to `available`, coalescing adjacent regions.
    pub fn return_region(&mut self, region: Region) {
        self.inner
            .return_region(region)
            .unwrap_or_else(|_| panic!("return_region called with unallocated region {region:?}"));
    }

    /// Visits every available region in ascending base order until `callback` returns `false`.
    pub fn walk_available_regions(&self, mut callback: impl FnMut(Region) -> bool) {
        for &region in self.inner.available_regions() {
            if !callback(region) {
                break;
            }
        }
    }

    /// Number of disjoint available regions.
    pub fn available_region_count(&self) -> usize {
        self.inner.available_region_count()
    }

    /// Number of currently allocated regions.
    pub fn allocated_region_count(&self) -> usize {
        self.inner.allocated_region_count()
    }

    /// Total bytes currently carved out via [`Self::get_region`] or [`Self::subtract_region`].
    pub fn allocated_bytes(&self) -> u64 {
        self.inner.allocated_bytes()
    }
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
