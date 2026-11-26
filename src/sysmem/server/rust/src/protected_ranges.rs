// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Hardware protected-range management and incremental range optimization.
//!
//! This module manages a limited set of HW protection ranges, while ensuring:
//! * continuous protection of in-use buffers;
//! * as many pages are un-protected as possible, so we can decommit and loan those pages;
//! * HW protection range modification rules are followed:
//!   * when deleting or shortening a range, the range must not overlap any in-use buffer unless
//!     the entire range or portion of a range being deleted/shortened is also covered by other
//!     protection ranges;
//!   * when zeroing a sub-range, the sub-range must be fully covered by an existing protection
//!     range and not overlapping any other protection range;
//!   * we don't re-optimize the protection ranges all at once; instead we do so incrementally to
//!     avoid churning loaned pages too fast for Zircon to keep up (in terms of borrowing
//!     newly-loaned pages to make up for pages reclaimed / un-loaned / committed).

use crate::utils::{check_round_down_u64, check_round_up_u64};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;

/// Represents a half-open byte range `[begin, begin + length)`.
///
/// `Range` is a pure value type (`Copy + Ord`). Each active protected range must be pinned while
/// protected (pinning and unpinning is the [`ProtectedRangesControl`] implementation's
/// responsibility); active [`zx::Pmt`] handles are stored alongside active ranges as the map values
/// in `ProtectedRanges::ranges` so callers do not need to maintain a separate range table.
///
/// The primary representation uses `length` instead of `end`, because regardless of whether the
/// address space has all-`0xFF` as a valid address, a length of `0` is unambiguously less than the
/// length of any real range (zero-length ranges aren't "real" in this code) and a length of
/// `u64::MAX` is unambiguously greater than the length of any real memory address space range.
/// Note that this choice does not claim full support for all-`0xFF` being a valid address; this
/// code does not need to handle and will not encounter that situation.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct Range {
    begin: u64,
    length: u64,
}

impl Ord for Range {
    /// Lexicographical ordering by `(begin, length)`.
    fn cmp(&self, other: &Self) -> Ordering {
        (self.begin, self.length).cmp(&(other.begin, other.length))
    }
}

impl PartialOrd for Range {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Range {
    /// Constructs a range `[begin, begin + length)`.
    pub const fn begin_length(begin: u64, length: u64) -> Self {
        Self { begin, length }
    }

    /// Constructs a range `[begin, end)`. Panics if `end < begin`.
    pub const fn begin_end(begin: u64, end: u64) -> Self {
        Self { begin, length: end - begin }
    }

    /// Returns the inclusive start offset.
    pub const fn begin(&self) -> u64 {
        self.begin
    }

    /// Returns the exclusive end offset (`begin + length`).
    pub const fn end(&self) -> u64 {
        self.begin + self.length
    }

    /// Returns the length in bytes.
    pub const fn length(&self) -> u64 {
        self.length
    }

    /// Returns `true` if `length == 0`.
    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }

    /// Returns `true` iff `a` and `b` share at least one offset.
    pub const fn is_overlap(a: Range, b: Range) -> bool {
        if a.end() <= b.begin() {
            return false;
        }
        if b.end() <= a.begin() {
            return false;
        }
        true
    }

    /// Returns the non-empty intersection of overlapping ranges `a` and `b`.
    ///
    /// Callers must check [`Range::is_overlap`] before calling this method.
    pub fn intersect(a: Range, b: Range) -> Range {
        // Caller should check if we need to intersect before calling intersect, just to avoid
        // building stuff we won't use.
        debug_assert!(Range::is_overlap(a, b));
        // Wrapping arithmetic handles ranges that may include the last block before `u64` wraps.
        let new_begin = a.begin().max(b.begin());
        let new_last = a.end().wrapping_sub(1).min(b.end().wrapping_sub(1));
        let new_end = new_last.wrapping_add(1);
        let new_length = new_end.wrapping_sub(new_begin);
        Range::begin_length(new_begin, new_length)
    }
}

/// Wrapper ordering non-empty ranges by `(length, begin)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct RangeByLength(Range);

impl Ord for RangeByLength {
    fn cmp(&self, other: &Self) -> Ordering {
        debug_assert!(!self.0.is_empty());
        debug_assert!(!other.0.is_empty());
        (self.0.length, self.0.begin).cmp(&(other.0.length, other.0.begin))
    }
}

impl PartialOrd for RangeByLength {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Lower-layer interface used by `ProtectedRanges` (via `ProtectedRangesControl`) to query HW
/// protection capabilities and control HW protection ranges (implemented on top of
/// `fuchsia.sysmem.SecureMem` outside of tests).
///
/// Separate from [`ProtectedRangesControl`] because the lower secure-mem layer only implements
/// these core HW-range operations and not VMO commit/decommit (`use_range` / `un_use_range`) or
/// BTI pinning.
pub trait ProtectedRangesCoreControl {
    /// `true` means calls to `del_protected_range` and `mod_protected_range` are allowed, and more
    /// than one call to `add_protected_range` is allowed. `false` means only one call to
    /// `add_protected_range` is allowed, and no other calls to add/del/mod will happen.
    fn is_dynamic(&self) -> bool;

    /// If `!is_dynamic()`, assumed to be 1.
    fn max_range_count(&self) -> u64;

    /// Still called even if `!is_dynamic()`.
    fn range_granularity(&self) -> u64;

    /// Only called if `is_dynamic()`.
    fn has_mod_protected_range(&self) -> bool;

    /// Adds a HW-protected range (may overlap existing ranges, unique `(begin, end)`).
    ///
    /// If the system is too broken to add a range, panic instead of returning (triggering a hard
    /// reboot after which all ranges are cleared).
    ///
    /// TODO(https://fxbug.dev/42178137): When possible, configure sysmem to trigger reboot on
    /// driver remove.
    ///
    /// By the time this returns, the new range is usable. Any portions of this range which overlap
    /// existing ranges must remain continuously usable during this call. Only called once if
    /// `!is_dynamic()`.
    fn add_protected_range(&mut self, range: Range);

    /// Deletes a HW-protected range uniquely identified by `(begin, end)`.
    ///
    /// All portions of the range which overlap with other extant ranges must remain continuously
    /// usable. Not allowed to fail; if the system is too broken to delete a range, panic instead
    /// of returning (triggering a hard reboot after which all ranges are cleared).
    ///
    /// TODO(https://fxbug.dev/42178137): When possible, configure sysmem to trigger reboot on
    /// driver remove.
    ///
    /// It is acceptable for the entire range to become unusable during delete iff any portion of
    /// the range is not covered by any other range(s). This permits range permissions to be
    /// restricted while at least 1 byte of the range being deleted is being zeroed and the range
    /// is being deleted in HW. Never called if `!is_dynamic()`.
    fn del_protected_range(&mut self, range: Range);

    /// Modifies `old_range` to become `new_range`, identifying `old_range` by its unique
    /// `(begin, end)` and modifying only one end at a time (`old_range.begin() == new_range.begin()`
    /// or `old_range.end() == new_range.end()`).
    ///
    /// If the system is too broken to modify a range, panic instead of returning (triggering a
    /// hard reboot after which all ranges are cleared).
    ///
    /// TODO(https://fxbug.dev/42178137): When possible, configure sysmem to trigger reboot on
    /// driver remove.
    ///
    /// If a range is being shortened, it is acceptable for the entire old range to become
    /// temporarily unusable during the shortening iff any offsets no longer covered by this range
    /// are also not covered by any other range. This permits range permissions to be restricted
    /// while the portion being removed from the range is being zeroed by the TEE and the range is
    /// being shortened in HW.
    ///
    /// Never called if `!is_dynamic()` or `!has_mod_protected_range()`. We only bother to use
    /// `mod_protected_range` at this layer when it makes the difference between 2 transient ranges
    /// and 1 transient range. The securemem driver layer automatically uses range modification for
    /// any range deletion to ensure we never zero too much per TEE call.
    fn mod_protected_range(&mut self, _old_range: Range, _new_range: Range) {
        panic!(
            "mod_protected_range() not implemented despite has_mod_protected_range() returning true"
        );
    }

    /// Zeroes a sub-range of a current range via the TEE.
    ///
    /// The sub-range must be fully covered by exactly one protected range and not overlap with any
    /// other protected range. Zeroing via the TEE ensures protected-mode devices see logical
    /// zeroes rather than post-scramble REE-written zeroes, and prevents mixing bits across
    /// collections.
    ///
    /// In unit tests this is allowed at arbitrary granularity, but real implementations assert
    /// that `range` is aligned to page boundaries (partly because that is the smallest zeroing
    /// granularity the TEE allows, by design).
    ///
    /// Never called if `!is_dynamic()` (at least for now).
    fn zero_protected_sub_range(&mut self, is_covering_range_explicit: bool, range: Range);
}

/// Control interface passed to [`ProtectedRanges`] operations.
///
/// Outside of tests, this is implemented by `ContiguousPooledMemoryAllocator` as a thin wrapper on
/// top of [`ProtectedRangesCoreControl`] (`fuchsia.sysmem.SecureMem`) plus Zircon contiguous VMO
/// commit/decommit (page loaning / reclaim) and BTI pinning (`zx::Pmt`).
///
/// Passing `&mut impl ProtectedRangesControl` into [`ProtectedRanges`] methods (rather than storing
/// a raw pointer back to the owner inside `ProtectedRanges`) avoids self-referential ownership and
/// lets every callback inspect `&ProtectedRanges` (showing the "before" `ranges` state) without
/// `RefCell` overhead.
///
/// The only method allowed to fail is [`ProtectedRangesControl::use_range`], since Zircon may
/// refuse to reclaim loaned pages under severe memory pressure. All other failures are fatal
/// panics resulting in a hard reboot. Since any process (including sysmem) can already fail at any
/// time under system-wide memory overcommit, panicking is no worse than that and is only expected
/// under similar circumstances: once memory pressure is severe enough that small allocations and
/// page faults start failing, rebooting is better than getting wedged in that state.
///
/// TODO(https://fxbug.dev/42178137): When possible, configure sysmem to trigger reboot on driver
/// remove.
pub trait ProtectedRangesControl {
    /// See [`ProtectedRangesCoreControl::is_dynamic`].
    fn is_dynamic(&self) -> bool;

    /// See [`ProtectedRangesCoreControl::max_range_count`].
    fn max_range_count(&self) -> u64;

    /// See [`ProtectedRangesCoreControl::range_granularity`].
    fn range_granularity(&self) -> u64;

    /// See [`ProtectedRangesCoreControl::has_mod_protected_range`].
    fn has_mod_protected_range(&self) -> bool;

    /// Lowest `begin()` possible for any requested range.
    fn base(&self) -> u64;

    /// `base() + size()` is the highest `end()` possible for any requested range.
    fn size(&self) -> u64;

    /// Pins (outside of tests) and HW-protects `range`, returning an optional [`zx::Pmt`] stored
    /// alongside the range until it is deleted or modified.
    ///
    /// By the time this returns, the new range is usable. See
    /// [`ProtectedRangesCoreControl::add_protected_range`] for the full HW/TEE continuity and
    /// panic-on-failure contracts.
    fn add_protected_range(&mut self, pr: &ProtectedRanges, range: Range) -> Option<zx::Pmt>;

    /// HW-deprotects `range` and unpins `pmt` (if present). Other ranges may still protect some of
    /// the pages, in which case those pages still have non-zero `pin_count`.
    ///
    /// See [`ProtectedRangesCoreControl::del_protected_range`] for the full HW/TEE continuity,
    /// temporary-disruption, and panic-on-failure contracts.
    fn del_protected_range(&mut self, pr: &ProtectedRanges, range: Range, pmt: Option<zx::Pmt>);

    /// Pins `new_range`, modifies HW protection from `old_range` to `new_range`, unpins `old_pmt`,
    /// and returns the new optional [`zx::Pmt`].
    ///
    /// See [`ProtectedRangesCoreControl::mod_protected_range`] for the full HW/TEE continuity,
    /// shortening-disruption, and panic-on-failure contracts.
    fn mod_protected_range(
        &mut self,
        _pr: &ProtectedRanges,
        _old_range: Range,
        _old_pmt: Option<zx::Pmt>,
        _new_range: Range,
    ) -> Option<zx::Pmt> {
        panic!(
            "mod_protected_range() not implemented despite has_mod_protected_range() returning true"
        );
    }

    /// Zeroes a protected sub-range via the TEE.
    ///
    /// See [`ProtectedRangesCoreControl::zero_protected_sub_range`] for the full coverage,
    /// page-alignment, and TEE zeroing contracts.
    fn zero_protected_sub_range(
        &mut self,
        pr: &ProtectedRanges,
        is_covering_range_explicit: bool,
        range: Range,
    );

    /// Called shortly before an offset becomes part of any range; never called on a given offset
    /// more than once without an intervening `un_use_range` covering that offset.
    ///
    /// Although this could be inferred by watching `add_protected_range` and `mod_protected_range`
    /// (including tracking temporarily overlapping ranges), it is simpler overall to implement
    /// `use_range` and let [`ProtectedRanges`] report every range transitioning from outside all
    /// ranges to inside at least one range.
    ///
    /// Allowed to fail by returning `false` so Zircon can refuse to reclaim pages under severe
    /// memory pressure. If this returns `false`, the range remains unused and will not be added.
    fn use_range(&mut self, pr: &ProtectedRanges, range: Range) -> bool;

