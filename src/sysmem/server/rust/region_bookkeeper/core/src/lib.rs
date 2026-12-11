// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Pure-safe-Rust core for sysmem's contiguous region allocator (`RegionBookkeeper`).
//!
//! Designed for formal verification in Lean 4 via Charon + Aeneas: `#![no_std]` + `alloc`,
//! `#![forbid(unsafe_code)]`, panic-free on all valid inputs, and backed by sorted `Vec<Region>`
//! tables rather than `BTreeMap`/`BTreeSet`.
//!
//! Allocation policy: best-fit with power-of-2 alignment, tie-breaking equal-sized free regions
//! by lowest base address (matching Zircon `RegionAllocator`).

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;

/// Error returned by [`RegionBookkeeper`] operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum BookkeeperError {
    /// Invalid arguments (empty region, `u64` overflow, overlap, non-power-of-two alignment, or
    /// region not found in the required set).
    InvalidArgs,
    /// No available region can satisfy the requested size and alignment.
    NotFound,
}

/// Half-open byte region `[base, base + size)`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Region {
    pub base: u64,
    pub size: u64,
}

/// Returns `true` iff `x` is a power of two (`x > 0` and `(x & (x - 1)) == 0`).
pub const fn is_power_of_two_u64(x: u64) -> bool {
    x != 0 && (x & (x - 1)) == 0
}

/// Rounds `val` up to a multiple of `multiple`, returning `None` if `multiple == 0` or on `u64`
/// overflow.
pub const fn check_round_up_u64(val: u64, multiple: u64) -> Option<u64> {
    if multiple == 0 {
        return None;
    }
    let rem = val % multiple;
    if rem == 0 {
        Some(val)
    } else {
        let delta = multiple - rem;
        if val > u64::MAX - delta { None } else { Some(val + delta) }
    }
}

/// Checked `a + b` returning `None` on `u64` overflow.
pub const fn checked_add_u64(a: u64, b: u64) -> Option<u64> {
    if a > u64::MAX - b { None } else { Some(a + b) }
}

impl Region {
    /// Returns the exclusive end offset `base + size`.
    ///
    /// # Panics
    ///
    /// Panics on `u64` overflow in overflow-checked builds; callers with untrusted inputs should
    /// use [`Self::checked_end`].
    pub const fn end(&self) -> u64 {
        self.base + self.size
    }

    /// Returns the exclusive end offset `base + size` if it does not overflow `u64`.
    pub const fn checked_end(&self) -> Option<u64> {
        checked_add_u64(self.base, self.size)
    }

    /// Returns the intersection of `a` and `b` if they share at least one byte and neither
    /// overflows `u64`, or `None`.
    pub const fn intersect(a: Region, b: Region) -> Option<Region> {
        let a_end = match checked_add_u64(a.base, a.size) {
            Some(e) => e,
            None => return None,
        };
        let b_end = match checked_add_u64(b.base, b.size) {
            Some(e) => e,
            None => return None,
        };
        let base = if a.base >= b.base { a.base } else { b.base };
        let end = if a_end <= b_end { a_end } else { b_end };
        if end <= base { None } else { Some(Region { base, size: end - base }) }
    }
}

/// Inserts `val` at index `idx` (`idx <= v.len()`) preserving order of all other elements.
fn vec_insert_at(v: &mut Vec<Region>, idx: usize, val: Region) {
    v.push(val);
    let mut i = v.len() - 1;
    while i > idx {
        v[i] = v[i - 1];
        i -= 1;
    }
    v[idx] = val;
}

/// Removes and returns the element at index `idx` (`idx < v.len()`) preserving order.
fn vec_remove_at(v: &mut Vec<Region>, idx: usize) -> Region {
    let removed = v[idx];
    let last = v.len() - 1;
    let mut i = idx;
    while i < last {
        v[i] = v[i + 1];
        i += 1;
    }
    v.resize(last, removed);
    removed
}

/// Returns the first index `i` in sorted `v` where `v[i].base >= base` (or `v.len()`).
fn lower_bound_base(v: &[Region], base: u64) -> usize {
    let mut i = 0;
    while i < v.len() {
        if v[i].base >= base {
            return i;
        }
        i += 1;
    }
    v.len()
}

/// Returns `true` iff any region in sorted, non-overlapping `v` overlaps `[base, end)`.
fn has_overlap(v: &[Region], base: u64, end: u64) -> bool {
    let mut i = 0;
    while i < v.len() {
        let r = v[i];
        if r.base >= end {
            return false;
        }
        let r_end = r.base + r.size;
        if base < r_end {
            return true;
        }
        i += 1;
    }
    false
}

/// Candidate best-fit allocation found while scanning `available`.
#[derive(Copy, Clone)]
struct BestFit {
    idx: usize,
    avail_size: u64,
    aligned_base: u64,
}

