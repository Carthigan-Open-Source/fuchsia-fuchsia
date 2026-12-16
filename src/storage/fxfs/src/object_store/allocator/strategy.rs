// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A strategy tracks free space and decides where allocations are to be made.
//!
//! Note that strategy *excludes*:
//!
//!   * get/set byte limits
//!   * reservation tracking of future allocations.
//!   * deallocated but not yet usable regions (awaiting flush).
//!   * Any TRIM-specific logic
//!   * Volume Deletion
//!
//! These sorts of higher-level concepts should be implemented in `Allocator`.
//!
//! Strategies should be concerned only with selecting which free regions of disk to hand out.

use crate::object_store::FxfsError;
use anyhow::{Context, Error};
use std::collections::{BTreeMap, BTreeSet, btree_map};
use std::fmt::Debug;
use std::ops::Range;

/// Holds the offsets of extents of a given length.
#[derive(Debug, Default)]
struct SizeBucket {
    /// True if this bucket has overflowed, indicating that there may be more extents of this
    /// size on disk if we look again.
    overflow: bool,
    offsets: BTreeSet<u64>,
}

/// Ranges smaller than this threshold are indexed in exact-length buckets in `ranges`, while
/// ranges at or above this threshold are stored unsplit in `large_ranges`.
///
/// Storing large free ranges unsplit prevents artificial remainders (e.g., splitting a 2 MiB slab
/// on a 1.75 MiB `max_extent_size_bytes` request leaving 256 KiB holes) and allows multi-GiB free
/// tails to be represented by a single entry.
const LARGE_RANGE_THRESHOLD: u64 = 2 << 20;

/// Minimum entries retained per exact-length bucket in `ranges` so common large chunk sizes
/// (such as 512 KiB flush batches, 1 MiB layer chunks, and 1.75 MiB max extents) do not thrash
/// `rebuild_strategy()` after a handful of allocations.
const MIN_ENTRIES_PER_BUCKET: usize = 64;

/// Maximum number of unsplit free ranges `>= LARGE_RANGE_THRESHOLD` retained in RAM.
const MAX_LARGE_RANGES: usize = 512;

/// Returns the maximum free ranges we keep in RAM for a given exact range length `< 2 MiB`.
/// Uses a reciprocal function `(4 MiB / len)` with a floor of `MIN_ENTRIES_PER_BUCKET`. On 4 KiB
/// blocks, the `MIN_ENTRIES_PER_BUCKET` floor raises worst-case tracked entries across all 511
/// exact buckets ~5x (from ~6.7k to ~35k entries, ~2 MiB worst case) in exchange for avoiding
/// `rebuild_strategy()` thrashing on common large chunk sizes.
fn max_entries(len: u64) -> usize {
    debug_assert!(len > 0 && len < LARGE_RANGE_THRESHOLD);
    ((4 << 20) / len as usize).max(MIN_ENTRIES_PER_BUCKET)
}

/// An allocation strategy that returns the smallest extent that is large enough to hold the
/// requested allocation, or the next best if no extent is big enough.
///
/// This strategy either leads to a perfect fit of a free extent to an allocation or a small
/// amount of free space being left over, creating even smaller fragments of free space.
///
/// This tendency to create smaller fragments of free space starts to affect file fragmentation
/// when filesystem use approaches capacity and there are nothing but small fragments of free
/// space remaining.
#[derive(Debug, Default)]
pub struct BestFit {
    /// Holds free storage ranges smaller than `LARGE_RANGE_THRESHOLD` ordered by length, then
    /// start offset.
    ranges: BTreeMap<u64, SizeBucket>,
    /// Holds unsplit free storage ranges `>= LARGE_RANGE_THRESHOLD` ordered by length, then start
    /// offset. Total tracked entries across all lengths are bounded by `MAX_LARGE_RANGES`.
    large_ranges: BTreeSet<(/* length: */ u64, /* offset: */ u64)>,
    /// Maximum length of any range evicted from `large_ranges` since the last
    /// `reset_overflow_markers()`, or `0` if `large_ranges` has not overflowed.
    large_ranges_overflow_max_len: u64,
    /// A secondary index used to speed up coalescing of `free` calls. Keyed by `end -> start`.
    by_end: BTreeMap<u64, u64>,
}

impl BestFit {
    /// Returns true if any free ranges or un-reset overflow markers exist. Note that un-reset
    /// overflow markers keep buckets in `ranges` (or set `large_ranges_overflow_max_len`) even
    /// after their tracked extents have been allocated or removed, so this is only exact right
    /// after `reset_overflow_markers` / rebuilding from disk.
    pub fn has_free_space(&self) -> bool {
        !self.ranges.is_empty()
            || !self.large_ranges.is_empty()
            || self.large_ranges_overflow_max_len > 0
    }