    /// Called shortly after an offset stops being part of any protected range; never called on a
    /// given offset more than once without an intervening `use_range` covering that offset.
    ///
    /// Although this could be inferred by watching `del_protected_range` and `mod_protected_range`
    /// (including tracking temporarily overlapping ranges), it is simpler overall to implement
    /// `un_use_range` and let [`ProtectedRanges`] report every range transitioning from inside at
    /// least one range to outside all ranges.
    ///
    /// Cannot fail; if the system is too broken to `un_use_range`, panic instead (triggering a
    /// hard reboot).
    ///
    /// TODO(https://fxbug.dev/42178137): When possible, configure sysmem to trigger reboot on
    /// driver remove.
    fn un_use_range(&mut self, pr: &ProtectedRanges, range: Range);
}

/// Manages a limited set of HW protection ranges covering an arbitrary set of requested buffer
/// ranges.
///
/// Algorithmic goals:
/// * Incrementally change from range set A to range set B by generating add, delete, and modify
///   steps.
/// * Ensure all offsets in the intersection of A and B remain continuously usable for protected
///   DMA during the steps (and not accessible by REE CPU).
/// * Never exceed the HW range count limit (`max_range_count`).
/// * Maximize (to the degree implemented) the minimum number of pages outside any range during
///   the A-to-B transition, so unused pages can be loaned back to Zircon.
///
/// To that end:
/// * We never delete or modify to remove offsets from a range unless the offsets being removed are
///   fully covered by other currently-extant ranges, or the entire range being deleted/modified has
///   no overlap with any offsets in the intersection of A and B. This is because removing offsets
///   from a range is allowed to make the entire range temporarily unusable - including offsets
///   that overlap with other extant ranges - unless *all* offsets being removed are covered by
///   another extant range.
/// * We prioritize removing offsets from ranges over adding offsets to ranges while staying under
///   the range count limit. When forced to add offsets, we minimize added bytes; when removing, we
///   maximize removed bytes.
///
/// The intent is for this type to handle range-set transitions so securemem drivers do not need to
/// hold HW ranges in reserve to emulate steps requested by `ProtectedRanges` (no known securemem
/// drivers need to hold ranges in reserve).
///
/// For now this is optimized for readability more than efficiency; if we encounter HW with
/// unlimited HW protection ranges, it may make sense to revisit the algorithm aspects.
///
/// Checking full inter-op and intra-op invariants is performed by the unit tests (`mini_stress`,
/// `repro_105541`, `merge_zeroes_gap`) rather than repeated expensive scans in production.
pub struct ProtectedRanges {
    // Each range set below is either incrementally updated or bounded by `max_logical_range_count`.

    // Ranges the client has requested be protected. Typically page-aligned while
    // `range_granularity` is larger (e.g. 64 KiB). Overlap within `requested_ranges` is forbidden.
    requested_ranges: BTreeSet<Range>,
    requested_bytes: u64,

    // `requested_ranges` aligned to `range_granularity`. Stored as a multiset (`Range -> count`)
    // because aligning two short nearby ranges can produce duplicates. Overlaps are allowed (at
    // most 1 granularity block of overlap between adjacent ranges) because the end of one range
    // rounds up and the begin of the next rounds down.
    required_ranges: BTreeMap<Range, usize>,

    // Non-overlapping, coalesced set derived incrementally from `required_ranges`.
    coalesced_required_ranges: BTreeSet<Range>,

    // Non-overlapping, coalesced interior gaps of `coalesced_required_ranges`, indexed both by
    // position and by `(length, begin)`. Exterior unused ranges before the first and after the
    // last range in `coalesced_required_ranges` are free and handled when building `goal_ranges`.
    interior_unused_ranges: BTreeSet<Range>,
    interior_unused_ranges_by_length: BTreeSet<RangeByLength>,

    // Current goal set of interior gaps (top `max_logical_range_count - 1` gaps sorted by `begin`).
    largest_interior_unused_ranges: BTreeSet<Range>,

    // Current optimal set of HW ranges (up to `max_logical_range_count`). `ranges` lags behind
    // `goal_ranges` and advances incrementally via `step_toward_optimal_ranges`.
    goal_ranges: BTreeSet<Range>,

    // Current HW protection ranges set via `ProtectedRangesControl`, paired with their pinned
    // memory tokens (`Option<zx::Pmt>`). During a callback to `ProtectedRangesControl`, this holds
    // the pre-modification set of ranges (with the `Pmt` temporarily `.take()`n for the range
    // being deleted or modified). Size stays <= `max_logical_range_count` between ops (and <=
    // `max_range_count` transiently during ops).
    //
    // If warm reboot is needed, the securemem driver is responsible for deleting all HW protection
    // ranges immediately before the warm reboot (at least for now). While that mechanism deletes
    // the same set of ranges as `ranges` tracks, it lives entirely in the securemem driver and
    // does not rely on `ProtectedRanges::ranges`.
    ranges: BTreeMap<Range, Option<zx::Pmt>>,
    ranges_bytes: u64,

    // If `false`, only a single call to `add_range` takes effect (covering the entire pool) and
    // ranges are never deleted via `ProtectedRangesControl` (even if `ProtectedRanges` is dropped,
    // after `discard_all_ranges` on clean disconnect). Immediately prior to a warm reboot, the
    // securemem driver itself removes the single added range.
    is_dynamic: bool,

    // Absolute HW max applying to `ranges` at all times (`0` if `!is_dynamic`).
    max_range_count: u64,

    // Whether `mod_protected_range` is supported by the lower layer.
    is_mod_available: bool,

    // Logical max applying to `ranges` between transient transitions (`1` if `!is_dynamic`).
    max_logical_range_count: u64,

    // Alignment granularity for HW ranges (queried even if `!is_dynamic`).
    range_granularity: u64,

    // Base and size cached from `ProtectedRangesControl` at construction.
    base: u64,
    size: u64,
}

impl Drop for ProtectedRanges {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(
                self.ranges.is_empty(),
                "ProtectedRanges dropped with {} active ranges",
                self.ranges.len()
            );
        }
    }
}

impl ProtectedRanges {
    /// Creates a new `ProtectedRanges` tracker configured from `control`.
    pub fn new(control: &impl ProtectedRangesControl, disable_dynamic: bool) -> Self {
        let mut is_dynamic = control.is_dynamic();
        if disable_dynamic {
            log::info!("disable_dynamic");
            is_dynamic = false;
        }
        let (max_range_count, is_mod_available, max_logical_range_count) = if is_dynamic {
            let max_rc = control.max_range_count();
            let is_mod = control.has_mod_protected_range();
            let min_dynamic_rc = if is_mod { 2 } else { 3 };
            if max_rc < min_dynamic_rc {
                log::warn!(
                    "ProtectedRanges: max_range_count ({max_rc}) < minimum ({min_dynamic_rc}) \
                     for dynamic ranges (is_mod={is_mod}); falling back to non-dynamic"
                );
                is_dynamic = false;
                (0, false, 1)
            } else {
                let max_logical = if is_mod { max_rc - 1 } else { max_rc - 2 };
                (max_rc, is_mod, max_logical)
            }
        } else {
            (0, false, 1)
        };
        let range_granularity = control.range_granularity();
        // Allow 1-byte granularity primarily for testing; real HW granularity is typically >= 4KiB.
        debug_assert!(range_granularity >= 1);

        Self {
            requested_ranges: BTreeSet::new(),
            requested_bytes: 0,
            required_ranges: BTreeMap::new(),
            coalesced_required_ranges: BTreeSet::new(),
            interior_unused_ranges: BTreeSet::new(),
            interior_unused_ranges_by_length: BTreeSet::new(),
            largest_interior_unused_ranges: BTreeSet::new(),
            goal_ranges: BTreeSet::new(),
            ranges: BTreeMap::new(),
            ranges_bytes: 0,
            is_dynamic,
            max_range_count,
            is_mod_available,
            max_logical_range_count,
            range_granularity,
            base: control.base(),
            size: control.size(),
        }
    }

    /// Discards all tracked active ranges when the SecureMem driver cleanly disconnects, allowing
    /// `ProtectedRanges` to be dropped without asserting.
    ///
    /// Returns all stored [`zx::Pmt`] handles. Callers must explicitly call `unpin()` on each
    /// returned `zx::Pmt` (once it is safe to do so after SecureMem teardown); dropping a
    /// `zx::Pmt` without unpinning quarantines its pinned pages in the BTI.
    pub fn discard_all_ranges(&mut self) -> Vec<zx::Pmt> {
        let mut pmts = Vec::new();
        for (_, pmt) in std::mem::take(&mut self.ranges) {
            if let Some(p) = pmt {
                pmts.push(p);
            }
        }
        self.ranges_bytes = 0;
        pmts
    }

    /// Attempts to add `range` to the set of requested protected ranges.
    ///
    /// If this returns `true`, the added range is now usable as a protected range (and zeroed via
    /// the TEE when dynamic). If `false`, the range was not added and no attempt should be made to
    /// use it as a protected range.
    ///
    /// Callers must NOT perform protected DMA on pages that merely happen to fall inside a
    /// HW-backed protected range at a given moment without being in the set of requested ranges.
    /// This method typically succeeds even when more ranges have been added via `add_range` than
    /// the number of HW-backed ranges, by using a single HW range to span multiple required ranges
    /// and the "extra" pages between them. Those gap pages are still considered used with respect
    /// to [`ProtectedRangesControl::use_range`] and [`ProtectedRangesControl::un_use_range`], but
    /// HW-backed ranges may be adjusted at any time and `ProtectedRanges` is free to disrupt
    /// protected DMA in any non-requested protected gap.
    ///
    /// To finish optimizing ranges after calling this, callers should invoke
    /// [`ProtectedRanges::step_toward_optimal_ranges`] periodically until it returns `true`
    /// (typically with a timer delay between calls to avoid churning loaned pages too fast).
    pub fn add_range(&mut self, control: &mut impl ProtectedRangesControl, range: Range) -> bool {
        if !self.is_dynamic && !self.requested_ranges.is_empty() {
            // The `add_range` is logically successful, but no need to track anything per-range
            // after the first range, whose `required_range` is the entire extent of the space
            // being managed.
            return true;
        }

        let inserted = self.requested_ranges.insert(range);
        debug_assert!(inserted, "duplicate range added to requested_ranges: {range:?}");
        self.requested_bytes += range.length();

        // We know that `requested_ranges` has no internal overlap.
        debug_assert!(!is_any_internal_overlap(&self.requested_ranges));

        let new_required_range = if self.is_dynamic {
            align_requested_range(range, self.range_granularity)
        } else {
            // If `!is_dynamic`, we only get to add one range covering the entire managed space.
            Range::begin_length(self.base, self.size)
        };
        *self.required_ranges.entry(new_required_range).or_insert(0) += 1;
        self.propagate_required_ranges_to_goal_ranges(new_required_range);

        if !self.fixup_ranges_during_add(control, new_required_range) {
            // When `!is_dynamic`, we won't reach here because pages were never loaned back to
            // Zircon, so the commit during fixup will work.
            debug_assert!(self.is_dynamic);

            self.requested_bytes -= range.length();
            let removed = self.requested_ranges.remove(&range);
            debug_assert!(removed);

            // Only erase one copy if there are multiple that match.
            remove_one_multiset(&mut self.required_ranges, new_required_range);
            self.propagate_required_ranges_to_goal_ranges(new_required_range);
            return false;
        }

        // Zero the newly requested range using the TEE so protected-mode devices see logical
        // zeroes instead of whatever REE-written zeroes might look like post-scramble. In unit
        // tests this is allowed at arbitrary granularity, but real implementations assert that
        // `range` is aligned to page boundaries (partly because that is the smallest zeroing
        // granularity the TEE allows, by design).
        if self.is_dynamic {
            control.zero_protected_sub_range(self, true, range);
        }

        true
    }

    /// Removes `range` from the set of requested protected ranges.
    ///
    /// Cannot fail (panics on fatal error). Callers should follow up with
    /// [`ProtectedRanges::step_toward_optimal_ranges`] periodically to finish optimizing.
    pub fn delete_range(&mut self, control: &mut impl ProtectedRangesControl, range: Range) {
        if !self.is_dynamic {
            // At this layer, delete isn't possible if `!is_dynamic`.
            return;
        }

        let removed = self.requested_ranges.remove(&range);
        debug_assert!(removed, "delete_range called on unknown range {range:?}");
        self.requested_bytes -= range.length();

        let required_range = align_requested_range(range, self.range_granularity);
        // Only erase one copy if there are multiple that match.
        remove_one_multiset(&mut self.required_ranges, required_range);
        self.propagate_required_ranges_to_goal_ranges(required_range);
        self.fixup_ranges_during_delete(control);
    }

    /// Advances `ranges` one incremental step toward `goal_ranges`.
    ///
    /// Returns `true` when `ranges == goal_ranges` (no more optimization needed until the next
    /// `add_range` / `delete_range`), or `false` when callers should invoke again later (typically
    /// after a timer delay to avoid churning loaned pages faster than Zircon's PageQueues rotation
    /// can borrow them).
    pub fn step_toward_optimal_ranges(
        &mut self,
        control: &mut impl ProtectedRangesControl,
    ) -> bool {
        // Here we know that `ranges` has no internal overlap.
        self.step_toward_optimal_ranges_internal(control, true)
    }