/// Checks if `avail` can accommodate `size` bytes aligned to `alignment`, returning the aligned
/// base if so.
fn fit_in_region(avail: Region, size: u64, alignment: u64) -> Option<u64> {
    if avail.size < size {
        return None;
    }
    let avail_end = avail.base + avail.size;
    let aligned_base = match check_round_up_u64(avail.base, alignment) {
        Some(b) => b,
        None => return None,
    };
    let alloc_end = match checked_add_u64(aligned_base, size) {
        Some(e) => e,
        None => return None,
    };
    if alloc_end <= avail_end { Some(aligned_base) } else { None }
}

/// Scans `available` (sorted by ascending `base`) for the best-fit region accommodating `size`
/// bytes aligned to `alignment`, tie-breaking equal-sized regions by lowest `base`.
///
/// Returns `Some((index, aligned_base))` if a suitable region exists.
fn find_best_fit(available: &[Region], size: u64, alignment: u64) -> Option<(usize, u64)> {
    let mut best: Option<BestFit> = None;
    let mut i = 0;
    while i < available.len() {
        let avail = available[i];
        if let Some(aligned_base) = fit_in_region(avail, size, alignment) {
            let take = match best {
                None => true,
                Some(cur) => avail.size < cur.avail_size,
            };
            if take {
                best = Some(BestFit { idx: i, avail_size: avail.size, aligned_base });
            }
        }
        i += 1;
    }
    match best {
        Some(b) => Some((b.idx, b.aligned_base)),
        None => None,
    }
}

/// Manages disjoint available and allocated byte regions within a contiguous address space.
///
/// Invariants:
/// * `available` holds non-empty, non-overflowing, disjoint, maximally coalesced regions sorted
///   by `base`: `available[i].base + available[i].size < available[i + 1].base`.
/// * `allocated` holds non-empty, non-overflowing, disjoint regions sorted by `base`:
///   `allocated[i].base + allocated[i].size <= allocated[i + 1].base`.
/// * Every region in `available` is disjoint from every region in `allocated`.
/// * `allocated_bytes` tracks total bytes carved out via `subtract_region` or `get_region`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionBookkeeper {
    available: Vec<Region>,
    allocated: Vec<Region>,
    allocated_bytes: u64,
}

impl Default for RegionBookkeeper {
    fn default() -> Self {
        Self::new()
    }
}

impl RegionBookkeeper {
    /// Creates an empty bookkeeper with no available or allocated regions.
    pub fn new() -> Self {
        Self { available: Vec::new(), allocated: Vec::new(), allocated_bytes: 0 }
    }

    /// Returns the sorted slice of disjoint, maximally coalesced available regions.
    pub fn available_regions(&self) -> &[Region] {
        &self.available
    }