    /// Returns the number of free extents currently tracked in memory.
    pub fn tracked_free_extents(&self) -> usize {
        self.by_end.len()
    }

    /// Returns the number of size buckets (including `large_ranges`) marked as overflowed.
    pub fn overflowed_bucket_count(&self) -> usize {
        self.ranges.values().filter(|bucket| bucket.overflow).count()
            + usize::from(self.large_ranges_overflow_max_len > 0)
    }

    /// Tries to assign a set of contiguous `bytes` and returns the range, removing it
    /// from the pool of available bytes and returning it.
    ///
    /// If insufficient contiguous space is available, the largest available range will
    /// be returned. If no bytes are available, `FxfsError::NoSpace` will be returned.
    ///
    /// There are no special requirements on alignment of `bytes` but the caller is generally
    /// encouraged to align to device block size.
    pub fn allocate(&mut self, bytes: u64) -> Result<Range<u64>, FxfsError> {
        // 1. Prefer the smallest fitting bucket in `ranges` (`< LARGE_RANGE_THRESHOLD`).
        if bytes < LARGE_RANGE_THRESHOLD
            && let Some((&size, size_bucket)) = self.ranges.range_mut(bytes..).next()
        {
            if size_bucket.offsets.is_empty() && size_bucket.overflow {
                return Err(FxfsError::NotFound);
            }
            debug_assert!(!size_bucket.offsets.is_empty());
            let offset = size_bucket.offsets.pop_first().unwrap();
            if size_bucket.offsets.is_empty() && !size_bucket.overflow {
                self.ranges.remove(&size);
            }
            self.by_end.remove(&(offset + size));
            if size > bytes {
                self.free(offset + bytes..offset + size).expect("give extra back");
                return Ok(offset..offset + bytes);
            }
            return Ok(offset..offset + size);
        }

        // 2. Next, check unsplit `large_ranges` (`>= LARGE_RANGE_THRESHOLD`) for a fit.
        if let Some(&(size, offset)) = self.large_ranges.range((bytes, 0)..).next() {
            self.large_ranges.remove(&(size, offset));
            self.by_end.remove(&(offset + size));
            if size > bytes {
                self.free(offset + bytes..offset + size).expect("give extra back");
                return Ok(offset..offset + bytes);
            }
            return Ok(offset..offset + size);
        }

        // If `large_ranges` overflowed and had no range `>= bytes`, only trigger a rebuild if an
        // evicted range was strictly larger than the largest range remaining in RAM (which includes
        // the case where `large_ranges` is empty). This guarantees `rebuild_strategy()` cannot loop
        // when `bytes > LARGE_RANGE_THRESHOLD` and `large_ranges` already holds `MAX_LARGE_RANGES`
        // smaller entries.
        let largest_in_ram = self.large_ranges.last().map(|&(size, _)| size).unwrap_or(0);
        if self.large_ranges_overflow_max_len > largest_in_ram {
            return Err(FxfsError::NotFound);
        }

        // 3. Insufficient contiguous space: return the largest available range we have.
        if let Some(&(size, _)) = self.large_ranges.last() {
            let &(size, offset) = self.large_ranges.range((size, 0)..).next().unwrap();
            self.large_ranges.remove(&(size, offset));
            self.by_end.remove(&(offset + size));
            return Ok(offset..offset + size);
        }

        if let Some((&size, size_bucket)) = self.ranges.iter_mut().rev().next() {
            if size_bucket.offsets.is_empty() && size_bucket.overflow {
                return Err(FxfsError::NotFound);
            }
            debug_assert!(!size_bucket.offsets.is_empty());
            let offset = size_bucket.offsets.pop_first().unwrap();
            if size_bucket.offsets.is_empty() && !size_bucket.overflow {
                self.ranges.remove(&size);
            }
            self.by_end.remove(&(offset + size));
            Ok(offset..offset + size)
        } else {
            Err(FxfsError::NoSpace)
        }
    }

    /// This is effectively an optimized path for "remove" followed by "free" on the same range.
    /// Returns true if this resulted in changes to overall free space.
    pub fn force_free(&mut self, range: Range<u64>) -> Result<bool, Error> {
        let mut to_add = Vec::new();
        let mut last = range.start;
        for (&end, &offset) in self.by_end.range(range.start + 1..) {
            if offset >= range.end {
                break;
            }
            if offset > last {
                to_add.push(last..offset);
            }
            last = end;
            assert!(end > range.start);
        }
        if last < range.end {
            to_add.push(last..range.end);
        }
        Ok(if to_add.is_empty() {
            false
        } else {
            for range in to_add {
                self.free(range)?;
            }
            true
        })
    }