    /// Requested (unaligned) ranges.
    #[cfg(test)]
    pub fn requested_ranges(&self) -> &BTreeSet<Range> {
        &self.requested_ranges
    }

    /// Requested ranges aligned to `range_granularity`, stored as a multiset (`Range -> count`).
    #[cfg(test)]
    pub fn required_ranges(&self) -> &BTreeMap<Range, usize> {
        &self.required_ranges
    }

    /// Iterates over `required_ranges` yielding each range `count` times in sorted order.
    #[cfg(test)]
    pub fn required_ranges_expanded(&self) -> impl Iterator<Item = Range> + '_ {
        self.required_ranges.iter().flat_map(|(&range, &count)| std::iter::repeat_n(range, count))
    }

    /// `required_ranges` processed to merge overlaps and barely-touching ranges.
    #[cfg(test)]
    pub fn coalesced_required_ranges(&self) -> &BTreeSet<Range> {
        &self.coalesced_required_ranges
    }

    /// Interior gaps of `coalesced_required_ranges`.
    #[cfg(test)]
    pub fn interior_unused_ranges(&self) -> &BTreeSet<Range> {
        &self.interior_unused_ranges
    }

    /// Largest interior gaps kept uncovered in `goal_ranges`.
    #[cfg(test)]
    pub fn largest_interior_unused_ranges(&self) -> &BTreeSet<Range> {
        &self.largest_interior_unused_ranges
    }

    /// Current optimal goal ranges.
    #[cfg(test)]
    pub fn goal_ranges(&self) -> &BTreeSet<Range> {
        &self.goal_ranges
    }

    /// Active HW protection ranges (and their associated PMTs). When called inside a
    /// [`ProtectedRangesControl`] callback, this returns the "before" ranges.
    pub fn ranges(&self) -> &BTreeMap<Range, Option<zx::Pmt>> {
        &self.ranges
    }

    /// Invokes `callback` for every currently unprotected sub-range of `[base, base + size)`.
    pub fn for_unprotected_ranges(&self, callback: impl FnMut(Range)) {
        let entire = Range::begin_length(self.base, self.size);
        self.for_unprotected_ranges_overlapping_range(entire, callback);
    }

    /// Invokes `callback` for every currently unprotected sub-range overlapping `range`.
    pub fn for_unprotected_ranges_overlapping_range(
        &self,
        range: Range,
        mut callback: impl FnMut(Range),
    ) {
        let entire_range = Range::begin_length(self.base, self.size);
        if !self.is_dynamic {
            // If `!is_dynamic`, there are no logically unprotected ranges.
            return;
        }
        if self.ranges.is_empty() {
            if Range::is_overlap(entire_range, range) {
                callback(Range::intersect(entire_range, range));
            }
            return;
        }

        let (first_overlap, end_after) = potential_overlaps_bounds_map(range, &self.ranges);

        // Back up by one range in case there's a gap before that overlaps `range`.
        let iter_begin = match first_overlap {
            Some(first) => self.ranges.range(..first).next_back().map(|(&r, _)| r).unwrap_or(first),
            None => *self.ranges.last_key_value().unwrap().0,
        };

        // Advance by one range in case there's a gap after that overlaps `range`.
        let (upper_bound, reaches_end) = match end_after {
            Some(e) => {
                let is_last = self.ranges.last_key_value().is_some_and(|(&last, _)| last == e);
                (Bound::Included(e), is_last)
            }
            None => (Bound::Unbounded, true),
        };

        let first_in_ranges = *self.ranges.first_key_value().unwrap().0;
        let last_in_ranges = *self.ranges.last_key_value().unwrap().0;

        // We need both interior and exterior gaps.
        //
        // Check for overlapping exterior gap at the beginning.
        if iter_begin == first_in_ranges {
            let first_gap = Range::begin_end(entire_range.begin(), iter_begin.begin());
            if !first_gap.is_empty() && Range::is_overlap(first_gap, range) {
                callback(Range::intersect(first_gap, range));
            }
        }

        // Handle all the interior gaps.
        let mut prev_end: Option<u64> = None;
        for (&r, _) in self.ranges.range((Bound::Included(iter_begin), upper_bound)) {
            if let Some(pe) = prev_end {
                let gap = Range::begin_end(pe, r.begin());
                if Range::is_overlap(gap, range) {
                    callback(Range::intersect(gap, range));
                }
            }
            prev_end = Some(r.end());
        }
        debug_assert!(prev_end.is_some());

        // Check for overlapping exterior gap at the end.
        if reaches_end {
            let last_gap = Range::begin_end(last_in_ranges.end(), entire_range.end());
            if !last_gap.is_empty() && Range::is_overlap(last_gap, range) {
                callback(Range::intersect(last_gap, range));
            }
        }
    }

    /// Un-covered bytes / un-used bytes (`1.0` means all unused pages are loanable).
    ///
    /// When there are zero unused bytes (`un_used_bytes == 0`, either a 100%-allocated pool or a
    /// zero-sized pool), returns `1.0` since there are no unloanable unused pages, avoiding `NaN`.
    pub fn get_efficiency(&self) -> f64 {
        let un_covered_bytes = self.size - self.ranges_bytes;
        let un_used_bytes = self.size - self.requested_bytes;
        if un_used_bytes == 0 { 1.0 } else { (un_covered_bytes as f64) / (un_used_bytes as f64) }
    }

    /// Un-covered bytes / total bytes (`1.0` means all protected pool pages are loanable).
    ///
    /// Returns `1.0` for a zero-sized pool (`self.size == 0`), matching `get_efficiency()` and
    /// avoiding `NaN`.
    pub fn get_loanable_ratio(&self) -> f64 {
        if self.size == 0 {
            1.0
        } else {
            let un_covered_bytes = self.get_loanable_bytes();
            (un_covered_bytes as f64) / (self.size as f64)
        }
    }

    /// Returns the number of currently un-covered (loanable) bytes.
    pub fn get_loanable_bytes(&self) -> u64 {
        self.size - self.ranges_bytes
    }

    fn fixup_ranges_during_add(
        &mut self,
        control: &mut impl ProtectedRangesControl,
        new_required_range: Range,
    ) -> bool {
        // The goal of this method is to fix up `ranges` just enough to put `new_required_range`
        // under a range in `ranges` (and in HW), so we can complete `add_range`. In practice,
        // `RegionBookkeeper` places allocations at or very near the bottom of the protected memory
        // pool, or adjacent / nearly adjacent to the end of an existing range (the "near" and
        // "nearly" is because of physical alignment requirements plumbed to `RegionBookkeeper`).
        // Other placements are covered by tests in terms of logical correctness, but those other
        // placements are not relevant to efficiency in practice.
        //
        // During range deletion, we immediately opportunistically delete / shorten if we can, so
        // this fixup during add will never see a case where `new_required_range` is initially
        // touching more than 1 range in `ranges` at the start and 1 range in `ranges` at the end.
        //
        // Before the end of any op, we opportunistically coalesce ranges transiently in `ranges`
        // if we can, so this fixup during add can assume that `ranges` has no touching ranges.
        if self.ranges.is_empty() {
            return self.do_op_add_range(control, new_required_range);
        }

        // First range with `begin > new_required_range.begin()`.
        let probe = Range::begin_length(new_required_range.begin(), u64::MAX);
        let range_starting_after =
            self.ranges.range((Bound::Excluded(probe), Bound::Unbounded)).next().map(|(&r, _)| r);
        let range_starting_at_or_before = self
            .ranges
            .range((Bound::Unbounded, Bound::Included(probe)))
            .next_back()
            .map(|(&r, _)| r);

        if let Some(prev_range) = range_starting_at_or_before {
            // Check if covered already.
            if prev_range.begin() <= new_required_range.begin()
                && prev_range.end() >= new_required_range.end()
            {
                return true;
            }

            // `prev_range` can be extended to cover `new_required_range`. We clamp `new_end` to
            // `next_range.begin()` to avoid creating overlap.
            //
            // Invariant: if `next_range.begin() < new_required_range.end()`, then
            // `new_required_range.end() <= next_range.end()`. Why:
            // (a) `fixup_ranges_during_delete` maintains the invariant (between ops) that every
            // range in `ranges` has at least one granularity-sized block of overlap with
            // `coalesced_required_ranges`.
            // (b) Because `requested_ranges` has no overlap, `new_required_range` can overlap
            // pre-existing `coalesced_required_ranges` by at most one granularity-sized block at
            // each end.
            // (c) `new_required_range.begin() < next_range.begin()`.
            // Together (a), (b), and (c) guarantee `new_required_range.end() <= next_range.end()`.
            let new_begin = prev_range.begin();
            let mut new_end = new_required_range.end();
            if let Some(next_range) = range_starting_after {
                debug_assert!(new_required_range.begin() < next_range.begin());
                debug_assert!(new_end <= next_range.end());
                new_end = new_end.min(next_range.begin());
            }

            // Since `RegionBookkeeper` places new allocations as close as possible to a previously
            // allocated region (best-fit, tie-breaking by lowest base address), extending the
            // previous range is much more efficient in practice than it would be if ranges were
            // added completely randomly.
            // Tests cover adding random ranges for correctness, but efficiency of adding a range
            // with a large gap after the previous range is not a concern outside of tests.
            if !self.do_op_extend_range_end(
                control,
                prev_range,
                Range::begin_end(new_begin, new_end),
            ) {
                return false;
            }

            // Ensure `ranges` is coalesced between ops.
            self.try_coalesce_adjacent_active_ranges_at(control, new_end);
            return true;
        }

        // No prior range exists, so `range_starting_after` must exist (since `ranges` is non-empty).
        let next_range = range_starting_after.expect("ranges is non-empty with no prior range");
        // Avoid creating overlap: if `next_range` starts at the last block of `new_required_range`,
        // trim `new_end` and let `do_op_add_range` coalesce the barely-touching boundary.
        let new_end = new_required_range.end().min(next_range.begin());
        let adjusted_range_to_add = Range::begin_end(new_required_range.begin(), new_end);

        // If `new_end == next_range.begin()`, `do_op_add_range` will coalesce so we won't exceed
        // `max_logical_range_count`. Otherwise, `adjusted_range_to_add` won't be coalesced at
        // either end (no prior range, gap before `next_range`), so rolling back if a merge fails
        // below simply deletes `adjusted_range_to_add`.
        if !self.do_op_add_range(control, adjusted_range_to_add) {
            return false;
        }

        if (self.ranges.len() as u64) <= self.max_logical_range_count {
            return true;
        }
        debug_assert_eq!(self.ranges.len() as u64, self.max_logical_range_count + 1);
        debug_assert!(self.ranges.contains_key(&adjusted_range_to_add));

        // Merge the closest pair of ranges (with a gap covered by `goal_ranges`) to return to
        // `max_logical_range_count`.
        let (merge_left, merge_right) = find_best_merge(&self.ranges, &self.goal_ranges)
            .expect("must have merge candidate when exceeding max_logical_range_count");
        if !self.do_op_merge_ranges(control, merge_left, merge_right) {
            // Roll back `do_op_add_range` above (also calls `un_use_range`).
            self.do_op_del_range(control, adjusted_range_to_add);
            return false;
        }
        debug_assert_eq!(self.ranges.len() as u64, self.max_logical_range_count);
        true
    }

    fn fixup_ranges_during_delete(&mut self, control: &mut impl ProtectedRangesControl) {
        // Run as much general incremental optimization as we can without calling `use_range`.
        while !self.step_toward_optimal_ranges_internal(control, false) {}

        // `step_toward_optimal_ranges_internal` only compares `ranges` against `goal_ranges`.
        // When hitting the max range count, `goal_ranges` can span across multiple active ranges
        // in `ranges`, some of which may no longer overlap `coalesced_required_ranges`. We delete
        // those ranges now for two reasons:
        // (1) Maintains the invariant needed by `fixup_ranges_during_add` that every active range
        //     in `ranges` overlaps `coalesced_required_ranges` by at least one granularity block.
        // (2) Immediately returns those pages to Zircon (even if a later optimization step reuses
        //     them when merging toward `goal_ranges`).
        let ranges_without_required_overlap: Vec<Range> = self
            .ranges
            .keys()
            .copied()
            .filter(|&r| {
                !potential_overlaps_set(r, &self.coalesced_required_ranges)
                    .any(|req| Range::is_overlap(r, req))
            })
            .collect();
        for r in ranges_without_required_overlap {
            self.do_op_del_range(control, r);
        }
    }

    fn step_toward_optimal_ranges_internal(
        &mut self,
        control: &mut impl ProtectedRangesControl,
        allow_use_range: bool,
    ) -> bool {
        // It's fine that checking equality here results in one extra call after the previous call
        // made the last needed change.
        if self.ranges.len() == self.goal_ranges.len()
            && self.ranges.keys().eq(self.goal_ranges.iter())
        {
            return true;
        }

        // Priority:
        // * clean delete
        // * clean shorten
        // * if `ranges.len() < max_logical_range_count`: split (pick max size gap)
        // * else: merge (pick min size gap) then split (pick max size gap)
        if let Some(range_to_delete) = find_range_to_delete(&self.ranges, &self.goal_ranges) {
            self.do_op_del_range(control, range_to_delete);
            return false;
        }

        if let Some((range_to_shorten, shorter_range)) =
            find_range_to_shorten(&self.ranges, &self.goal_ranges)
        {
            self.do_op_shorten_range(control, range_to_shorten, shorter_range);
            return false;
        }

        debug_assert!((self.ranges.len() as u64) <= self.max_logical_range_count);

        // Once we're done with splits, we're also done with merges (the count of implied splits is
        // always >= the count of implied merges).
        if let Some((mut range_to_split, mut new_gap_to_stop_using)) =
            find_best_split(&self.ranges, &self.goal_ranges)
        {
            // Merge first if we need to reclaim a range slot, since merge can fail (`use_range`)
            // and is easier to unwind before splitting.
            if (self.ranges.len() as u64) == self.max_logical_range_count {
                if !allow_use_range {
                    // Can't do any more immediately during `delete_range` without `use_range`.
                    return true;
                }
                if let Some((first_to_merge, second_to_merge)) =
                    find_best_merge(&self.ranges, &self.goal_ranges)
                {
                    if !self.do_op_merge_ranges(control, first_to_merge, second_to_merge) {
                        // We want to be called again fairly soon to retry this merge. `use_range`
                        // failed, but should succeed once memory pressure eases; the sooner it
                        // succeeds, the sooner we can split to loan other pages back to Zircon and
                        // reach `goal_ranges` (loaning as many pages as possible overall).
                        // Unfortunately, under tight memory it is still possible to get temporarily
                        // stuck with too few available pages to play "slider puzzle" toward
                        // `goal_ranges`.
                        return false;
                    }
                    // Re-find the best split because the merge may have merged `range_to_split`
                    // with an adjacent range. Since we only merged, at least that gap still exists.
                    let (updated_split, updated_gap) =
                        find_best_split(&self.ranges, &self.goal_ranges)
                            .expect("split must still exist after merge");
                    range_to_split = updated_split;
                    new_gap_to_stop_using = updated_gap;
                }
            }
            self.do_op_split_range(control, range_to_split, new_gap_to_stop_using);
            return false;
        }

        panic!("Failed to match any update cases; no progress made.");
    }

    fn propagate_required_ranges_to_goal_ranges(&mut self, diff_range: Range) {
        self.update_coalesced_required_ranges(diff_range);
        self.update_interior_unused_ranges(diff_range);
        debug_assert!(
            self.coalesced_required_ranges.is_empty()
                || self.interior_unused_ranges.len() + 1 == self.coalesced_required_ranges.len()
        );
        self.build_largest_interior_unused_ranges();
        debug_assert_eq!(
            self.largest_interior_unused_ranges.len(),
            ((self.max_logical_range_count - 1) as usize).min(self.interior_unused_ranges.len())
        );
        self.build_goal_ranges();
        debug_assert!(
            self.largest_interior_unused_ranges.is_empty()
                || self.goal_ranges.len() == self.largest_interior_unused_ranges.len() + 1
        );
        debug_assert!((self.goal_ranges.len() as u64) <= self.max_logical_range_count);
    }

    /// Incrementally updates `coalesced_required_ranges` from overlaps-allowed `required_ranges`.
    ///
    /// Precondition: the protected/unprotected status of aligned blocks in `required_ranges`
    /// outside `diff_range` has not changed since the last update.
    fn update_coalesced_required_ranges(&mut self, diff_range: Range) {
        debug_assert!(!diff_range.is_empty());

        // Properties of `required_ranges` exploited here:
        // * ordered lexicographically by `(begin, length)`
        // * only up to one range can cover both of any two adjacent granularity blocks
        //
        // 1. Subtract `diff_range` from `coalesced_required_ranges` (CSG subtraction: no negative
        //    ranges in the result).
        let to_subtract: Vec<Range> =
            potential_overlaps_set(diff_range, &self.coalesced_required_ranges)
                .filter(|&r| Range::is_overlap(r, diff_range))
                .collect();
        for existing_range in to_subtract {
            let (leftover_left, leftover_right) = subtract_ranges(existing_range, diff_range);
            self.coalesced_required_ranges.remove(&existing_range);
            if !leftover_left.is_empty() {
                self.coalesced_required_ranges.insert(leftover_left);
            }
            if !leftover_right.is_empty() {
                self.coalesced_required_ranges.insert(leftover_right);
            }
        }

        // 2. Scan all ranges in `required_ranges` overlapping `diff_range` and rebuild coalesced
        //    coverage inside `diff_range`.
        let mut in_progress = Range::begin_length(diff_range.begin(), 0);
        let mut to_insert = Vec::new();
        for r in potential_overlaps_map(diff_range, &self.required_ranges) {
            if r.begin() > in_progress.end() {
                if !in_progress.is_empty() {
                    to_insert.push(in_progress);
                }
                in_progress = Range::begin_length(r.begin(), 0);
            }
            debug_assert!(r.begin() < diff_range.end());
            debug_assert!(r.begin() <= in_progress.end());
            if r.end() <= in_progress.end() {
                continue;
            }
            let new_end = diff_range.end().min(r.end());
            in_progress = Range::begin_end(in_progress.begin(), new_end);
        }
        if !in_progress.is_empty() {
            to_insert.push(in_progress);
        }
        for r in to_insert {
            self.coalesced_required_ranges.insert(r);
        }

        // 3. Coalesce any newly-built ranges barely touching pre-existing ranges at `diff_range`
        //    boundaries.
        try_coalesce_adjacent_ranges_in_set(
            &mut self.coalesced_required_ranges,
            diff_range.begin(),
        );
        try_coalesce_adjacent_ranges_in_set(&mut self.coalesced_required_ranges, diff_range.end());
    }

    /// Incrementally updates `interior_unused_ranges` and `interior_unused_ranges_by_length` from
    /// `coalesced_required_ranges`.
    ///
    /// Precondition: the protected/unprotected status of aligned blocks in
    /// `coalesced_required_ranges` outside `diff_range` has not changed since the last update.
    fn update_interior_unused_ranges(&mut self, diff_range: Range) {
        // Interior unused ranges are the gaps between adjacent ranges in
        // `coalesced_required_ranges` (addresses before the first range or after the last range
        // are exterior unused space, not interior gaps).
        if self.coalesced_required_ranges.len() < 2 {
            self.interior_unused_ranges.clear();
            self.interior_unused_ranges_by_length.clear();
            return;
        }

        // `diff_range` is the range that potentially changed in `coalesced_required_ranges` (due
        // to overlaps in `required_ranges`, some or all of `diff_range` may be unchanged).
        //
        // Strategy: carve out and rebuild the affected slice of `interior_unused_ranges`,
        // expanding `rebuild_begin` and `rebuild_end` to include the adjacent surviving ranges
        // before (`end <= diff_range.begin()`) and after (`begin >= diff_range.end()`). Expanding
        // to those neighboring ranges accounts for `interior_unused_ranges` being the inverse of
        // `coalesced_required_ranges`: a newly added range can create a new interior gap, and a
        // deleted range can merge two adjacent gaps or turn a previously-interior gap exterior.

        let (first_overlap, end_after) =
            potential_overlaps_bounds_set(diff_range, &self.coalesced_required_ranges);

        // Expand `rebuild_begin` back by one range to include the range before any gap overlapping
        // `diff_range`.
        let rebuild_begin = match first_overlap {
            Some(first) => {
                self.coalesced_required_ranges.range(..first).next_back().copied().unwrap_or(first)
            }
            None => *self.coalesced_required_ranges.last().unwrap(),
        };
        let first_coalesced = *self.coalesced_required_ranges.first().unwrap();
        let maybe_carve_begin =
            if rebuild_begin == first_coalesced { None } else { Some(rebuild_begin.end()) };

        // Expand `rebuild_end` to include the first range with `begin >= diff_range.end()`.
        let maybe_carve_end = end_after.map(|r| r.begin());
        let rebuild_upper = match end_after {
            Some(e) => Bound::Included(e),
            None => Bound::Unbounded,
        };

        // Remove all `interior_unused_ranges` covered by `[carve_begin, carve_end)`.
        if !self.interior_unused_ranges.is_empty() {
            let carve_begin = maybe_carve_begin
                .unwrap_or_else(|| self.interior_unused_ranges.first().unwrap().begin());
            let carve_end = maybe_carve_end
                .unwrap_or_else(|| self.interior_unused_ranges.last().unwrap().end());
            if carve_begin < carve_end {
                let carve_range = Range::begin_end(carve_begin, carve_end);
                let to_remove: Vec<Range> =
                    potential_overlaps_set(carve_range, &self.interior_unused_ranges).collect();
                for r in to_remove {
                    debug_assert!(is_covered_by(r, carve_range));
                    self.interior_unused_ranges_by_length.remove(&RangeByLength(r));
                    self.interior_unused_ranges.remove(&r);
                }
            }
        }

        // Rebuild gaps implied by `[rebuild_begin, rebuild_upper]`.
        let mut prev_end: Option<u64> = None;
        for &r in
            self.coalesced_required_ranges.range((Bound::Included(rebuild_begin), rebuild_upper))
        {
            if let Some(pe) = prev_end {
                let gap = Range::begin_end(pe, r.begin());
                self.interior_unused_ranges.insert(gap);
                self.interior_unused_ranges_by_length.insert(RangeByLength(gap));
            }
            prev_end = Some(r.end());
        }

        // No coalescing is needed: expanding to the adjacent surviving ranges ensured we carved
        // out complete ranges from `interior_unused_ranges` in their entirety, and the rebuilt
        // gaps cannot touch each other or any untouched prior/subsequent gap.
    }

    fn build_largest_interior_unused_ranges(&mut self) {
        // Top (up to) `max_logical_range_count - 1` largest gaps, sorted by position.
        self.largest_interior_unused_ranges.clear();
        let ranges_to_use = ((self.max_logical_range_count - 1) as usize)
            .min(self.interior_unused_ranges_by_length.len());
        for &RangeByLength(gap) in
            self.interior_unused_ranges_by_length.iter().rev().take(ranges_to_use)
        {
            self.largest_interior_unused_ranges.insert(gap);
        }
    }

    fn build_goal_ranges(&mut self) {
        self.goal_ranges.clear();
        if self.coalesced_required_ranges.is_empty() {
            return;
        }
        if self.coalesced_required_ranges.len() == 1 {
            self.goal_ranges.insert(*self.coalesced_required_ranges.first().unwrap());
            return;
        }

        debug_assert!(self.coalesced_required_ranges.len() >= 2);
        debug_assert!(!self.largest_interior_unused_ranges.is_empty());

        let mut prev_end: Option<u64> = None;
        for &unused_gap in &self.largest_interior_unused_ranges {
            if let Some(pe) = prev_end {
                // Covers used blocks (and possibly smaller unused gaps that must be covered to
                // stay within HW range limits).
                self.goal_ranges.insert(Range::begin_end(pe, unused_gap.begin()));
            }
            prev_end = Some(unused_gap.end());
        }

        let left_range = Range::begin_end(
            self.coalesced_required_ranges.first().unwrap().begin(),
            self.largest_interior_unused_ranges.first().unwrap().begin(),
        );
        let right_range = Range::begin_end(
            self.largest_interior_unused_ranges.last().unwrap().end(),
            self.coalesced_required_ranges.last().unwrap().end(),
        );
        self.goal_ranges.insert(left_range);
        self.goal_ranges.insert(right_range);
    }

    // Each `do_op_*` method starts with `ranges` non-overlapping and coalesced, and restores that
    // invariant before returning.

    fn do_op_add_range(
        &mut self,
        control: &mut impl ProtectedRangesControl,
        new_range: Range,
    ) -> bool {
        if !control.use_range(self, new_range) {
            return false;
        }
        let pmt = control.add_protected_range(self, new_range);

        let prev = self.ranges.insert(new_range, pmt);
        debug_assert!(prev.is_none());
        self.ranges_bytes += new_range.length();

        self.try_coalesce_adjacent_active_ranges_at(control, new_range.begin());
        self.try_coalesce_adjacent_active_ranges_at(control, new_range.end());
        true
    }

    fn do_op_del_range(&mut self, control: &mut impl ProtectedRangesControl, old_range: Range) {
        debug_assert!(self.ranges.contains_key(&old_range));
        // Take the PMT before calling `del_protected_range`, leaving `old_range` in `self.ranges`
        // during the callback so `pr.ranges()` reflects the "before" state.
        let old_pmt = self.ranges.get_mut(&old_range).unwrap().take();
        control.del_protected_range(self, old_range, old_pmt);

        self.ranges_bytes -= old_range.length();
        let removed = self.ranges.remove(&old_range);
        debug_assert!(removed.is_some());

        control.un_use_range(self, old_range);
    }

    fn do_op_shorten_range(
        &mut self,
        control: &mut impl ProtectedRangesControl,
        old_range: Range,
        new_range: Range,
    ) {
        // The caller can ask for a shorten where `new_range` is still in active use (ongoing
        // protected DMA to/from `new_range`). To avoid disrupting ongoing DMA to/from `new_range`,
        // we create `temp_range` covering the portion of `old_range` that is going away, delaying
        // any TEE zeroing until the final `del_protected_range(temp_range)` when no other range
        // overlaps `temp_range`.
        //
        // Precondition: this method is only called when there is guaranteed to be no ongoing DMA
        // to/from `temp_range`.
        debug_assert!(self.ranges.contains_key(&old_range));
        debug_assert!(!old_range.is_empty());
        debug_assert!(!new_range.is_empty());
        debug_assert!(old_range.begin() == new_range.begin() || old_range.end() == new_range.end());
        debug_assert!(new_range.length() < old_range.length());
        debug_assert!((self.ranges.len() as u64) <= self.max_logical_range_count);
        debug_assert!(
            self.max_range_count - self.max_logical_range_count
                >= if self.is_mod_available { 1 } else { 2 }
        );

        let temp_range = if old_range.begin() == new_range.begin() {
            Range::begin_end(new_range.end(), old_range.end())
        } else {
            Range::begin_end(old_range.begin(), new_range.begin())
        };
        let temp_pmt = control.add_protected_range(self, temp_range);
        let new_pmt = if self.is_mod_available {
            let old_pmt = self.ranges.get_mut(&old_range).unwrap().take();
            control.mod_protected_range(self, old_range, old_pmt, new_range)
        } else {
            let new_pmt = control.add_protected_range(self, new_range);
            let old_pmt = self.ranges.get_mut(&old_range).unwrap().take();
            control.del_protected_range(self, old_range, old_pmt);
            new_pmt
        };
        control.del_protected_range(self, temp_range, temp_pmt);

        self.ranges_bytes -= old_range.length();
        self.ranges.remove(&old_range);
        self.ranges_bytes += new_range.length();
        self.ranges.insert(new_range, new_pmt);

        control.un_use_range(self, temp_range);
    }

    /// Merges two active hardware ranges (`first_range` and `second_range`) into `new_range`,
    /// using `mod_protected_range` when available to avoid needing an extra hardware slot.
    fn merge_hw_ranges(
        &mut self,
        control: &mut impl ProtectedRangesControl,
        first_range: Range,
        second_range: Range,
        new_range: Range,
    ) -> Option<zx::Pmt> {
        if self.is_mod_available {
            let first_pmt = self.ranges.get_mut(&first_range).unwrap().take();
            let new_pmt = control.mod_protected_range(self, first_range, first_pmt, new_range);
            let second_pmt = self.ranges.get_mut(&second_range).unwrap().take();
            control.del_protected_range(self, second_range, second_pmt);
            new_pmt
        } else {
            let new_pmt = control.add_protected_range(self, new_range);
            let first_pmt = self.ranges.get_mut(&first_range).unwrap().take();
            control.del_protected_range(self, first_range, first_pmt);
            let second_pmt = self.ranges.get_mut(&second_range).unwrap().take();
            control.del_protected_range(self, second_range, second_pmt);
            new_pmt
        }
    }

    fn do_op_merge_ranges(
        &mut self,
        control: &mut impl ProtectedRangesControl,
        first_range: Range,
        second_range: Range,
    ) -> bool {
        debug_assert!(!first_range.is_empty());
        debug_assert!(!second_range.is_empty());
        // Adjacent touching ranges are always coalesced immediately, so `do_op_merge_ranges` only
        // runs when there is at least a one-block gap between `first_range` and `second_range`.
        debug_assert!(first_range.end() < second_range.begin());
        debug_assert!(
            self.max_range_count - self.max_logical_range_count
                >= if self.is_mod_available { 0 } else { 1 }
        );

        let gap_going_away = Range::begin_end(first_range.end(), second_range.begin());
        if !control.use_range(self, gap_going_away) {
            return false;
        }

        let new_range = Range::begin_end(first_range.begin(), second_range.end());
        let new_pmt = self.merge_hw_ranges(control, first_range, second_range, new_range);

        self.ranges_bytes -= first_range.length();
        self.ranges.remove(&first_range);
        self.ranges_bytes -= second_range.length();
        self.ranges.remove(&second_range);
        self.ranges_bytes += new_range.length();
        self.ranges.insert(new_range, new_pmt);

        debug_assert!(self.is_dynamic);
        if self.is_dynamic {
            control.zero_protected_sub_range(self, true, gap_going_away);
        }
        true
    }

    fn do_op_split_range(
        &mut self,
        control: &mut impl ProtectedRangesControl,
        range_to_split: Range,
        new_gap_to_stop_using: Range,
    ) {
        // Both `new_left_range` and `new_right_range` may still have ongoing protected DMA, while
        // `new_gap_to_stop_using` is guaranteed to have no ongoing DMA. We temporarily add
        // `new_gap_to_stop_using` as a protected range before modifying or deleting
        // `range_to_split` so that 100% of `range_to_split` is covered by overlapping ranges
        // during the mod/del - preventing the TEE from zeroing or restricting permissions on
        // `range_to_split` and disrupting DMA in `new_left_range` / `new_right_range`. TEE
        // zeroing is deferred to the final `del_protected_range(new_gap_to_stop_using)`, at which
        // point the gap is disjoint from all active ranges.
        debug_assert!(!range_to_split.is_empty());
        debug_assert!(!new_gap_to_stop_using.is_empty());
        debug_assert!(range_to_split.begin() < new_gap_to_stop_using.begin());
        debug_assert!(new_gap_to_stop_using.end() < range_to_split.end());
        debug_assert!((self.ranges.len() as u64) <= self.max_logical_range_count - 1);
        debug_assert!(
            self.max_range_count - self.max_logical_range_count
                >= if self.is_mod_available { 1 } else { 2 }
        );

        let new_left_range =
            Range::begin_end(range_to_split.begin(), new_gap_to_stop_using.begin());
        let new_right_range = Range::begin_end(new_gap_to_stop_using.end(), range_to_split.end());

        let left_pmt = control.add_protected_range(self, new_left_range);
        let gap_pmt = control.add_protected_range(self, new_gap_to_stop_using);
        let right_pmt = if self.is_mod_available {
            let split_pmt = self.ranges.get_mut(&range_to_split).unwrap().take();
            control.mod_protected_range(self, range_to_split, split_pmt, new_right_range)
        } else {
            let right_pmt = control.add_protected_range(self, new_right_range);
            let split_pmt = self.ranges.get_mut(&range_to_split).unwrap().take();
            control.del_protected_range(self, range_to_split, split_pmt);
            right_pmt
        };
        control.del_protected_range(self, new_gap_to_stop_using, gap_pmt);

        self.ranges_bytes -= range_to_split.length();
        self.ranges.remove(&range_to_split);
        self.ranges_bytes += new_left_range.length();
        self.ranges.insert(new_left_range, left_pmt);
        self.ranges_bytes += new_right_range.length();
        self.ranges.insert(new_right_range, right_pmt);

        control.un_use_range(self, new_gap_to_stop_using);
    }

    fn do_op_extend_range_end(
        &mut self,
        control: &mut impl ProtectedRangesControl,
        old_range: Range,
        new_range: Range,
    ) -> bool {
        debug_assert_eq!(old_range.begin(), new_range.begin());
        debug_assert!(new_range.end() > old_range.end());
        if !control.use_range(self, Range::begin_end(old_range.end(), new_range.end())) {
            return false;
        }
        // Since we're only extending the end of a range, deleting `old_range` after adding
        // `new_range` does not need to zero any blocks, so the TEE won't disrupt DMA permissions.
        // Using add/del here uses only 1 transient range (<= 2), so no reason to use mod here.
        let new_pmt = control.add_protected_range(self, new_range);
        let old_pmt = self.ranges.get_mut(&old_range).unwrap().take();
        control.del_protected_range(self, old_range, old_pmt);

        self.ranges_bytes -= old_range.length();
        self.ranges.remove(&old_range);
        self.ranges_bytes += new_range.length();
        self.ranges.insert(new_range, new_pmt);

        self.try_coalesce_adjacent_active_ranges_at(control, new_range.end());
        true
    }

    /// Welds two barely-touching ranges in `self.ranges` at `location`, keeping HW in sync.
    fn try_coalesce_adjacent_active_ranges_at(
        &mut self,
        control: &mut impl ProtectedRangesControl,
        location: u64,
    ) {
        if self.ranges.len() < 2 {
            return;
        }
        let Some((&second_block, _)) = self.ranges.range(Range::begin_length(location, 0)..).next()
        else {
            return;
        };
        if second_block.begin() != location {
            debug_assert!(second_block.begin() > location);
            return;
        }
        let Some((&first_block, _)) = self.ranges.range(..second_block).next_back() else {
            return;
        };
        if first_block.end() != location {
            debug_assert!(first_block.end() < location);
            return;
        }

        let new_range = Range::begin_end(first_block.begin(), second_block.end());
        // Since we use this in the `add_range` path and may already be at
        // `max_logical_range_count + 1`, we use `mod_protected_range` when available.
        let new_pmt = self.merge_hw_ranges(control, first_block, second_block, new_range);
        self.ranges.remove(&first_block);
        self.ranges.remove(&second_block);
        self.ranges.insert(new_range, new_pmt);
    }
}