    /// Returns the sorted slice of currently allocated regions.
    pub fn allocated_regions(&self) -> &[Region] {
        &self.allocated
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

    /// Adds `region` to the available pool, coalescing with immediately adjacent available regions.
    ///
    /// Returns `Err(BookkeeperError::InvalidArgs)` if `region.size == 0`, overflows `u64`, or
    /// overlaps any existing available or allocated region.
    pub fn add_region(&mut self, region: Region) -> Result<(), BookkeeperError> {
        if region.size == 0 {
            return Err(BookkeeperError::InvalidArgs);
        }
        let end = match checked_add_u64(region.base, region.size) {
            Some(e) => e,
            None => return Err(BookkeeperError::InvalidArgs),
        };
        if has_overlap(&self.available, region.base, end)
            || has_overlap(&self.allocated, region.base, end)
        {
            return Err(BookkeeperError::InvalidArgs);
        }
        self.insert_and_coalesce_available(region.base, end);
        Ok(())
    }

    /// Carves `region` out of the available pool (used for external guard regions).
    ///
    /// Returns `Err(BookkeeperError::InvalidArgs)` if `region` is empty, overflows `u64`, is not
    /// completely contained in an available region, or would overflow `allocated_bytes`.
    pub fn subtract_region(&mut self, region: Region) -> Result<(), BookkeeperError> {
        if region.size == 0 {
            return Err(BookkeeperError::InvalidArgs);
        }
        let end = match checked_add_u64(region.base, region.size) {
            Some(e) => e,
            None => return Err(BookkeeperError::InvalidArgs),
        };
        let new_alloc_bytes = match checked_add_u64(self.allocated_bytes, region.size) {
            Some(b) => b,
            None => return Err(BookkeeperError::InvalidArgs),
        };

        let mut found: Option<usize> = None;
        let mut i = 0;
        while i < self.available.len() {
            let r = self.available[i];
            if r.base > region.base {
                break;
            }
            let r_end = r.base + r.size;
            if end <= r_end {
                found = Some(i);
                break;
            }
            i += 1;
        }
        let idx = match found {
            Some(idx) => idx,
            None => return Err(BookkeeperError::InvalidArgs),
        };

        let avail = self.available[idx];
        let avail_end = avail.base + avail.size;
        let has_left = region.base > avail.base;
        let has_right = end < avail_end;
        if has_left && has_right {
            self.available[idx] = Region { base: avail.base, size: region.base - avail.base };
            vec_insert_at(
                &mut self.available,
                idx + 1,
                Region { base: end, size: avail_end - end },
            );
        } else if has_left {
            self.available[idx] = Region { base: avail.base, size: region.base - avail.base };
        } else if has_right {
            self.available[idx] = Region { base: end, size: avail_end - end };
        } else {
            let _ = vec_remove_at(&mut self.available, idx);
        }
        self.allocated_bytes = new_alloc_bytes;
        Ok(())
    }

    /// Allocates a region of `size` bytes aligned to `alignment` (must be a power of 2).
    ///
    /// Uses best-fit across available regions, tie-breaking equal-sized free regions by lowest
    /// base address.
    pub fn get_region(&mut self, size: u64, alignment: u64) -> Result<Region, BookkeeperError> {
        if size == 0 || !is_power_of_two_u64(alignment) {
            return Err(BookkeeperError::InvalidArgs);
        }
        let new_alloc_bytes = match checked_add_u64(self.allocated_bytes, size) {
            Some(b) => b,
            None => return Err(BookkeeperError::NotFound),
        };

        let (best_idx, best_aligned_base) = match find_best_fit(&self.available, size, alignment) {
            Some(pair) => pair,
            None => return Err(BookkeeperError::NotFound),
        };

        let avail = self.available[best_idx];
        let avail_end = avail.base + avail.size;
        let alloc_end = best_aligned_base + size;
        let has_left = best_aligned_base > avail.base;
        let has_right = alloc_end < avail_end;
        if has_left && has_right {
            self.available[best_idx] =
                Region { base: avail.base, size: best_aligned_base - avail.base };
            vec_insert_at(
                &mut self.available,
                best_idx + 1,
                Region { base: alloc_end, size: avail_end - alloc_end },
            );
        } else if has_left {
            self.available[best_idx] =
                Region { base: avail.base, size: best_aligned_base - avail.base };
        } else if has_right {
            self.available[best_idx] = Region { base: alloc_end, size: avail_end - alloc_end };
        } else {
            let _ = vec_remove_at(&mut self.available, best_idx);
        }

        let alloc_region = Region { base: best_aligned_base, size };
        let alloc_idx = lower_bound_base(&self.allocated, best_aligned_base);
        vec_insert_at(&mut self.allocated, alloc_idx, alloc_region);
        self.allocated_bytes = new_alloc_bytes;
        Ok(alloc_region)
    }

    /// Returns a previously allocated `region` back to `available`, coalescing adjacent regions.
    ///
    /// Returns `Err(BookkeeperError::InvalidArgs)` if `region` is not currently allocated.
    pub fn return_region(&mut self, region: Region) -> Result<(), BookkeeperError> {
        let mut found: Option<usize> = None;
        let mut i = 0;
        while i < self.allocated.len() {
            let r = self.allocated[i];
            if r.base > region.base {
                break;
            }
            if r.base == region.base && r.size == region.size {
                found = Some(i);
                break;
            }
            i += 1;
        }
        let idx = match found {
            Some(idx) => idx,
            None => return Err(BookkeeperError::InvalidArgs),
        };
        if self.allocated_bytes < region.size {
            return Err(BookkeeperError::InvalidArgs);
        }
        let removed = vec_remove_at(&mut self.allocated, idx);
        let end = removed.base + removed.size;
        self.allocated_bytes -= removed.size;
        self.insert_and_coalesce_available(removed.base, end);
        Ok(())
    }

    /// Inserts `[base, end)` (disjoint from all existing available regions, `base < end`) into
    /// `self.available` and coalesces with immediately adjacent predecessor and/or successor.
    fn insert_and_coalesce_available(&mut self, base: u64, end: u64) {
        let idx = lower_bound_base(&self.available, base);
        let merge_prev =
            idx > 0 && self.available[idx - 1].base + self.available[idx - 1].size == base;
        let merge_next = idx < self.available.len() && self.available[idx].base == end;

        if merge_prev && merge_next {
            let prev_base = self.available[idx - 1].base;
            let next = vec_remove_at(&mut self.available, idx);
            let next_end = next.base + next.size;
            self.available[idx - 1] = Region { base: prev_base, size: next_end - prev_base };
        } else if merge_prev {
            let prev_base = self.available[idx - 1].base;
            self.available[idx - 1] = Region { base: prev_base, size: end - prev_base };
        } else if merge_next {
            let next = self.available[idx];
            let next_end = next.base + next.size;
            self.available[idx] = Region { base, size: next_end - base };
        } else {
            vec_insert_at(&mut self.available, idx, Region { base, size: end - base });
        }
    }
}