    /// Removes all free extents in the given range.
    pub fn remove(&mut self, range: Range<u64>) {
        let mut to_add = Vec::new();
        let mut to_remove = Vec::new();
        for (&end, &offset) in self.by_end.range(range.start + 1..) {
            if offset >= range.end {
                break;
            }
            assert!(end > range.start);
            to_remove.push(offset..end);
            if offset < range.start {
                to_add.push(offset..range.start);
            }
            if end > range.end {
                to_add.push(range.end..end);
            }
        }
        for range in to_remove {
            self.remove_range(range);
        }
        for range in to_add {
            self.free(range).unwrap();
        }
    }

    /// Internal helper function. Assumes range exists.
    fn remove_range(&mut self, range: Range<u64>) {
        let len = range.end - range.start;
        if len < LARGE_RANGE_THRESHOLD {
            let btree_map::Entry::Occupied(mut size_bucket) = self.ranges.entry(len) else {
                unreachable!()
            };
            size_bucket.get_mut().offsets.remove(&range.start);
            if size_bucket.get().offsets.is_empty() && !size_bucket.get().overflow {
                size_bucket.remove_entry();
            }
        } else {
            assert!(self.large_ranges.remove(&(len, range.start)));
        }
        assert_eq!(Some(range.start), self.by_end.remove(&range.end));
    }

    /// Returns the set of buckets that have overflow markers.
    pub fn overflow_markers(&self) -> Vec<u64> {
        let mut markers: Vec<u64> = self
            .ranges
            .iter()
            .filter_map(|(&size, size_bucket)| size_bucket.overflow.then_some(size))
            .collect();
        if self.large_ranges_overflow_max_len > 0 {
            markers.push(LARGE_RANGE_THRESHOLD);
        }
        markers
    }

    // Overflow markers persist until removed.
    // Before we refresh data from disk, we need to remove these markers as there is no guarantee
    // that we will overflow the same bucket every time we refresh.
    pub fn reset_overflow_markers(&mut self) {
        let mut to_remove = Vec::new();
        for (&size, size_bucket) in self.ranges.iter_mut() {
            size_bucket.overflow = false;
            if size_bucket.offsets.is_empty() {
                to_remove.push(size);
            }
        }
        for size in to_remove {
            self.ranges.remove(&size);
        }
        self.large_ranges_overflow_max_len = 0;
    }

    /// Internal helper function. Inserts range if room to do so, appends overflow marker if needed.
    fn insert_range(&mut self, range: Range<u64>) -> Result<(), Error> {
        match self.by_end.entry(range.end) {
            btree_map::Entry::Vacant(entry) => {
                entry.insert(range.start);
            }
            btree_map::Entry::Occupied(_) => {
                // self.by_end and self.ranges/self.large_ranges should always remain consistent.
                // If this occurs it is almost certainly a software bug and continued use of this
                // data structure will likely lead to undefined behaviour.
                return Err(FxfsError::Inconsistent)
                    .context("Range already in 'by_end'. Potential logic bug.");
            }
        }
        let len = range.end - range.start;
        if len < LARGE_RANGE_THRESHOLD {
            let entry = self.ranges.entry(len).or_default();
            if !entry.offsets.insert(range.start) {
                // This might happen if there is some high-level logic error that causes a range to
                // be freed twice. It may indicate a disk corruption or a software bug and shouldn't
                // happen under normal circumstances. While the low-level data structure held here
                // will not be compromised by this error, it is probably not safe to continue if a
                // condition such as this is detected, thus we return "Inconsistent".
                return Err(FxfsError::Inconsistent).context("Range already in 'ranges'.");
            }
            if entry.offsets.len() > max_entries(len) {
                let last = entry.offsets.pop_last().unwrap();
                if self.by_end.remove(&(last + len)) != Some(last) {
                    return Err(FxfsError::Inconsistent)
                        .context("Expected range missing or invalid 'by_end'");
                }
                entry.overflow = true;
            }
        } else {
            if !self.large_ranges.insert((len, range.start)) {
                return Err(FxfsError::Inconsistent).context("Range already in 'large_ranges'.");
            }
            if self.large_ranges.len() > MAX_LARGE_RANGES {
                // Evict the highest-offset entry from the smallest length in `large_ranges` so the
                // largest contiguous free regions (e.g. a multi-GiB tail) and lowest offsets of
                // equal sizes are retained in RAM.
                let &(smallest_len, _) = self.large_ranges.first().unwrap();
                let &(evicted_len, evicted_start) =
                    self.large_ranges.range(..=(smallest_len, u64::MAX)).next_back().unwrap();
                self.large_ranges.remove(&(evicted_len, evicted_start));
                if self.by_end.remove(&(evicted_start + evicted_len)) != Some(evicted_start) {
                    return Err(FxfsError::Inconsistent)
                        .context("Expected large range missing or invalid 'by_end'");
                }
                self.large_ranges_overflow_max_len =
                    self.large_ranges_overflow_max_len.max(evicted_len);
            }
        }
        Ok(())
    }