fn remove_one_multiset(map: &mut BTreeMap<Range, usize>, range: Range) {
    let count = map.get_mut(&range).expect("range must exist in multiset");
    if *count == 1 {
        map.remove(&range);
    } else {
        *count -= 1;
    }
}

fn is_any_internal_overlap(ranges: &BTreeSet<Range>) -> bool {
    let mut last_end = 0;
    for r in ranges {
        if last_end > r.begin() {
            return true;
        }
        last_end = r.end();
    }
    false
}

/// Returns `true` if `a` is completely covered by `b`.
fn is_covered_by(a: Range, b: Range) -> bool {
    b.begin() <= a.begin() && b.end() >= a.end()
}

/// Returns `a - b` in the CSG sense (no negative ranges): `(leftover_left, leftover_right)`.
/// Either or both may be empty depending on which parts of `a` are covered by `b`.
fn subtract_ranges(a: Range, b: Range) -> (Range, Range) {
    debug_assert!(Range::is_overlap(a, b));
    let leftover_left = if b.begin() > a.begin() {
        Range::begin_end(a.begin(), b.begin())
    } else {
        Range::begin_length(a.begin(), 0)
    };
    let leftover_right = if b.end() < a.end() {
        Range::begin_end(b.end(), a.end())
    } else {
        Range::begin_length(a.end(), 0)
    };
    (leftover_left, leftover_right)
}

fn align_requested_range(range: Range, alignment: u64) -> Range {
    let aligned_start =
        check_round_down_u64(range.begin(), alignment).expect("invalid range_granularity");
    let aligned_end =
        check_round_up_u64(range.end(), alignment).expect("aligned_end overflowed u64");
    Range::begin_end(aligned_start, aligned_end)
}

/// Welds two barely-touching ranges in `ranges` at `location` (for pure logical sets like
/// `coalesced_required_ranges`).
fn try_coalesce_adjacent_ranges_in_set(ranges: &mut BTreeSet<Range>, location: u64) {
    if ranges.len() < 2 {
        return;
    }
    let Some(&second_block) = ranges.range(Range::begin_length(location, 0)..).next() else {
        return;
    };
    if second_block.begin() != location {
        debug_assert!(second_block.begin() > location);
        return;
    }
    let Some(&first_block) = ranges.range(..second_block).next_back() else {
        return;
    };
    if first_block.end() != location {
        debug_assert!(first_block.end() < location);
        return;
    }
    let new_range = Range::begin_end(first_block.begin(), second_block.end());
    ranges.remove(&first_block);
    ranges.remove(&second_block);
    ranges.insert(new_range);
}

/// Returns `(first_ge_overlap, first_begin_ge_end)` bounding all ranges in `ranges` that may
/// overlap `range`.
///
/// `first_ge_overlap` is the first range in `ranges` with `r.end() > range.begin()` (or `None` if
/// all ranges end at or before `range.begin()`), relying on `ranges` either being non-overlapping
/// or satisfying the `required_ranges` monotonic-end invariant
/// `(a.begin() <= b.begin()) == (a.end() <= b.end())`.
/// `first_begin_ge_end` is the first range with `r.begin() >= range.end()` (or `None`).
/// Walks `predecessors` (in descending order of `begin`) to find the earliest range whose `end()`
/// extends past `begin`.
fn find_earliest_overlapping_predecessor(
    predecessors: impl Iterator<Item = Range>,
    begin: u64,
) -> Option<Range> {
    let mut start_before = None;
    for r in predecessors {
        if r.end() > begin {
            start_before = Some(r);
        } else {
            break;
        }
    }
    start_before
}

fn potential_overlaps_bounds_set(
    range: Range,
    ranges: &BTreeSet<Range>,
) -> (Option<Range>, Option<Range>) {
    let probe_begin = Range::begin_length(range.begin(), 0);
    let start_before = find_earliest_overlapping_predecessor(
        ranges.range(..probe_begin).rev().copied(),
        range.begin(),
    );
    let first_overlap = start_before.or_else(|| ranges.range(probe_begin..).next().copied());
    let first_begin_ge_end = ranges.range(Range::begin_length(range.end(), 0)..).next().copied();
    (first_overlap, first_begin_ge_end)
}

fn potential_overlaps_set<'a>(
    range: Range,
    ranges: &'a BTreeSet<Range>,
) -> impl DoubleEndedIterator<Item = Range> + 'a {
    let probe_begin = Range::begin_length(range.begin(), 0);
    let start_before = find_earliest_overlapping_predecessor(
        ranges.range(..probe_begin).rev().copied(),
        range.begin(),
    );
    let lower = match start_before {
        Some(r) => Bound::Included(r),
        None => Bound::Included(probe_begin),
    };
    let upper = Bound::Excluded(Range::begin_length(range.end(), 0));
    ranges.range((lower, upper)).copied()
}