    /// Adds an arbitrary range of bytes to the pool of available ranges, coalescing with any
    /// immediately adjacent tracked ranges.
    pub fn free(&mut self, mut range: Range<u64>) -> Result<(), Error> {
        if range.start >= range.end {
            return Ok(());
        }
        // Find the free ranges immediately before and after this one. Reject any overlap before
        // mutating `self.ranges` / `self.large_ranges` / `self.by_end`.
        let mut iter = self.by_end.range(range.start..).map(|(&end, &start)| start..end).peekable();
        let prev = iter.next_if(|prev| prev.end == range.start);
        let next = iter.next();
        if next.as_ref().is_some_and(|next| next.start < range.end) {
            // There exists a range already that overlaps with this.
            // We have a double free or freeing of overlapping allocations.
            // While the data-structure here remains valid after this error, the fact that
            // an overlapping free was attempted indicates that the filesystem is not in a
            // safe state to continue, thus we return "Inconsistent".
            return Err(FxfsError::Inconsistent).context("overlapping free");
        }
        // Merge with adjacent free ranges.
        if let Some(prev) = prev {
            range.start = prev.start;
            self.remove_range(prev);
        }
        if let Some(next) = next.filter(|next| next.start == range.end) {
            range.end = next.end;
            self.remove_range(next);
        }

        self.insert_range(range).context("adding free range")
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[fuchsia::test]
    fn allocate() {
        let mut bestfit = BestFit::default();
        bestfit.free(0..0).unwrap(); // NOOP
        bestfit.free(0..100).unwrap();
        assert_eq!(bestfit.allocate(10), Ok(0..10));
        assert_eq!(bestfit.allocate(10), Ok(10..20));
        assert_eq!(bestfit.allocate(10), Ok(20..30));
        assert_eq!(bestfit.allocate(10), Ok(30..40));
        assert_eq!(bestfit.allocate(10), Ok(40..50));
        // Make some holes.
        bestfit.free(30..40).unwrap();
        bestfit.free(10..20).unwrap();
        // Holes get filled first.
        assert_eq!(bestfit.allocate(10), Ok(10..20));
        assert_eq!(bestfit.allocate(10), Ok(30..40));
        assert_eq!(bestfit.allocate(10), Ok(50..60));
        // Free a contiguous bunch of allocations at once.
        bestfit.free(0..50).unwrap();
        // Return less than requested.
        assert_eq!(bestfit.allocate(100), Ok(0..50));
        // Return all remaining space.
        assert_eq!(bestfit.allocate(100), Ok(60..100));
        // No space left. Return None.
        assert_eq!(bestfit.allocate(100), Err(FxfsError::NoSpace));
        // Now we have some more back.
        bestfit.free(50..100).unwrap();
        assert_eq!(bestfit.allocate(100), Ok(50..100));
    }

    #[fuchsia::test]
    fn remove() {
        let mut bestfit = BestFit::default();
        bestfit.free(0..100).unwrap();
        bestfit.remove(25..50);
        assert_eq!(bestfit.allocate(30), Ok(50..80));
        assert_eq!(bestfit.allocate(25), Ok(0..25));

        // Test removal across disjoint extents.
        let mut bestfit = BestFit::default();
        bestfit.free(0..20).unwrap();
        bestfit.free(30..50).unwrap();
        bestfit.remove(10..40);
        assert_eq!(bestfit.allocate(10), Ok(0..10));
        assert_eq!(bestfit.allocate(10), Ok(40..50));
        assert_eq!(bestfit.allocate(10), Err(FxfsError::NoSpace));

        // Test unaligned removal from a large range and large-range overflow markers.
        let mut bestfit = BestFit::default();
        for i in 0..=(MAX_LARGE_RANGES as u64) {
            let start = i * 2 * LARGE_RANGE_THRESHOLD;
            bestfit.free(start..start + LARGE_RANGE_THRESHOLD + 10_000).unwrap();
        }
        assert_eq!(bestfit.overflow_markers(), vec![LARGE_RANGE_THRESHOLD]);
        // Remove all but the first tracked large range and slice the first one unaligned.
        bestfit.remove(
            LARGE_RANGE_THRESHOLD + 10_000
                ..(MAX_LARGE_RANGES as u64 + 1) * 2 * LARGE_RANGE_THRESHOLD,
        );
        bestfit.remove(0..10_000);
        // Allocate the remaining LARGE_RANGE_THRESHOLD chunk from the first entry.
        assert_eq!(
            bestfit.allocate(LARGE_RANGE_THRESHOLD),
            Ok(10_000..10_000 + LARGE_RANGE_THRESHOLD)
        );
        // Now there is no tracked space left, but we should get the overflow marker.
        assert_eq!(
            bestfit.allocate(LARGE_RANGE_THRESHOLD),
            Err(FxfsError::NotFound) // Overflow.
        );
        // Reset the overflow marker. We should see NoSpace.
        bestfit.reset_overflow_markers();
        assert_eq!(bestfit.allocate(LARGE_RANGE_THRESHOLD), Err(FxfsError::NoSpace));
    }

    #[fuchsia::test]
    fn coalescing_free() {
        let mut bestfit = BestFit::default();
        // Free some bytes at the start and end.
        bestfit.free(0..10).unwrap();
        bestfit.free(20..32).unwrap();
        // Now free the space in the middle, which should coalesce with ranges on both sides.
        bestfit.free(10..20).unwrap();
        // Confirm that we can allocate one block of 32 bytes. This will fail if coalescing
        // didn't occur.
        bestfit.remove(0..32);
        assert_eq!(bestfit.allocate(32), Err(FxfsError::NoSpace));
    }

    #[fuchsia::test]
    fn coalescing_free_rejects_overlap() {
        let mut bestfit = BestFit::default();
        bestfit.free(0..10).unwrap();
        bestfit.free(20..30).unwrap();
        // 10..25 is adjacent to 0..10 but overlaps 20..30, so it must be rejected without merging
        // into 0..10.
        assert!(bestfit.free(10..25).is_err());
        assert_eq!(bestfit.allocate(10), Ok(0..10));
        assert_eq!(bestfit.allocate(10), Ok(20..30));
        assert_eq!(bestfit.allocate(1), Err(FxfsError::NoSpace));
    }

    #[fuchsia::test]
    fn max_range() {
        let mut bestfit = BestFit::default();
        bestfit.free(10..10 + 10 * LARGE_RANGE_THRESHOLD).unwrap();

        // Large contiguous ranges are stored unsplit, so requests above LARGE_RANGE_THRESHOLD
        // succeed contiguously without splitting.
        assert_eq!(
            bestfit.allocate(2 * LARGE_RANGE_THRESHOLD),
            Ok(10..10 + 2 * LARGE_RANGE_THRESHOLD)
        );

        // Freeing the allocated range back coalesces cleanly into a single large range.
        bestfit.free(10..10 + 2 * LARGE_RANGE_THRESHOLD).unwrap();
        assert_eq!(bestfit.tracked_free_extents(), 1);
        assert_eq!(bestfit.allocate(10), Ok(10..20));
        assert_eq!(bestfit.allocate(10), Ok(20..30));
        assert_eq!(
            bestfit.allocate(LARGE_RANGE_THRESHOLD - 20),
            Ok(30..10 + LARGE_RANGE_THRESHOLD)
        );
    }

    #[fuchsia::test]
    fn large_ranges_split_and_coalesce_across_threshold() {
        let mut bestfit = BestFit::default();

        // 1. Splitting a `large_ranges` entry below `LARGE_RANGE_THRESHOLD` moves the remainder
        //    into `ranges`.
        bestfit.free(0..LARGE_RANGE_THRESHOLD + 4096).unwrap();
        assert_eq!(bestfit.large_ranges.len(), 1);
        assert!(bestfit.ranges.is_empty());

        assert_eq!(bestfit.allocate(8192), Ok(0..8192));
        assert!(bestfit.large_ranges.is_empty());
        assert_eq!(bestfit.ranges.len(), 1);
        assert!(bestfit.ranges.contains_key(&(LARGE_RANGE_THRESHOLD - 4096)));

        // 2. Coalescing a small freed range with a `< LARGE_RANGE_THRESHOLD` entry promotes the
        //    merged range back into `large_ranges`.
        bestfit.free(0..8192).unwrap();
        assert!(bestfit.ranges.is_empty());
        assert_eq!(bestfit.large_ranges.len(), 1);
        assert_eq!(
            bestfit.allocate(LARGE_RANGE_THRESHOLD + 4096),
            Ok(0..LARGE_RANGE_THRESHOLD + 4096)
        );

        // 3. Coalescing two `< LARGE_RANGE_THRESHOLD` entries whose sum is `>= LARGE_RANGE_THRESHOLD`
        //    promotes them into `large_ranges`.
        let half = LARGE_RANGE_THRESHOLD / 2;
        bestfit.free(0..half).unwrap();
        bestfit.free(half..half * 3).unwrap();
        assert!(bestfit.ranges.is_empty());
        assert_eq!(bestfit.large_ranges.len(), 1);
        assert_eq!(bestfit.allocate(half * 3), Ok(0..half * 3));
    }

    #[fuchsia::test]
    fn allocate_step3_fallback_from_large_ranges() {
        let mut bestfit = BestFit::default();
        let t = LARGE_RANGE_THRESHOLD;
        bestfit.free(10 * t..12 * t).unwrap();
        bestfit.free(20 * t..23 * t).unwrap();
        bestfit.free(0..3 * t).unwrap();
        bestfit.free(50 * t..50 * t + 4096).unwrap();

        // Request exceeds all available ranges: Step 3 returns the largest tracked range, breaking
        // ties by lowest offset, before falling back to `ranges`.
        assert_eq!(bestfit.allocate(4 * t), Ok(0..3 * t));
        assert_eq!(bestfit.allocate(4 * t), Ok(20 * t..23 * t));
        assert_eq!(bestfit.allocate(4 * t), Ok(10 * t..12 * t));
        assert_eq!(bestfit.allocate(4 * t), Ok(50 * t..50 * t + 4096));
        assert_eq!(bestfit.allocate(4 * t), Err(FxfsError::NoSpace));
    }

    #[fuchsia::test]
    fn large_ranges_overflow_does_not_loop_on_oversized_request() {
        let t = LARGE_RANGE_THRESHOLD;
        let mut bestfit = BestFit::default();
        // Fill `large_ranges` with MAX_LARGE_RANGES + 1 entries of length `t`, causing eviction of
        // one `t`-sized range (`large_ranges_overflow_max_len == t`).
        let mut on_disk = Vec::new();
        for i in 0..=(MAX_LARGE_RANGES as u64) {
            let start = i * 2 * t;
            let range = start..start + t;
            bestfit.free(range.clone()).unwrap();
            on_disk.push(range);
        }
        assert_eq!(bestfit.overflow_markers(), vec![t]);

        // An oversized request (`> t`) must fall back to Step 3 and allocate from `large_ranges`
        // rather than returning `NotFound` and looping `rebuild_strategy()`.
        assert_eq!(bestfit.allocate(2 * t), Ok(0..t));

        // Simulating a `rebuild_strategy()` with the same on-disk ranges must also let oversized
        // allocations succeed immediately via Step 3.
        bestfit.free(0..t).unwrap();
        bestfit.reset_overflow_markers();
        for range in &on_disk {
            bestfit.force_free(range.clone()).unwrap();
        }
        assert_eq!(bestfit.allocate(2 * t), Ok(0..t));

        // Conversely, if a strictly larger range (`3 * t`) was evicted earlier and `large_ranges`
        // now only holds smaller (`2 * t`) entries, requesting `3 * t` must return `NotFound` so
        // `rebuild_strategy()` can recover the evicted `3 * t` range from disk.
        let mut bestfit = BestFit::default();
        for i in 0..MAX_LARGE_RANGES as u64 {
            let start = (i + 1) * 8 * t;
            bestfit.free(start..start + 4 * t).unwrap();
        }
        // Evict a `3 * t` range (smallest length in `large_ranges`).
        bestfit.free(0..3 * t).unwrap();
        assert_eq!(bestfit.large_ranges_overflow_max_len, 3 * t);
        // Drain all `4 * t` ranges and insert a smaller `2 * t` range.
        for _ in 0..MAX_LARGE_RANGES {
            let range = bestfit.allocate(4 * t).unwrap();
            assert_eq!(range.end - range.start, 4 * t);
        }
        bestfit.free(10_000 * t..10_002 * t).unwrap();
        assert_eq!(bestfit.allocate(3 * t), Err(FxfsError::NotFound));
    }

    #[fuchsia::test]
    fn no_256k_remainders_from_max_extent_allocations() {
        // Simulates repeated 1.75 MiB (`max_extent_size_bytes`) allocations from a large free tail.
        // Previously, pre-splitting at 2 MiB created a 256 KiB remainder on every allocation.
        const MAX_EXTENT_BYTES: u64 = 448 * 4096; // 1.75 MiB
        let mut bestfit = BestFit::default();
        bestfit.free(0..128 << 20).unwrap();

        let mut expected_start = 0;
        for _ in 0..40 {
            let range = bestfit.allocate(MAX_EXTENT_BYTES).unwrap();
            assert_eq!(range, expected_start..expected_start + MAX_EXTENT_BYTES);
            expected_start = range.end;
        }
        assert!(bestfit.ranges.is_empty(), "must not create small/256 KiB remainders");
        assert_eq!(bestfit.tracked_free_extents(), 1);
        assert!(bestfit.overflow_markers().is_empty());
    }

    #[fuchsia::test]
    fn fragmenting_free() {
        // It shouldn't matter how we allocate and free here so long as there are no overlaps.
        let mut bestfit = BestFit::default();
        bestfit.free(0..100).unwrap();
        assert_eq!(bestfit.allocate(30), Ok(0..30));
        assert!(bestfit.free(20..30).is_ok());
        assert_eq!(bestfit.allocate(10), Ok(20..30));
        assert!(bestfit.free(0..30).is_ok());
        assert!(bestfit.free(0..30).is_err());

        // Merge left and right and middle.
        let mut bestfit = BestFit::default();
        bestfit.free(10..20).unwrap();
        bestfit.free(30..40).unwrap();
        bestfit.free(0..10).unwrap(); // before
        bestfit.free(40..50).unwrap(); // after
        bestfit.free(20..30).unwrap(); // middle

        // Check all combinations of overlaps.
        let mut bestfit = BestFit::default();
        bestfit.free(10..20).unwrap();
        assert!(bestfit.free(9..11).is_err());
        assert!(bestfit.free(19..21).is_err());
        assert!(bestfit.free(11..29).is_err());
        assert!(bestfit.free(10..20).is_err());
        assert!(bestfit.free(9..10).is_ok());
        assert!(bestfit.free(20..21).is_ok());
    }

    #[fuchsia::test]
    fn force_free() {
        let mut bestfit = BestFit::default();
        bestfit.free(0..100).unwrap();
        assert_eq!(bestfit.force_free(0..100).unwrap(), false);
        assert_eq!(bestfit.force_free(10..100).unwrap(), false);
        assert_eq!(bestfit.force_free(0..90).unwrap(), false);
        assert_eq!(bestfit.force_free(10..90).unwrap(), false);

        let mut bestfit = BestFit::default();
        bestfit.free(0..40).unwrap();
        bestfit.free(60..100).unwrap();
        assert_eq!(bestfit.force_free(10..90).unwrap(), true);
        assert_eq!(bestfit.allocate(100), Ok(0..100));

        let mut bestfit = BestFit::default();
        bestfit.free(0..40).unwrap();
        bestfit.free(60..100).unwrap();
        assert_eq!(bestfit.force_free(10..100).unwrap(), true);
        assert_eq!(bestfit.allocate(100), Ok(0..100));

        let mut bestfit = BestFit::default();
        bestfit.free(10..40).unwrap();
        bestfit.free(60..100).unwrap();
        assert_eq!(bestfit.force_free(0..110).unwrap(), true);
        assert_eq!(bestfit.allocate(110), Ok(0..110));

        let mut bestfit = BestFit::default();
        bestfit.free(10..40).unwrap();
        bestfit.free(60..100).unwrap();
        assert_eq!(bestfit.force_free(10..110).unwrap(), true);
        assert_eq!(bestfit.allocate(100), Ok(10..110));

        let mut bestfit = BestFit::default();
        bestfit.free(10..40).unwrap();
        bestfit.free(60..100).unwrap();
        assert_eq!(bestfit.force_free(0..100).unwrap(), true);
        assert_eq!(bestfit.allocate(100), Ok(0..100));

        let mut bestfit = BestFit::default();
        assert_eq!(bestfit.force_free(0..100).unwrap(), true);
        assert_eq!(bestfit.allocate(100), Ok(0..100));
    }

    #[fuchsia::test]
    fn test_overflow_changes() {
        // Test for b/345105394 conditions.
        // This doesn't exactly recreate the differences though because
        let mut bestfit = BestFit::default();
        let mut ofs: u64 = 0;
        // Fill 256kb.
        for i in 0..max_entries(256 << 10) as u64 {
            assert!(bestfit.force_free(i * 2 * (256 << 10)..(i * 2 + 1) * (256 << 10)).unwrap());
        }
        ofs += (256 << 10) * max_entries(256 << 10) as u64 * 3;

        // Overflow 768kb
        for i in 0..max_entries(768 << 10) as u64 + 1 {
            assert!(
                bestfit
                    .force_free(ofs + i * 2 * (768 << 10)..ofs + (i * 2 + 1) * (768 << 10))
                    .unwrap()
            );
        }
        ofs += (768 << 10) * (max_entries(768 << 10) + 1) as u64 * 3;

        // Overflow 512kb.
        for i in 0..max_entries(512 << 10) as u64 + 1 {
            assert!(
                bestfit
                    .force_free(ofs + i * 2 * (512 << 10)..ofs + (i * 2 + 1) * (512 << 10))
                    .unwrap()
            );
        }
        // We want to put the next free adjacent to the tail of the last 512kb block, so
        // we drop the "+1" and add 512kb.
        ofs += (512 << 10) * max_entries(512 << 10) as u64 * 2 + (512 << 10);

        assert_eq!(bestfit.overflow_markers(), vec![524288, 786432]);

        // This is a 256kB free just after a 512kB free, so it will form a 768kb free.
        assert!(bestfit.force_free(ofs..ofs + (256 << 10)).unwrap());
        // In the actual bug, we would not add this until after the next flush, so
        // force_free would not return true and the only change would be the overflow marker.
        assert_eq!(bestfit.overflow_markers(), vec![262144, 524288, 786432]);
    }

    #[fuchsia::test]
    fn large_ranges_overflow_retains_largest_and_lowest_offsets() {
        let mut bestfit = BestFit::default();
        // Pre-populate `large_ranges` with MAX_LARGE_RANGES high-offset 2 MiB extents.
        let high_base = 1u64 << 40;
        for i in 0..MAX_LARGE_RANGES as u64 {
            let start = high_base + i * 2 * LARGE_RANGE_THRESHOLD;
            bestfit.free(start..start + LARGE_RANGE_THRESHOLD).unwrap();
        }
        assert_eq!(bestfit.overflow_markers(), Vec::<u64>::new());

        // Freeing a multi-GiB tail must retain the tail as a single entry, evict one 2 MiB entry,
        // and set the large-range overflow marker without losing the tail.
        let tail_len = 16u64 << 30;
        bestfit.free(0..tail_len).unwrap();
        assert_eq!(bestfit.overflow_markers(), vec![LARGE_RANGE_THRESHOLD]);
        assert_eq!(bestfit.tracked_free_extents(), MAX_LARGE_RANGES);

        // Draining the 511 remaining 2 MiB extents still leaves the 16 GiB tail intact.
        for i in 0..(MAX_LARGE_RANGES as u64 - 1) {
            let expected_start = high_base + i * 2 * LARGE_RANGE_THRESHOLD;
            assert_eq!(
                bestfit.allocate(LARGE_RANGE_THRESHOLD),
                Ok(expected_start..expected_start + LARGE_RANGE_THRESHOLD)
            );
        }
        assert_eq!(bestfit.allocate(LARGE_RANGE_THRESHOLD), Ok(0..LARGE_RANGE_THRESHOLD));
        // The rest of the 16 GiB tail remains tracked as a single entry with no rebuild needed.
        assert_eq!(bestfit.tracked_free_extents(), 1);
    }

    #[fuchsia::test]
    fn large_exact_buckets_retain_minimum_entries() {
        // Common large chunk sizes (512 KiB, 1 MiB, 1.75 MiB) must retain at least
        // MIN_ENTRIES_PER_BUCKET entries before overflowing.
        for chunk in [512 << 10, 1 << 20, 448 * 4096] {
            let mut bestfit = BestFit::default();
            for i in 0..MIN_ENTRIES_PER_BUCKET as u64 {
                let start = i * 2 * chunk;
                bestfit.free(start..start + chunk).unwrap();
            }
            assert!(
                bestfit.overflow_markers().is_empty(),
                "bucket {chunk} overflowed below MIN_ENTRIES_PER_BUCKET"
            );
            let extra = (MIN_ENTRIES_PER_BUCKET as u64) * 2 * chunk;
            bestfit.free(extra..extra + chunk).unwrap();
            assert_eq!(bestfit.overflow_markers(), vec![chunk]);
        }
    }
}