fn potential_overlaps_bounds_map<V>(
    range: Range,
    ranges: &BTreeMap<Range, V>,
) -> (Option<Range>, Option<Range>) {
    let probe_begin = Range::begin_length(range.begin(), 0);
    let start_before = find_earliest_overlapping_predecessor(
        ranges.range(..probe_begin).rev().map(|(&r, _)| r),
        range.begin(),
    );
    let first_overlap =
        start_before.or_else(|| ranges.range(probe_begin..).next().map(|(&r, _)| r));
    let first_begin_ge_end =
        ranges.range(Range::begin_length(range.end(), 0)..).next().map(|(&r, _)| r);
    (first_overlap, first_begin_ge_end)
}

fn potential_overlaps_map<'a, V>(
    range: Range,
    ranges: &'a BTreeMap<Range, V>,
) -> impl DoubleEndedIterator<Item = Range> + 'a {
    let probe_begin = Range::begin_length(range.begin(), 0);
    let start_before = find_earliest_overlapping_predecessor(
        ranges.range(..probe_begin).rev().map(|(&r, _)| r),
        range.begin(),
    );
    let lower = match start_before {
        Some(r) => Bound::Included(r),
        None => Bound::Included(probe_begin),
    };
    let upper = Bound::Excluded(Range::begin_length(range.end(), 0));
    ranges.range((lower, upper)).map(|(&r, _)| r)
}

fn find_range_to_delete<V>(
    old_ranges: &BTreeMap<Range, V>,
    new_ranges: &BTreeSet<Range>,
) -> Option<Range> {
    // Find an old range which has no overlap with any new range.
    for &old_range in old_ranges.keys() {
        let found_overlap =
            potential_overlaps_set(old_range, new_ranges).any(|r| Range::is_overlap(old_range, r));
        if !found_overlap {
            return Some(old_range);
        }
    }
    None
}

fn find_range_to_shorten<V>(
    old_ranges: &BTreeMap<Range, V>,
    new_ranges: &BTreeSet<Range>,
) -> Option<(Range, Range)> {
    // Find an old range with a leading or trailing portion not overlapping any new range. If both
    // ends can be shortened, we emit one end at a time so `do_op_shorten_range` only shortens one
    // end per call.
    for &old_range in old_ranges.keys() {
        let mut min_overlapping_begin: Option<u64> = None;
        let mut max_overlapping_end: Option<u64> = None;
        for new_range in potential_overlaps_set(old_range, new_ranges) {
            if !Range::is_overlap(old_range, new_range) {
                continue;
            }
            min_overlapping_begin = Some(match min_overlapping_begin {
                Some(cur) => cur.min(new_range.begin()),
                None => new_range.begin(),
            });
            max_overlapping_end = Some(match max_overlapping_end {
                Some(cur) => cur.max(new_range.end()),
                None => new_range.end(),
            });
        }
        debug_assert_eq!(min_overlapping_begin.is_some(), max_overlapping_end.is_some());
        if let Some(min_begin) = min_overlapping_begin
            && min_begin > old_range.begin()
        {
            return Some((old_range, Range::begin_end(min_begin, old_range.end())));
        }
        if let Some(max_end) = max_overlapping_end
            && max_end < old_range.end()
        {
            return Some((old_range, Range::begin_end(old_range.begin(), max_end)));
        }
    }
    None
}

fn find_best_split<V>(
    old_ranges: &BTreeMap<Range, V>,
    new_ranges: &BTreeSet<Range>,
) -> Option<(Range, Range)> {
    // Find the largest gap in `new_ranges` completely covered by an interior portion (not touching
    // either extreme) of a range in `old_ranges`.
    let mut best_gap: Option<Range> = None;
    let mut best_gap_old_range: Option<Range> = None;
    for &old_range in old_ranges.keys() {
        if old_range.length() <= 2 {
            continue;
        }
        let old_interior = Range::begin_end(old_range.begin() + 1, old_range.end() - 1);
        let mut prev_end: Option<u64> = None;
        for new_range in potential_overlaps_set(old_range, new_ranges) {
            if let Some(pe) = prev_end {
                let new_gap = Range::begin_end(pe, new_range.begin());
                if best_gap.is_none_or(|bg| new_gap.length() > bg.length())
                    && is_covered_by(new_gap, old_interior)
                {
                    best_gap = Some(new_gap);
                    best_gap_old_range = Some(old_range);
                }
            }
            prev_end = Some(new_range.end());
        }
    }
    match (best_gap_old_range, best_gap) {
        (Some(old_r), Some(gap)) => Some((old_r, gap)),
        _ => None,
    }
}

fn find_best_merge<V>(
    old_ranges: &BTreeMap<Range, V>,
    new_ranges: &BTreeSet<Range>,
) -> Option<(Range, Range)> {
    // Find the smallest gap in `old_ranges` that is covered by `new_ranges` (since `new_ranges` is
    // coalesced, a single range in `new_ranges` does the covering).
    let mut best_gap_size: Option<u64> = None;
    let mut best_pair: Option<(Range, Range)> = None;

    let mut prev_range: Option<Range> = None;
    for &old_range in old_ranges.keys() {
        if let Some(prev) = prev_range {
            let old_gap = Range::begin_end(prev.end(), old_range.begin());
            if best_gap_size.is_none_or(|best| old_gap.length() < best) {
                for new_range in potential_overlaps_set(old_gap, new_ranges) {
                    if is_covered_by(old_gap, new_range) {
                        debug_assert!(best_gap_size.is_none_or(|best| old_gap.length() < best));
                        best_gap_size = Some(old_gap.length());
                        best_pair = Some((prev, old_range));
                    }
                }
            }
        }
        prev_range = Some(old_range);
    }
    best_pair
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{RngExt as _, SeedableRng as _};

    fn check_no_overlap(ranges: impl IntoIterator<Item = Range>) {
        let mut prev_end: Option<u64> = None;
        for range in ranges {
            assert_ne!(range.length(), 0);
            if let Some(pe) = prev_end {
                assert!(range.begin() >= pe);
            }
            prev_end = Some(range.end());
        }
    }

    fn check_no_overlap_and_coalesced(ranges: impl IntoIterator<Item = Range>) {
        let mut prev_end: Option<u64> = None;
        for range in ranges {
            assert_ne!(range.length(), 0);
            if let Some(pe) = prev_end {
                assert!(range.begin() > pe);
            }
            prev_end = Some(range.end());
        }
    }

    #[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
    struct TestRange {
        begin: u64,
        length: u64,
    }

    impl TestRange {
        fn begin_length(begin: u64, length: u64) -> Self {
            Self { begin, length }
        }
        fn begin_end(begin: u64, end: u64) -> Self {
            Self { begin, length: end - begin }
        }
        fn end(self) -> u64 {
            self.begin + self.length
        }
        fn is_empty(self) -> bool {
            self.length == 0
        }
        fn overlaps(a: Self, b: Self) -> bool {
            !(a.end() <= b.begin || b.end() <= a.begin)
        }
    }

    struct TestControl {
        max_range_count: u64,
        range_granularity: u64,
        has_mod_protected_range: bool,
        paddr_size: u64,
        paddr_begin: u64,
        max_upper_range_length: u64,

        // Ranges fed into `ProtectedRanges::add_range` / `delete_range` ("top").
        upper_ranges: BTreeSet<TestRange>,
        upper_bitmap: Vec<bool>,
        upper_used: u64,

        // Ranges controlled via `ProtectedRangesControl` ("bottom") via `add_protected_range`,
        // `del_protected_range`, and `mod_protected_range`. `lower_ranges` can have overlap, but
        // won't have exact duplicates.
        lower_ranges: BTreeSet<TestRange>,
        // Counts how many lower ranges overlap each block.
        lower_refcounts: Vec<u64>,
        // Tracks `use_range` / `un_use_range` state. Blocks covered by `use_range` all switch from
        // `false` to `true`, and blocks covered by `un_use_range` all switch from `true` to
        // `false`, but `un_use_range` calls do not need to match prior `use_range` ranges 1-to-1;
        // they need only cover blocks that are currently used (`true`).
        lower_used_bitmap: Vec<bool>,

        seed: u64,
        prng: StdRng,
        sim_fail: bool,
        zeroed_calls: Vec<TestRange>,
    }

    impl TestControl {
        fn new(max_range_count: u64, has_mod_protected_range: bool, sim_fail: bool) -> Self {
            Self::with_granularity(max_range_count, 4, has_mod_protected_range, sim_fail)
        }

        fn with_granularity(
            max_range_count: u64,
            range_granularity: u64,
            has_mod_protected_range: bool,
            sim_fail: bool,
        ) -> Self {
            let paddr_size = 240;
            let paddr_begin = 127 * range_granularity;
            let max_upper_range_length = paddr_size / (max_range_count / 2).max(1);
            let seed: u64 = 0x5EED_CAFE_0000_0001u64
                ^ max_range_count
                ^ (range_granularity << 16)
                ^ u64::from(has_mod_protected_range)
                ^ (u64::from(sim_fail) << 1);
            Self {
                max_range_count,
                range_granularity,
                has_mod_protected_range,
                paddr_size,
                paddr_begin,
                max_upper_range_length,
                upper_ranges: BTreeSet::new(),
                upper_bitmap: vec![false; paddr_size as usize],
                upper_used: 0,
                lower_ranges: BTreeSet::new(),
                lower_refcounts: vec![0; paddr_size as usize],
                lower_used_bitmap: vec![false; paddr_size as usize],
                seed,
                prng: StdRng::seed_from_u64(seed),
                sim_fail,
                zeroed_calls: Vec::new(),
            }
        }

        fn to_test_range(&self, range: Range) -> TestRange {
            TestRange::begin_length(range.begin() - self.paddr_begin, range.length())
        }

        fn from_test_range(&self, range: TestRange) -> Range {
            Range::begin_length(range.begin + self.paddr_begin, range.length)
        }

        fn check_aligned(&self, ranges: impl IntoIterator<Item = Range>) {
            for r in ranges {
                assert_eq!(r.begin() % self.range_granularity, 0);
                assert_eq!(r.length() % self.range_granularity, 0);
            }
        }

        fn check_intra_op_invariants(&self, pr: &ProtectedRanges) {
            assert!(self.upper_used <= self.paddr_size);
            assert!((self.upper_ranges.len() as u64) <= self.paddr_size);

            // Check self-consistency of "upper" data.
            let mut prev_end = 0;
            let mut last_end = 0;
            for &upper_range in &self.upper_ranges {
                for i in prev_end..upper_range.begin {
                    assert!(!self.upper_bitmap[i as usize]);
                }
                for i in upper_range.begin..upper_range.end() {
                    assert!(self.upper_bitmap[i as usize]);
                }
                prev_end = upper_range.end();
                assert!(upper_range.end() > last_end);
                last_end = upper_range.end();
            }
            for i in last_end..self.paddr_size {
                assert!(!self.upper_bitmap[i as usize]);
            }

            // Must always stay under `max_range_count`.
            assert!(
                (self.lower_ranges.len() as u64) <= self.max_range_count,
                "seed={}: lower_ranges.len()={} > max_range_count={}",
                self.seed,
                self.lower_ranges.len(),
                self.max_range_count
            );

            // Every lower range must have only used (not-loaned-to-Zircon) pages.
            for &lower_range in &self.lower_ranges {
                for i in lower_range.begin..lower_range.end() {
                    assert!(self.lower_used_bitmap[i as usize]);
                }
                assert_eq!(lower_range.begin % self.range_granularity, 0);
                assert_eq!(lower_range.end() % self.range_granularity, 0);
            }

            // Verify `required_ranges` alignment and monotonic-end overlap restriction.
            let expanded: Vec<Range> = pr.required_ranges_expanded().collect();
            for &a in &expanded {
                assert_eq!(a.begin() % self.range_granularity, 0);
                assert_eq!(a.length() % self.range_granularity, 0);
            }
            for pair in expanded.windows(2) {
                let a = pair[0];
                let b = pair[1];
                assert_eq!(a.begin() <= b.begin(), a.end() <= b.end());
                assert!(a.end() <= b.begin() || a.end() - b.begin() == self.range_granularity);
            }
        }

        fn check_inter_op_invariants(&self, pr: &ProtectedRanges) {
            self.check_intra_op_invariants(pr);

            let upper_used: u64 = self.upper_ranges.iter().map(|r| r.length).sum();
            assert_eq!(upper_used, self.upper_used);

            // Every offset of each upper range must be covered by at least one lower range.
            for &upper_range in &self.upper_ranges {
                for i in upper_range.begin..upper_range.end() {
                    assert!(self.lower_refcounts[i as usize] >= 1);
                }
            }

            // Between upper ops, lower ranges must be coalesced (no touching or overlapping).
            let mut prev_end: Option<u64> = None;
            for &lower_range in &self.lower_ranges {
                if let Some(pe) = prev_end {
                    assert!(lower_range.begin > pe);
                }
                prev_end = Some(lower_range.end());
            }

            check_no_overlap(pr.requested_ranges().iter().copied());
            // `required_ranges` is allowed to have overlap.
            check_no_overlap_and_coalesced(pr.coalesced_required_ranges().iter().copied());
            check_no_overlap_and_coalesced(pr.interior_unused_ranges().iter().copied());
            check_no_overlap_and_coalesced(pr.largest_interior_unused_ranges().iter().copied());
            check_no_overlap_and_coalesced(pr.goal_ranges().iter().copied());
            check_no_overlap_and_coalesced(pr.ranges().keys().copied());

            self.check_aligned(pr.required_ranges().keys().copied());
            self.check_aligned(pr.coalesced_required_ranges().iter().copied());
            self.check_aligned(pr.interior_unused_ranges().iter().copied());
            self.check_aligned(pr.largest_interior_unused_ranges().iter().copied());
            self.check_aligned(pr.goal_ranges().iter().copied());
            self.check_aligned(pr.ranges().keys().copied());
        }

        fn check_leaks(&self) {
            assert!(self.upper_ranges.is_empty());
            assert!(self.upper_bitmap.iter().all(|&b| !b));
            assert!(self.lower_ranges.is_empty());
            assert!(self.lower_refcounts.iter().all(|&c| c == 0));
            assert!(self.lower_used_bitmap.iter().all(|&b| !b));
        }

        fn check_range_add(&self, range: TestRange) {
            for i in range.begin..range.end() {
                assert!(self.lower_used_bitmap[i as usize]);
            }
            assert!(!range.is_empty());
            assert!(!self.lower_ranges.contains(&range));
        }

        fn check_range_del(&self, range: TestRange) {
            for i in range.begin..range.end() {
                assert!(self.lower_used_bitmap[i as usize]);
            }
            assert!(self.lower_ranges.contains(&range), "seed={}: missing {range:?}", self.seed);
            let mut found_any_needed_zeroing = false;
            for i in range.begin..range.end() {
                assert!(self.lower_refcounts[i as usize] >= 1);
                if self.lower_refcounts[i as usize] == 1 {
                    found_any_needed_zeroing = true;
                }
            }
            if found_any_needed_zeroing {
                for i in range.begin..range.end() {
                    // Must not disrupt ongoing DMA of any upper range.
                    assert!(!self.upper_bitmap[i as usize]);
                    // FW only supports zeroing when no part of the range overlaps another range.
                    assert_eq!(self.lower_refcounts[i as usize], 1);
                }
            }
        }

        fn check_range_mod(&self, old_range: TestRange, new_range: TestRange) {
            assert!(TestRange::overlaps(old_range, new_range));
            assert!(old_range.begin == new_range.begin || old_range.end() == new_range.end());

            if new_range.length < old_range.length {
                let removing = if old_range.begin == new_range.begin {
                    TestRange::begin_end(new_range.end(), old_range.end())
                } else {
                    debug_assert_eq!(old_range.end(), new_range.end());
                    TestRange::begin_end(old_range.begin, new_range.begin)
                };
                let mut found_any_needed_zeroing = false;
                for i in removing.begin..removing.end() {
                    assert!(self.lower_refcounts[i as usize] >= 1);
                    if self.lower_refcounts[i as usize] == 1 {
                        found_any_needed_zeroing = true;
                    }
                }
                if found_any_needed_zeroing {
                    // Never shorten a range such that zeroing is required while overlapping
                    // another lower range.
                    for i in old_range.begin..old_range.end() {
                        assert_eq!(self.lower_refcounts[i as usize], 1);
                    }
                }
            }
        }

        fn add_protected_range_internal(&mut self, range: Range) {
            let test_range = self.to_test_range(range);
            self.check_range_add(test_range);
            self.lower_ranges.insert(test_range);
            for i in test_range.begin..test_range.end() {
                self.lower_refcounts[i as usize] += 1;
            }
        }

        fn del_protected_range_internal(&mut self, range: Range) {
            let test_range = self.to_test_range(range);
            self.check_range_del(test_range);
            assert!(self.lower_ranges.remove(&test_range));
            for i in test_range.begin..test_range.end() {
                self.lower_refcounts[i as usize] -= 1;
            }
        }

        fn add(&mut self, pr: &mut ProtectedRanges, range: TestRange) {
            assert!(range.begin < self.paddr_size);
            assert!(range.end() <= self.paddr_size);
            self.check_inter_op_invariants(pr);
            let converted = self.from_test_range(range);
            if !pr.add_range(self, converted) {
                return;
            }
            self.upper_ranges.insert(range);
            for i in range.begin..range.end() {
                assert!(!self.upper_bitmap[i as usize]);
                self.upper_bitmap[i as usize] = true;
            }
            self.upper_used += range.length;
            self.check_inter_op_invariants(pr);
        }

        fn remove(&mut self, pr: &mut ProtectedRanges, range: TestRange) {
            assert!(range.begin < self.paddr_size);
            assert!(range.end() <= self.paddr_size);
            assert!(self.upper_ranges.remove(&range));
            for i in range.begin..range.end() {
                assert!(self.upper_bitmap[i as usize]);
                self.upper_bitmap[i as usize] = false;
            }
            assert!(self.upper_used >= range.length);
            self.upper_used -= range.length;
            self.check_inter_op_invariants(pr);
            let converted = self.from_test_range(range);
            pr.delete_range(self, converted);
            self.check_inter_op_invariants(pr);
        }

        fn add_random_range(&mut self, pr: &mut ProtectedRanges) {
            self.check_inter_op_invariants(pr);
            let target_offset_within_unused =
                self.prng.random_range(0..(self.paddr_size - self.upper_used));
            let mut offset_within_unused = 0;
            let mut begin = self.paddr_size;
            for i in 0..self.paddr_size {
                if self.upper_bitmap[i as usize] {
                    continue;
                }
                if offset_within_unused == target_offset_within_unused {
                    begin = i;
                    break;
                }
                offset_within_unused += 1;
            }
            assert!(begin < self.paddr_size);
            let next_begin =
                self.upper_ranges.range(TestRange::begin_length(begin, 0)..).next().copied();
            let mut last_valid_end = self.paddr_size;
            if let Some(nb) = next_begin {
                assert!(begin < nb.begin);
                last_valid_end = nb.begin;
            }
            if last_valid_end - begin > self.max_upper_range_length {
                last_valid_end = begin + self.max_upper_range_length;
            }
            let length = self.prng.random_range(1..=(last_valid_end - begin));
            self.add(pr, TestRange::begin_length(begin, length));
            self.check_inter_op_invariants(pr);
        }

        fn remove_random_range(&mut self, pr: &mut ProtectedRanges) {
            self.check_inter_op_invariants(pr);
            assert!(!self.upper_ranges.is_empty());
            let target_which_used = self.prng.random_range(0..self.upper_used);
            let mut which_used = 0;
            let mut to_remove_offset = self.paddr_size;
            for i in 0..self.paddr_size {
                if !self.upper_bitmap[i as usize] {
                    continue;
                }
                if which_used == target_which_used {
                    to_remove_offset = i;
                    break;
                }
                which_used += 1;
            }
            assert!(to_remove_offset < self.paddr_size);
            let probe = TestRange::begin_length(to_remove_offset, u64::MAX);
            let to_remove = *self
                .upper_ranges
                .range((Bound::Unbounded, Bound::Included(probe)))
                .next_back()
                .unwrap();
            self.remove(pr, to_remove);
            self.check_inter_op_invariants(pr);
        }

        fn incremental_optimization(&mut self, pr: &mut ProtectedRanges) {
            self.check_inter_op_invariants(pr);
            pr.step_toward_optimal_ranges(self);
            self.check_inter_op_invariants(pr);
        }
    }

    impl ProtectedRangesControl for TestControl {
        fn is_dynamic(&self) -> bool {
            true
        }
        fn max_range_count(&self) -> u64 {
            self.max_range_count
        }
        fn range_granularity(&self) -> u64 {
            self.range_granularity
        }
        fn has_mod_protected_range(&self) -> bool {
            self.has_mod_protected_range
        }
        fn base(&self) -> u64 {
            self.paddr_begin
        }
        fn size(&self) -> u64 {
            self.paddr_size
        }

        fn add_protected_range(&mut self, pr: &ProtectedRanges, range: Range) -> Option<zx::Pmt> {
            self.check_intra_op_invariants(pr);
            self.add_protected_range_internal(range);
            self.check_intra_op_invariants(pr);
            None
        }

        fn del_protected_range(
            &mut self,
            pr: &ProtectedRanges,
            range: Range,
            _pmt: Option<zx::Pmt>,
        ) {
            self.check_intra_op_invariants(pr);
            self.del_protected_range_internal(range);
            self.check_intra_op_invariants(pr);
        }

        fn mod_protected_range(
            &mut self,
            pr: &ProtectedRanges,
            old_range: Range,
            _old_pmt: Option<zx::Pmt>,
            new_range: Range,
        ) -> Option<zx::Pmt> {
            self.check_intra_op_invariants(pr);
            let test_old = self.to_test_range(old_range);
            let test_new = self.to_test_range(new_range);
            self.check_range_mod(test_old, test_new);

            // Add before delete so we don't trigger spurious zeroing checks on overlapping bytes;
            // intentionally skip range-count check in between since this add/del emulates HW mod.
            self.add_protected_range_internal(new_range);
            self.del_protected_range_internal(old_range);

            self.check_intra_op_invariants(pr);
            None
        }

        fn zero_protected_sub_range(
            &mut self,
            pr: &ProtectedRanges,
            _is_covering_range_explicit: bool,
            range: Range,
        ) {
            self.check_intra_op_invariants(pr);
            let test_range = self.to_test_range(range);
            self.zeroed_calls.push(test_range);
            let probe = TestRange::begin_length(test_range.begin, u64::MAX);
            let covering_range_lower = *self
                .lower_ranges
                .range((Bound::Unbounded, Bound::Included(probe)))
                .next_back()
                .expect("zero_protected_sub_range() must have a covering lower range");
            assert!(covering_range_lower.end() >= test_range.end());
            assert!(covering_range_lower.begin <= test_range.begin);
            for &r in &self.lower_ranges {
                if r == covering_range_lower {
                    continue;
                }
                if r.end() <= test_range.begin || r.begin >= test_range.end() {
                    continue;
                }
                panic!(
                    "zero_protected_sub_range() called on range that overlaps more than one protected range"
                );
            }
            self.check_intra_op_invariants(pr);
        }

        fn use_range(&mut self, pr: &ProtectedRanges, range: Range) -> bool {
            self.check_intra_op_invariants(pr);
            if self.sim_fail && self.prng.random_range(0..100u32) < 5 {
                return false;
            }
            let test_range = self.to_test_range(range);
            for i in test_range.begin..test_range.end() {
                assert!(!self.lower_used_bitmap[i as usize]);
                self.lower_used_bitmap[i as usize] = true;
            }
            self.check_intra_op_invariants(pr);
            true
        }

        fn un_use_range(&mut self, pr: &ProtectedRanges, range: Range) {
            self.check_intra_op_invariants(pr);
            let test_range = self.to_test_range(range);
            for i in test_range.begin..test_range.end() {
                assert!(self.lower_used_bitmap[i as usize]);
                self.lower_used_bitmap[i as usize] = false;
            }
            self.check_intra_op_invariants(pr);
        }
    }

    // "Mini" stress unit test (short enough for CQ, isolated from the rest of sysmem, securemem
    // driver, TEE, BL32, and HW).
    //
    // Verifies functional correctness - that all inter-op and intra-op invariants hold across
    // random sequences of add, delete, and incremental optimization steps (with simulated
    // `use_range` failures) - rather than optimality, so tweaking which ranges are chosen to fix
    // up first for optimization reasons will not break this test. Specific optimizations are
    // validated by targeted unit tests.
    #[fuchsia::test]
    fn mini_stress() {
        for has_mod in [true, false] {
            let mut control = TestControl::new(9, has_mod, true);
            let mut pr = ProtectedRanges::new(&control, false);
            control.check_inter_op_invariants(&pr);

            const ITERATIONS: u64 = 2000;
            for _ in 0..ITERATIONS {
                match control.prng.random_range(0..100u32) {
                    0..=39 => {
                        assert!(control.upper_used <= control.paddr_size);
                        if control.upper_used < control.paddr_size {
                            control.add_random_range(&mut pr);
                        }
                    }
                    40..=79 => {
                        if !control.upper_ranges.is_empty() {
                            control.remove_random_range(&mut pr);
                        }
                    }
                    80..=99 => {
                        control.incremental_optimization(&mut pr);
                    }
                    _ => unreachable!(),
                }
            }

            while !control.upper_ranges.is_empty() {
                control.remove_random_range(&mut pr);
            }
            control.check_inter_op_invariants(&pr);
            control.check_leaks();
        }
    }

    // Regression test for https://fxbug.dev/42058180 (formerly bug 105541).
    //
    // The conditions for this bug do not tend to come up when adding/removing ranges randomly, so
    // we repro/regression-test it directly here:
    // * Create a situation where a `goal_range` spans across multiple current ranges so that
    //   `step_toward_optimal_ranges_internal(control, false)` will not delete a current range
    //   covered by the `goal_range` when its corresponding requested range is deleted (ensuring
    //   the gap left after deletion is still smaller than the other gaps left uncovered by
    //   `goal_ranges`, so the `goal_range` does not split).
    // * Then call `add_range` with `begin < B.begin()` (so the previous range is A prior to B) and
    //   `end > B.end()`, so extending A must extend past `B.end()` - which fails if B was not
    //   deleted during `fixup_ranges_during_delete` despite having no overlapping
    //   `coalesced_required_ranges`.
    // * Current ranges must be separated by gaps to prevent coalescing, and max current ranges
    //   must exist continuously during setup so the covering range does not split during deletion.
    //
    // After setup:
    //   goal ranges:
    //   0000000......1......2......3...... etc  (note 6 dots vs. 5 interior 0s)
    //   current ranges (and aligned requested ranges):
    //   0.1.2.3......4......5......6...... etc
    //   (some current ranges after the first grouping are spanned due to `max_range_count`)
    //
    // Then we delete requested range 2 (which stays in `ranges` if the bug is present) and add a
    // range starting just after 1 and ending just before 3 (and after 2). If the bug is present,
    // the new current range stops at the end of 2 instead of just before 3, breaking
    // `zero_protected_sub_range()`.
    #[fuchsia::test]
    fn repro_105541() {
        let mut control = TestControl::new(9, true, false);
        let mut pr = ProtectedRanges::new(&control, false);
        control.check_inter_op_invariants(&pr);

        let gran = control.range_granularity;
        let max_rc = control.max_range_count;

        // Setup: the first 4 ranges, positionally (`0.1.2.3`).
        for i in 0..4 {
            control.add(&mut pr, TestRange::begin_length(2 * i * gran, gran));
        }
        // -2 is 1 held in reserve by `ProtectedRanges`, 1 because first 4 act as a goal range.
        for i in 0..(max_rc - 2) {
            if i != 0 {
                // temp
                control.add(&mut pr, TestRange::begin_length((7 + 7 * i) * gran, 6 * gran));
            }
            control.add(&mut pr, TestRange::begin_length((7 + 6 + 7 * i) * gran, gran));
        }
        for _ in 0..(3 * max_rc) {
            control.incremental_optimization(&mut pr);
        }
        // Goal ranges and current ranges:
        // 0.1.2.3......4tttttt5tttttt6tttttt etc

        // Remove temp ranges to get goal ranges to cover the first group of 4 instead.
        for i in 1..(max_rc - 2) {
            control.remove(&mut pr, TestRange::begin_length((7 + 7 * i) * gran, 6 * gran));
        }

        // Intentionally don't do `incremental_optimization` here.
        // Goal ranges:
        // 0000000......4......5......6...... etc
        // Current ranges:
        // 0.1.2.3......4......55555555?????? or similar

        // Delete requested range 2.
        control.remove(&mut pr, TestRange::begin_length(4 * gran, gran));

        // Create requested range beginning just after 1 and ending just before 3. If the bug is
        // present then requested range 2 is gone while current range 2 is still present, and
        // `zero_protected_sub_range()` panics.
        control.add(&mut pr, TestRange::begin_length(3 * gran, 3 * gran));

        control.check_inter_op_invariants(&pr);
        while !control.upper_ranges.is_empty() {
            control.remove_random_range(&mut pr);
        }
        control.check_inter_op_invariants(&pr);
        control.check_leaks();
    }

    #[fuchsia::test]
    fn merge_zeroes_gap() {
        // `max_range_count = 3` gives `max_logical_range_count = 2` (since `has_mod` is true).
        let mut control = TestControl::new(3, true, false);
        let mut pr = ProtectedRanges::new(&control, false);
        control.check_inter_op_invariants(&pr);

        let gran = control.range_granularity;
        control.zeroed_calls.clear();

        // Add range 1 at [4 * gran, gran) (highest address)
        control.add(&mut pr, TestRange::begin_length(4 * gran, gran));
        assert_eq!(control.zeroed_calls.len(), 1);
        assert_eq!(control.zeroed_calls[0].begin, 4 * gran);
        assert_eq!(control.zeroed_calls[0].length, gran);

        // Add range 2 at [2 * gran, gran)
        control.add(&mut pr, TestRange::begin_length(2 * gran, gran));
        assert_eq!(control.zeroed_calls.len(), 2);
        assert_eq!(control.zeroed_calls[1].begin, 2 * gran);
        assert_eq!(control.zeroed_calls[1].length, gran);

        control.zeroed_calls.clear();

        // Add range 3 at [0, gran) (lowest address), exceeding `max_logical_range_count` (2) and
        // triggering `do_op_merge_ranges` for one of the gaps.
        control.add(&mut pr, TestRange::begin_length(0, gran));

        let gap1_zeroed = control.zeroed_calls.iter().any(|c| c.begin == gran && c.length == gran);
        let gap2_zeroed =
            control.zeroed_calls.iter().any(|c| c.begin == 3 * gran && c.length == gran);
        assert!(gap1_zeroed || gap2_zeroed);

        control.check_inter_op_invariants(&pr);
        while !control.upper_ranges.is_empty() {
            control.remove_random_range(&mut pr);
        }
        control.check_inter_op_invariants(&pr);
        control.check_leaks();
    }

    #[fuchsia::test]
    fn for_unprotected_ranges_reports_exterior_and_interior_gaps() {
        let mut control = TestControl::new(9, true, false);
        let mut pr = ProtectedRanges::new(&control, false);
        let base = control.base();
        let size = control.size();
        let gran = control.range_granularity;

        // Empty: entire pool is unprotected.
        let mut gaps = Vec::new();
        pr.for_unprotected_ranges(|r| gaps.push(r));
        assert_eq!(gaps, vec![Range::begin_length(base, size)]);

        // Add two disjoint ranges: [4*gran, 5*gran) and [8*gran, 9*gran).
        control.add(&mut pr, TestRange::begin_length(8 * gran, gran));
        control.add(&mut pr, TestRange::begin_length(4 * gran, gran));
        gaps.clear();
        pr.for_unprotected_ranges(|r| gaps.push(r));
        assert_eq!(
            gaps,
            vec![
                Range::begin_end(base, base + 4 * gran),
                Range::begin_end(base + 5 * gran, base + 8 * gran),
                Range::begin_end(base + 9 * gran, base + size),
            ]
        );

        // Partial window overlapping only middle + right exterior gap.
        gaps.clear();
        pr.for_unprotected_ranges_overlapping_range(
            Range::begin_end(base + 6 * gran, base + 10 * gran),
            |r| gaps.push(r),
        );
        assert_eq!(
            gaps,
            vec![
                Range::begin_end(base + 6 * gran, base + 8 * gran),
                Range::begin_end(base + 9 * gran, base + 10 * gran),
            ]
        );

        while !control.upper_ranges.is_empty() {
            control.remove_random_range(&mut pr);
        }
        control.check_leaks();
    }

    #[fuchsia::test]
    fn range_granularity_one_split_handles_short_ranges() {
        // `max_range_count = 4` with `has_mod = true` gives `max_logical_range_count = 3`.
        let mut control = TestControl::with_granularity(4, 1, true, false);
        let mut pr = ProtectedRanges::new(&control, false);

        // Place length-1 and length-2 ranges alongside a merged span that requires splitting:
        // - [0, 1) (length 1)
        // - [2, 4) (length 2)
        // - [10, 11) and [20, 21) (4 disjoint ranges > max_logical_range_count = 3, forcing merge)
        control.add(&mut pr, TestRange::begin_length(10, 1));
        control.add(&mut pr, TestRange::begin_length(20, 1));
        control.add(&mut pr, TestRange::begin_length(2, 2));
        control.add(&mut pr, TestRange::begin_length(0, 1));

        // Step toward optimal ranges while length-1 and length-2 ranges exist in `pr.ranges()`.
        while !pr.step_toward_optimal_ranges(&mut control) {
            control.check_inter_op_invariants(&pr);
        }

        // Remove [2, 4) so the spanned range [0, 4) -> [0, 1) or interior split is exercised while
        // length-1 ranges remain present, then add [4, 5) to force a split when another range has
        // length 1.
        control.remove(&mut pr, TestRange::begin_length(2, 2));
        control.add(&mut pr, TestRange::begin_length(4, 1));
        control.add(&mut pr, TestRange::begin_length(30, 1));
        control.remove(&mut pr, TestRange::begin_length(30, 1));
        while !pr.step_toward_optimal_ranges(&mut control) {
            control.check_inter_op_invariants(&pr);
        }

        while !control.upper_ranges.is_empty() {
            control.remove_random_range(&mut pr);
        }
        control.check_leaks();
    }

    #[fuchsia::test]
    fn disable_dynamic_covers_full_pool_and_ignores_subsequent_ops() {
        let mut control = TestControl::new(4, true, false);
        let mut pr = ProtectedRanges::new(&control, /*disable_dynamic=*/ true);
        let base = control.base();
        let size = control.size();

        assert!(pr.add_range(&mut control, Range::begin_length(base, 16)));
        assert_eq!(pr.ranges().len(), 1);
        assert!(pr.ranges().contains_key(&Range::begin_length(base, size)));

        // Subsequent `add_range` and `delete_range` are no-ops; full pool stays covered.
        assert!(pr.add_range(&mut control, Range::begin_length(base + 32, 16)));
        pr.delete_range(&mut control, Range::begin_length(base, 16));
        assert_eq!(pr.ranges().len(), 1);
        assert!(pr.ranges().contains_key(&Range::begin_length(base, size)));

        // `for_unprotected_ranges` yields nothing while the full pool is covered.
        let mut unprotected = Vec::new();
        pr.for_unprotected_ranges_overlapping_range(Range::begin_length(base, size), |r| {
            unprotected.push(r);
        });
        assert!(unprotected.is_empty());

        // Clean up active range before drop.
        let _ = pr.discard_all_ranges();
    }

    #[fuchsia::test]
    fn discard_all_ranges_and_efficiency_metrics() {
        let mut control = TestControl::with_granularity(4, 16, true, false);
        let mut pr = ProtectedRanges::new(&control, false);
        let size = control.size();

        // Initially nothing is covered -> 100% loanable.
        assert_eq!(pr.get_loanable_bytes(), size);
        assert_eq!(pr.get_loanable_ratio(), 1.0);
        assert_eq!(pr.get_efficiency(), 1.0);

        // Allocate an 8-byte range inside a 16-byte granularity block: 8 bytes requested, 16 bytes
        // covered.
        control.add(&mut pr, TestRange::begin_length(0, 8));
        assert_eq!(pr.get_loanable_bytes(), size - 16);
        assert!((pr.get_loanable_ratio() - ((size - 16) as f64 / size as f64)).abs() < 1e-9);
        assert!((pr.get_efficiency() - ((size - 16) as f64 / (size - 8) as f64)).abs() < 1e-9);

        // `discard_all_ranges()` clears active ranges and resets `ranges_bytes` to 0.
        let _ = pr.discard_all_ranges();
        assert!(pr.ranges().is_empty());
        assert_eq!(pr.get_loanable_bytes(), size);
    }

    #[fuchsia::test]
    fn small_max_range_count_falls_back_to_non_dynamic_without_underflow() {
        for max_rc in [1u64, 2] {
            for has_mod in [false, true] {
                let mut control = TestControl::with_granularity(max_rc, 16, has_mod, false);
                let mut pr = ProtectedRanges::new(&control, false);
                let base = control.base();
                let size = control.size();
                assert!(pr.add_range(&mut control, Range::begin_length(base, 16)));
                if max_rc < if has_mod { 2 } else { 3 } {
                    // Non-dynamic fallback covers the whole pool.
                    assert!(pr.ranges().contains_key(&Range::begin_length(base, size)));
                } else {
                    // `max_rc == 2 && has_mod == true` is valid dynamic (`max_logical == 1`).
                    assert!(pr.ranges().contains_key(&Range::begin_length(base, 16)));
                }
                let _ = pr.discard_all_ranges();
            }
        }
    }

    #[fuchsia::test]
    fn get_efficiency_handles_zero_unused_bytes_without_nan() {
        // 100%-allocated pool: `un_used_bytes == 0` -> efficiency `1.0` (no unloanable unused
        // pages, not `NaN`), loanable ratio `0.0`.
        let mut control = TestControl::new(4, true, false);
        let mut pr = ProtectedRanges::new(&control, false);
        let full_pool = TestRange::begin_length(0, control.size());
        control.add(&mut pr, full_pool);
        assert_eq!(pr.get_efficiency(), 1.0);
        assert!(!pr.get_efficiency().is_nan());
        assert_eq!(pr.get_loanable_ratio(), 0.0);
        control.remove(&mut pr, full_pool);
        control.check_leaks();

        // Zero-sized pool: `size == 0` -> efficiency `1.0` and loanable ratio `1.0` (not `NaN`).
        struct ZeroSizeControl;
        impl ProtectedRangesControl for ZeroSizeControl {
            fn is_dynamic(&self) -> bool {
                true
            }
            fn max_range_count(&self) -> u64 {
                4
            }
            fn range_granularity(&self) -> u64 {
                4096
            }
            fn has_mod_protected_range(&self) -> bool {
                true
            }
            fn base(&self) -> u64 {
                0
            }
            fn size(&self) -> u64 {
                0
            }
            fn add_protected_range(&mut self, _pr: &ProtectedRanges, _r: Range) -> Option<zx::Pmt> {
                unreachable!()
            }
            fn del_protected_range(
                &mut self,
                _pr: &ProtectedRanges,
                _r: Range,
                _p: Option<zx::Pmt>,
            ) {
                unreachable!()
            }
            fn zero_protected_sub_range(&mut self, _pr: &ProtectedRanges, _e: bool, _r: Range) {
                unreachable!()
            }
            fn use_range(&mut self, _pr: &ProtectedRanges, _r: Range) -> bool {
                unreachable!()
            }
            fn un_use_range(&mut self, _pr: &ProtectedRanges, _r: Range) {
                unreachable!()
            }
        }
        let zero_pr = ProtectedRanges::new(&ZeroSizeControl, false);
        assert_eq!(zero_pr.get_efficiency(), 1.0);
        assert!(!zero_pr.get_efficiency().is_nan());
        assert_eq!(zero_pr.get_loanable_ratio(), 1.0);
        assert!(!zero_pr.get_loanable_ratio().is_nan());
    }
}
