// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Physically contiguous and hardware-protected pooled memory allocator (`ContiguousPooledMemoryAllocator`).
//!
//! Manages a pre-allocated contiguous or physical VMO, subdividing it via [`RegionBookkeeper`]
//! into slice child VMOs. Supports:
//! * External and per-allocation internal guard pages with periodic verification.
//! * Unused-page DMA-write-after-free pattern checking + page loaning (`ZX_VMO_OP_DECOMMIT` /
//!   `ZX_VMO_OP_COMMIT`) for unused pages not covered by HW protection ranges.
//! * Dynamic or static HW protected-range management via [`ProtectedRanges`] and
//!   [`ProtectedRangesControl`], with periodic incremental optimization.
//! * Inspect metrics, Cobalt unused-page telemetry, Feedback DMA-corruption annotations, and
//!   Fuchsia trace counters/observers.

use crate::memory_allocator::{
    DestroyCallbacks, MemoryAllocator, MemoryAllocatorOwner, next_allocator_id,
};
use crate::protected_ranges::{ProtectedRanges, ProtectedRangesControl, Range};
use crate::region_bookkeeper::{Region, RegionBookkeeper};
use crate::utils::{check_round_down_u64, check_round_up_u64};
use fidl_fuchsia_hardware_sysmem as fhw_sysmem;
use fidl_fuchsia_sysmem2 as fsysmem2;
use fuchsia_async as fasync;
use fuchsia_inspect as inspect;
use fuchsia_inspect::{NumericProperty as _, Property as _};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::ptr::NonNull;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

const GUARD_CHECK_INTERVAL: zx::MonotonicDuration = zx::MonotonicDuration::from_seconds(5);
const MIB: u64 = 1024 * 1024;
// Split up the unused page check into relatively small pieces to avoid spiking the CPU or causing
// latency spikes for normal sysmem requests.
const UNUSED_CHECK_PARTIAL_COUNT: u64 = 64;
// Typically we pattern 1 page per pattern period and vary the period to tune the patterned
// fraction, while keeping the page count easy to adjust if needed to catch a suspected issue
// faster.
const UNUSED_TO_PATTERN_PAGES: u64 = 1;
const NUM_DELETED_REGIONS: usize = 512;

/// Default full cycle period for scanning unused pages across the pool.
pub const DEFAULT_UNUSED_PAGE_CHECK_CYCLE_PERIOD: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(600);
/// Period for re-checking recently freed regions to catch DMA write-after-free quickly.
pub const UNUSED_RECENTLY_PAGE_CHECK_PERIOD: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(2);
/// Age threshold below which a deleted region is considered "recently unused".
pub const UNUSED_RECENTLY_AGE_THRESHOLD: zx::MonotonicDuration =
    zx::MonotonicDuration::from_seconds(5);
/// Minimum interval between incremental `ProtectedRanges::step_toward_optimal_ranges` steps.
pub const STEP_TOWARD_OPTIMAL_PROTECTED_RANGES_PERIOD: zx::MonotonicDuration =
    zx::MonotonicDuration::from_millis(1000);
/// Default denominator for unused guard pattern spacing: keep < 1% (1/128) of unused pages
/// patterned while loaning the rest back to Zircon.
pub const UNUSED_GUARD_PATTERN_PERIOD_PAGES: u64 = 128;

static NEXT_COUNTER_ID: AtomicU64 = AtomicU64::new(0);

fn build_heap_properties(
    is_cpu_accessible: bool,
    is_ever_zircon_accessible: bool,
) -> fhw_sysmem::HeapProperties {
    fhw_sysmem::HeapProperties {
        coherency_domain_support: Some(fhw_sysmem::CoherencyDomainSupport {
            cpu_supported: Some(is_cpu_accessible),
            ram_supported: Some(is_cpu_accessible),
            inaccessible_supported: Some(true),
            ..Default::default()
        }),
        // New buffers do need to be zeroed (regardless of `is_ever_cpu_accessible` and
        // `is_always_cpu_accessible`), and we do the zeroing in `ContiguousPooledMemoryAllocator`,
        // either via Zircon's zeroing of reclaimed pages or our own zeroing of just-checked pattern
        // pages. So we set `need_clear = true` and return `true` from
        // `is_already_cleared_on_allocate()`. For secure buffers, these are always cleared via the
        // TEE even if some pages were cleared by Zircon page reclaim, since HW scrambling could
        // make REE zeroes look non-zero to a protected device.
        // The exception is if Zircon can never access the buffer (e.g. physical VMO for VDEC).
        need_clear: Some(is_ever_zircon_accessible),
        // `is_cpu_accessible == true`: caller helps with cache flushing after allocation.
        // `is_cpu_accessible == false`: the TEE flushes after zeroing; we must not flush from the
        // REE since it could cause HW errors.
        need_flush: Some(is_cpu_accessible),
        ..Default::default()
    }
}

/// Owns the root-VMAR mapping of the contiguous/protected pool VMO strictly as a raw pointer.
///
/// **Memory aliasing safety invariant:** We NEVER construct `&[u8]` or `&mut [u8]` references over
/// the mapped pool memory, because other processes and DMA engines may concurrently read or write
/// pages in the pool VMO (violating Rust's reference aliasing rules), and pages may be
/// hardware-protected by the TEE at any time outside explicitly known unprotected sub-ranges. All
/// accesses go through raw pointer operations (`write_bytes`, `read_volatile`, `write_volatile`).
struct PoolMapping {
    ptr: NonNull<u8>,
    size: usize,
}

impl PoolMapping {
    fn map(vmo: &zx::Vmo, size: u64) -> Result<Self, zx::Status> {
        let size_usize = usize::try_from(size).map_err(|_| zx::Status::INVALID_ARGS)?;
        let flags = zx::VmarFlags::PERM_READ | zx::VmarFlags::PERM_WRITE | zx::VmarFlags::MAP_RANGE;
        let addr = fuchsia_runtime::vmar_root_self().map(0, vmo, 0, size_usize, flags)?;
        let ptr = NonNull::new(addr as *mut u8).ok_or(zx::Status::INTERNAL)?;
        Ok(Self { ptr, size: size_usize })
    }

    /// Reads a single 64-bit word at `offset` using an aligned volatile load, avoiding `memcpy`
    /// unaligned access faults on uncached aarch64 mappings.
    ///
    /// # Safety
    /// Caller must ensure `offset` is 8-byte aligned, `[offset, offset + 8)` is within the pool
    /// mapping, committed, and not currently HW-protected.
    unsafe fn read_volatile_u64(&self, offset: usize) -> u64 {
        assert!(offset.checked_add(std::mem::size_of::<u64>()).is_some_and(|end| end <= self.size));
        assert_eq!(offset % std::mem::size_of::<u64>(), 0);
        // SAFETY: Alignment and bounds checked above; `self.ptr` is page-aligned (from
        // `zx_vmar_map`), so `ptr + offset` is 8-byte aligned. Caller guarantees the target word is
        // committed and not HW-protected.
        unsafe { std::ptr::read_volatile(self.ptr.as_ptr().add(offset) as *const u64) }
    }

    /// Copies `words` to `[offset, offset + words.len() * 8)` via `copy_nonoverlapping`
    /// (only valid on cached mappings, enabling `memcpy` vectorization).
    ///
    /// # Safety
    /// Caller must ensure the mapping is cached (`is_always_cpu_accessible == true`), committed,
    /// `offset` is 8-byte aligned, and sysmem has exclusive non-aliasing access to the target
    /// range with no concurrent DMA or other CPU access.
    unsafe fn copy_from_u64_slice(&self, offset: usize, words: &[u64]) {
        let byte_len = words.len().checked_mul(std::mem::size_of::<u64>()).expect("len overflow");
        assert!(offset.checked_add(byte_len).is_some_and(|end| end <= self.size));
        assert_eq!(offset % std::mem::size_of::<u64>(), 0);
        // SAFETY: Alignment and bounds checked above; `self.ptr` is page-aligned (from
        // `zx_vmar_map`), and `words` lives outside the pool mapping so ranges do not overlap.
        unsafe {
            let dst = self.ptr.as_ptr().add(offset) as *mut u64;
            std::ptr::copy_nonoverlapping(words.as_ptr(), dst, words.len());
        }
    }

    /// Writes `words` to `[offset, offset + words.len() * 8)` using aligned volatile 64-bit
    /// stores with bounds and alignment checks hoisted out of the loop, avoiding `memcpy`
    /// unaligned access faults on uncached aarch64 mappings.
    ///
    /// # Safety
    /// Caller must ensure `offset` is 8-byte aligned, `[offset, offset + words.len() * 8)` is
    /// within the pool mapping, committed, and not currently HW-protected.
    unsafe fn write_volatile_u64_slice(&self, offset: usize, words: &[u64]) {
        let byte_len = words.len().checked_mul(std::mem::size_of::<u64>()).expect("len overflow");
        assert!(offset.checked_add(byte_len).is_some_and(|end| end <= self.size));
        assert_eq!(offset % std::mem::size_of::<u64>(), 0);
        // SAFETY: Alignment and bounds checked above; `self.ptr` is page-aligned (from
        // `zx_vmar_map`), so `dst.add(i)` is 8-byte aligned and in bounds.
        unsafe {
            let dst = self.ptr.as_ptr().add(offset) as *mut u64;
            for (i, &word) in words.iter().enumerate() {
                std::ptr::write_volatile(dst.add(i), word);
            }
        }
    }

    /// Compares `[offset, offset + expected.len() * 8)` against `expected` using bulk slice
    /// comparison (only valid on cached mappings, enabling `memcmp` vectorization).
    ///
    /// # Safety
    /// Caller must ensure the mapping is cached (`is_always_cpu_accessible == true`), committed,
    /// `offset` is 8-byte aligned, and no concurrent CPU or DMA write modifies the target range
    /// during the comparison.
    unsafe fn eq_u64_slice(&self, offset: usize, expected: &[u64]) -> bool {
        let byte_len =
            expected.len().checked_mul(std::mem::size_of::<u64>()).expect("len overflow");
        assert!(offset.checked_add(byte_len).is_some_and(|end| end <= self.size));
        assert_eq!(offset % std::mem::size_of::<u64>(), 0);
        // SAFETY: Alignment and bounds checked above; `self.ptr` is page-aligned (from
        // `zx_vmar_map`), and caller guarantees a cached committed range with no concurrent writes.
        let actual = unsafe {
            std::slice::from_raw_parts(self.ptr.as_ptr().add(offset) as *const u64, expected.len())
        };
        actual == expected
    }

    /// Compares `[offset, offset + expected.len() * 8)` against `expected` using aligned volatile
    /// 64-bit loads with bounds and alignment checks hoisted out of the loop, avoiding unaligned
    /// `memcmp` faults on uncached aarch64 mappings.
    ///
    /// # Safety
    /// Caller must ensure `offset` is 8-byte aligned, `[offset, offset + expected.len() * 8)` is
    /// within the pool mapping, committed, and not currently HW-protected.
    unsafe fn eq_volatile_u64_slice(&self, offset: usize, expected: &[u64]) -> bool {
        let byte_len =
            expected.len().checked_mul(std::mem::size_of::<u64>()).expect("len overflow");
        assert!(offset.checked_add(byte_len).is_some_and(|end| end <= self.size));
        assert_eq!(offset % std::mem::size_of::<u64>(), 0);
        // SAFETY: Alignment and bounds checked above; `self.ptr` is page-aligned (from
        // `zx_vmar_map`), so `src.add(i)` is 8-byte aligned and in bounds.
        unsafe {
            let src = self.ptr.as_ptr().add(offset) as *const u64;
            for (i, &expected_word) in expected.iter().enumerate() {
                if std::ptr::read_volatile(src.add(i)) != expected_word {
                    return false;
                }
            }
        }
        true
    }

    /// Zeroes `[offset, offset + len)` via `write_bytes` (only valid on cached mappings).
    ///
    /// # Safety
    /// Caller must ensure the mapping is cached (`is_always_cpu_accessible == true`), committed,
    /// and `[offset, offset + len)` is within the pool. Caller must also ensure exclusive access
    /// to `[offset, offset + len)` with no aliasing Rust references and no concurrent DMA or
    /// other CPU access to that range. A cached mapping is required because `write_bytes` lowers
    /// to `memset`, which may emit `dc zva` or non-word accesses that fault on uncached aarch64
    /// mappings.
    unsafe fn zero_bytes(&self, offset: u64, len: u64) {
        let offset_usize = usize::try_from(offset).expect("mapping offset exceeds usize");
        let len_usize = usize::try_from(len).expect("mapping len exceeds usize");
        assert!(offset_usize.checked_add(len_usize).is_some_and(|end| end <= self.size));
        // SAFETY: Bounds checked above; caller guarantees cached CPU-accessible committed range.
        unsafe {
            std::ptr::write_bytes(self.ptr.as_ptr().add(offset_usize), 0, len_usize);
        }
    }

    /// Zeroes `[offset, offset + len)` using volatile 64-bit stores, avoiding `memset` / `dc zva`
    /// instructions that are invalid on uncached mappings on aarch64.
    ///
    /// # Safety
    /// Caller must ensure `[offset, offset + len)` is 8-byte aligned, committed, and not currently
    /// HW-protected.
    unsafe fn zero_volatile_u64(&self, offset: u64, len: u64) {
        let offset_usize = usize::try_from(offset).expect("mapping offset exceeds usize");
        let len_usize = usize::try_from(len).expect("mapping len exceeds usize");
        assert!(offset_usize.checked_add(len_usize).is_some_and(|end| end <= self.size));
        assert_eq!(offset_usize % std::mem::size_of::<u64>(), 0);
        assert_eq!(len_usize % std::mem::size_of::<u64>(), 0);
        // SAFETY: Alignment and bounds checked above; `self.ptr` is page-aligned (from
        // `zx_vmar_map`), so `ptr + offset` is 8-byte aligned. Volatile 64-bit writes avoid
        // `dc zva` on uncached aarch64 mappings.
        unsafe {
            let base = self.ptr.as_ptr().add(offset_usize) as *mut u64;
            let count = len_usize / std::mem::size_of::<u64>();
            for i in 0..count {
                std::ptr::write_volatile(base.add(i), 0u64);
            }
        }
    }

    /// Flushes and/or invalidates CPU caches covering `[offset, offset + len)`.
    ///
    /// # Safety
    /// Caller must ensure `[offset, offset + len)` is committed (not decommitted/loaned) and NOT
    /// currently HW-protected (issuing REE cache flushes against HW-protected pages can trigger
    /// hardware errors / SErrors, and decommitted/loaned pages must not be cache-flushed).
    unsafe fn cache_flush(&self, offset: u64, len: u64, options: u32) {
        let offset_usize = usize::try_from(offset).expect("mapping offset exceeds usize");
        let len_usize = usize::try_from(len).expect("mapping len exceeds usize");
        assert!(offset_usize.checked_add(len_usize).is_some_and(|end| end <= self.size));
        // SAFETY: Bounds checked above against the live VMAR mapping; caller guarantees the range
        // is committed (not loaned) and not HW-protected. `zx_cache_flush` handles `dsb sy`
        // internally on aarch64.
        let status = unsafe {
            zx::sys::zx_cache_flush(self.ptr.as_ptr().add(offset_usize), len_usize, options)
        };
        assert_eq!(zx::ok(status), Ok(()), "zx_cache_flush failed");
    }
}

impl Drop for PoolMapping {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.size` came from `vmar_root_self().map`. `PoolMapping` is
        // owned single-threaded on sysmem's `LocalExecutor`, no Rust references into this mapping
        // ever exist, and `ContiguousPooledMemoryAllocator::drop` drops `scope` (cancelling all
        // background async tasks) before `PoolMapping` drops so no accesses can race with or
        // follow `unmap`.
        let status = unsafe {
            fuchsia_runtime::vmar_root_self().unmap(self.ptr.as_ptr() as usize, self.size)
        };
        assert_eq!(status, Ok(()), "failed to unmap contiguous pool VMAR");
    }
}

struct RegionData {
    name: String,
    koid: zx::Koid,
    _node: inspect::Node,
    _size_property: inspect::UintProperty,
    _koid_property: inspect::UintProperty,
    region: Region,
}

#[derive(Clone, Debug)]
struct DeletedRegion {
    region: Region,
    when_freed: fasync::MonotonicInstant,
    name: String,
}

/// Core pool state kept as a sibling field to `protected_ranges` inside
/// [`ContiguousPooledMemoryAllocator`], so [`RangesControl`] can mutably borrow `PoolCore` while
/// [`ProtectedRanges`] simultaneously passes `&ProtectedRanges` into control callbacks.
struct PoolCore {
    id: u64,
    owner: Weak<RefCell<dyn MemoryAllocatorOwner>>,
    heap_properties: fhw_sysmem::HeapProperties,
    heap_name: &'static CStr,
    heap_name_str: &'static str,
    heap: Option<fsysmem2::Heap>,
    counter_id: u64,
    child_name: zx::Name,

    guard_region_size: u64,
    guard_region_data: Vec<u8>,
    guard_region_copy: Vec<u8>,
    crash_on_guard_failure: bool,
    // Internal guard regions surround every allocation, not just the beginning and end of the pool.
    has_internal_guard_regions: bool,

    contiguous_vmo: Option<zx::Vmo>,
    region_bookkeeper: RegionBookkeeper,
    allocated_bytes: u64,

    phys_start: u64,
    size: u64,
    // True if the CPU can always touch these pages; false if under HW protection at least sometimes.
    is_always_cpu_accessible: bool,
    // True if the CPU can sometimes touch these pages; false if HW-protected 100% of the time.
    is_ever_cpu_accessible: bool,
    // True if the backing VMO is a paged contiguous VMO supporting `ZX_VMO_OP_DECOMMIT`.
    can_decommit: bool,
    // Test-only fault injection: when `Some(n)`, the next `n` `commit_region()` calls succeed
    // normally and the following call fails with `ZX_ERR_NO_MEMORY` (then resets to `None`).
    // There's no practical way to make only a specific `ZX_VMO_OP_COMMIT` on the (non-physical)
    // test pool VMO fail, and `ProtectedRanges::add_range` only fails if `use_range()` ->
    // `commit_region()` fails.
    #[cfg(test)]
    fail_commit_region_after: std::cell::Cell<Option<u32>>,
    is_ready: bool,
    // True if the allocator can be deleted after it is marked ready.
    can_be_torn_down: bool,
    is_setup_unused_pages_called: bool,

    failed_guard_region_checks: u64,
    high_water_mark_used_size: u64,
    max_free_size_at_high_water_mark: u64,

    node: inspect::Node,
    high_water_mark_property: inspect::UintProperty,
    // `size - high_water_mark`. This is used for Cobalt reporting.
    free_at_high_water_mark_property: inspect::UintProperty,
    used_size_property: inspect::UintProperty,
    allocations_failed_property: inspect::UintProperty,
    last_allocation_failed_timestamp_ns_property: inspect::UintProperty,
    commits_failed_property: inspect::UintProperty,
    last_commit_failed_timestamp_ns_property: inspect::UintProperty,
    // Tracks how many allocations would have succeeded in total free space but failed due to
    // fragmentation.
    allocations_failed_fragmentation_property: inspect::UintProperty,
    // Size of the largest free contiguous region when `high_water_mark_property` was last
    // modified; used to determine how much space was wasted due to fragmentation.
    max_free_at_high_water_property: inspect::UintProperty,
    is_ready_property: inspect::BoolProperty,
    failed_guard_region_checks_property: inspect::UintProperty,
    last_failed_guard_region_check_timestamp_ns_property: inspect::UintProperty,
    // Sum of the sizes of the 10 largest free regions.
    large_contiguous_region_sum_property: inspect::UintProperty,

    // CMM / PCMM properties regarding loaning of pages to Zircon.
    loanable_efficiency_property: inspect::DoubleProperty,
    loanable_ratio_property: inspect::DoubleProperty,
    loanable_bytes_property: inspect::UintProperty,
    loanable_mebibytes_property: inspect::UintProperty,

    // One page at a time to stay within L1 cache (since `allocate()` checks with a read and then
    // zeroes the same range) and report pattern mismatch failures at page granularity.
    unused_guard_data_size: u64,
    unused_guard_pattern_words: Vec<u64>,
    unused_pages_guarded: bool,
    unused_page_check_cycle_period: zx::MonotonicDuration,
    unused_check_phase: u64,

    // Mapped only when `is_ever_cpu_accessible`. When `is_always_cpu_accessible`, we use the
    // mapping to zero new buffers. When `is_ever_cpu_accessible`, we use the mapping to write and
    // check patterns in unused pages. Full-time HW-protected pools (`!is_ever_cpu_accessible`,
    // such as TEE/VDEC physical pools) are never mapped into sysmem's VMAR so speculative CPU
    // accesses cannot fault on protected physical pages.
    mapping: Option<PoolMapping>,
    unused_guard_pattern_period_bytes: u64,
    unused_to_pattern_bytes: u64,

    // Capped ring buffer of recently deleted regions (`NUM_DELETED_REGIONS`) so upkeep stays O(1)
    // and memory overhead remains bounded even in pathological workloads. Not optimized for lookup,
    // since lookups only happen when a page fails a pattern check (which should never happen), at
    // which point we want the physical range and name of the most-recently-deleted region(s). Only
    // allocated when `unused_pages_guarded` is enabled.
    deleted_regions_count: usize,
    deleted_regions_next: usize,
    deleted_regions: Vec<Option<DeletedRegion>>,
    decommit_error_next_log_time: zx::MonotonicInstant,
    max_supported_alignment_log2: u32,

    #[cfg(test)]
    fail_next_allocate: Option<AllocateFailPoint>,
}

#[cfg(test)]
enum AllocateFailPoint {
    CreateChild(zx::Status),
    SetName(zx::Status),
}

impl PoolCore {
    fn owner_rc(&self) -> Rc<RefCell<dyn MemoryAllocatorOwner>> {
        self.owner.upgrade().expect("MemoryAllocatorOwner must outlive active pool operations")
    }

    fn heap(&self) -> &fsysmem2::Heap {
        self.heap.as_ref().expect("heap must be set")
    }

    fn vmo(&self) -> &zx::Vmo {
        self.contiguous_vmo.as_ref().expect("contiguous_vmo must be initialized")
    }

    fn commit_region(&self, region: Region) -> Result<(), zx::Status> {
        fuchsia_trace::duration!(c"gfx", c"ContiguousPooledMemoryAllocator::CommitRegion");
        #[cfg(test)]
        if let Some(remaining) = self.fail_commit_region_after.get() {
            if remaining == 0 {
                self.fail_commit_region_after.set(None);
                return Err(zx::Status::NO_MEMORY);
            }
            self.fail_commit_region_after.set(Some(remaining - 1));
        }
        if !self.can_decommit {
            return Ok(());
        }
        self.vmo().op_range(zx::VmoOp::COMMIT, region.base, region.size)
    }

    fn fill_unused_range_with_guard(&self, start_offset: u64, size: u64) {
        assert!(self.is_ever_cpu_accessible);
        let mapping = self.mapping.as_ref().expect("mapping must be present");
        let page_size = u64::from(zx::system_get_page_size());
        assert_eq!(start_offset % page_size, 0);
        assert_eq!(size % page_size, 0);
        debug_assert_eq!(self.unused_guard_pattern_period_bytes % page_size, 0);

        let end = start_offset + size;
        let mut offset = start_offset;
        while offset < end {
            let to_copy_size = self.unused_guard_data_size.min(end - offset);
            assert_eq!(to_copy_size as usize % std::mem::size_of::<u64>(), 0);
            let word_count = (to_copy_size as usize) / std::mem::size_of::<u64>();
            let base_offset = usize::try_from(offset).expect("mapping offset exceeds usize");
            let words = &self.unused_guard_pattern_words[..word_count];
            // SAFETY: `[offset, offset + to_copy_size)` is an unprotected, committed, non-loaned
            // unused guard pattern page within the pool mapping, page-aligned (hence 8-byte
            // aligned). Use bulk `memcpy` on cached `is_always_cpu_accessible` pools and hoisted
            // volatile 64-bit stores on uncached mappings to avoid aarch64 unaligned faults.
            unsafe {
                if self.is_always_cpu_accessible {
                    mapping.copy_from_u64_slice(base_offset, words);
                } else {
                    mapping.write_volatile_u64_slice(base_offset, words);
                }
            }
            // SAFETY: `[offset, offset + to_copy_size)` is unprotected, committed, and non-loaned.
            // `ZX_CACHE_FLUSH_DATA` (which includes `dsb sy` internally on aarch64) pushes the
            // guard pattern out to RAM immediately so dirty CPU cache lines cannot later write
            // back over and mask a bad DMA write.
            unsafe {
                mapping.cache_flush(offset, to_copy_size, zx::sys::ZX_CACHE_FLUSH_DATA);
            }
            offset += to_copy_size;
        }
    }

    // Iterates over all sub-regions of an unused `region` that need to be patterned and kept,
    // loaned to Zircon, or zeroed.
    //
    // Meta-pattern invariant: any given unused page's classification (pattern, loan, or zero) is
    // fixed by its pool-relative offset for the whole boot, regardless of the alignment of the
    // unused region or how unused regions are merged/split. Depending on settings, some sub-region
    // types do not exist so their callbacks will not be called.
    //
    // HW-protected pages are skipped and never passed to any callback, preventing CPU access to
    // protected pages.
    fn for_unused_guard_pattern_ranges(
        &mut self,
        protected_ranges: Option<&ProtectedRanges>,
        region: Region,
        mut pattern_func: impl FnMut(&mut Self, Region),
        mut loan_func: impl FnMut(&mut Self, Region),
        mut zero_func: impl FnMut(&mut Self, Region),
    ) {
        if let Some(pr) = protected_ranges {
            let unused_range = Range::begin_length(region.base, region.size);
            pr.for_unprotected_ranges_overlapping_range(unused_range, |r| {
                // `r` is already clamped to only include pages that are also in `unused_range`.
                self.for_unused_guard_pattern_ranges_internal(
                    Region { base: r.begin(), size: r.length() },
                    &mut pattern_func,
                    &mut loan_func,
                    &mut zero_func,
                );
            });
        } else {
            self.for_unused_guard_pattern_ranges_internal(
                region,
                &mut pattern_func,
                &mut loan_func,
                &mut zero_func,
            );
        }
    }

    // Handles the unprotected portions of the unused region passed to
    // `for_unused_guard_pattern_ranges`.
    fn for_unused_guard_pattern_ranges_internal(
        &mut self,
        region: Region,
        pattern_func: &mut impl FnMut(&mut Self, Region),
        loan_func: &mut impl FnMut(&mut Self, Region),
        zero_func: &mut impl FnMut(&mut Self, Region),
    ) {
        if !self.can_decommit && !self.unused_pages_guarded {
            zero_func(self, region);
            return;
        }
        if !self.can_decommit {
            pattern_func(self, region);
            return;
        }
        if !self.unused_pages_guarded {
            loan_func(self, region);
            return;
        }

        // `region` does not overlap any used region (though it may be adjacent to another unused
        // range).
        let region_base = region.base;
        let region_end = region.end();
        debug_assert!(region_end > region_base);
        // The "meta pattern" is a page aligned to `unused_guard_pattern_period_bytes` kept for
        // DMA-write-after-free detection, followed by the rest of the period loaned to Zircon. It
        // repeats across the entire `[0, size)` offset space, applying only to currently unused
        // portions.
        let Some(meta_pattern_start) =
            check_round_down_u64(region_base, self.unused_guard_pattern_period_bytes)
        else {
            return;
        };
        let Some(meta_pattern_end) =
            check_round_up_u64(region_end, self.unused_guard_pattern_period_bytes)
        else {
            return;
        };

        let mut meta_pattern_base = meta_pattern_start;
        while meta_pattern_base < meta_pattern_end {
            let raw_keep = Region { base: meta_pattern_base, size: self.unused_to_pattern_bytes };
            if let Some(keep) = Region::intersect(raw_keep, region) {
                pattern_func(self, keep);
            }
            let raw_loan = Region {
                base: raw_keep.end(),
                size: self.unused_guard_pattern_period_bytes - self.unused_to_pattern_bytes,
            };
            if let Some(loan) = Region::intersect(raw_loan, region) {
                loan_func(self, loan);
            }
            meta_pattern_base += self.unused_guard_pattern_period_bytes;
        }
    }

    fn on_region_unused(&mut self, protected_ranges: Option<&ProtectedRanges>, region: Region) {
        assert!(self.is_ever_cpu_accessible);
        self.for_unused_guard_pattern_ranges(
            protected_ranges,
            region,
            /*pattern_func=*/
            |core, pattern_range| {
                debug_assert!(core.unused_pages_guarded);
                core.fill_unused_range_with_guard(pattern_range.base, pattern_range.size);
            },
            /*loan_func=*/
            |core, loan_range| {
                debug_assert!(core.can_decommit);
                let decommit_result =
                    core.vmo().op_range(zx::VmoOp::DECOMMIT, loan_range.base, loan_range.size);
                if let Err(decommit_status) = decommit_result {
                    let now = zx::MonotonicInstant::get();
                    if now >= core.decommit_error_next_log_time {
                        let heap = core.heap();
                        log::info!(
                            "(log rate limited) ZX_VMO_OP_DECOMMIT failed on contiguous VMO - \
                             decommit_status: {decommit_status} base: {:#x} size: {:#x} \
                             heap_type: {} heap_id: {:#x}",
                            loan_range.base,
                            loan_range.size,
                            heap.heap_type.as_deref().unwrap_or(""),
                            heap.id.unwrap_or(0)
                        );
                        core.decommit_error_next_log_time =
                            now + zx::MonotonicDuration::from_seconds(30);
                    }
                    // If decommit fails (unexpected unless contiguous VMO decommit is disabled via
                    // kernel cmdline flag), fall back to zeroing to preserve the invariant that
                    // previously-loaned ranges are zeroed by decommit/commit (allowing allocate()
                    // to skip zeroing previously-loaned ranges). If zeroing also fails, assert.
                    // For cached (`is_always_cpu_accessible`) VMOs we can ask the kernel to zero
                    // via `ZX_VMO_OP_ZERO`; for uncached VMOs we must zero manually with volatile
                    // 64-bit stores because `memset` may emit non-word accesses or `dc zva` on
                    // aarch64, both of which are invalid on uncached mappings.
                    if core.is_always_cpu_accessible {
                        let zero_result =
                            core.vmo().op_range(zx::VmoOp::ZERO, loan_range.base, loan_range.size);
                        assert!(
                            zero_result.is_ok(),
                            "ZX_VMO_OP_DECOMMIT and ZX_VMO_OP_ZERO both failed - zero_status: {zero_result:?}"
                        );
                    } else {
                        assert!(core.is_ever_cpu_accessible);
                        // Although `zero_volatile_u64` only requires 8-byte alignment, loaned
                        // regions are always page-aligned.
                        let page_size = u64::from(zx::system_get_page_size());
                        assert_eq!(loan_range.base % page_size, 0);
                        assert_eq!(loan_range.size % page_size, 0);
                        let mapping = core.mapping.as_ref().expect("mapping must exist");
                        // SAFETY: `core.is_ever_cpu_accessible` is asserted above, and
                        // `for_unused_guard_pattern_ranges` only yields unprotected ranges.
                        // `loan_range` is page-aligned (hence 8-byte aligned) and committed;
                        // volatile 64-bit stores avoid non-word accesses and `dc zva` on uncached
                        // aarch64 mappings.
                        unsafe {
                            mapping.zero_volatile_u64(loan_range.base, loan_range.size);
                        }
                    }
                }
            },
            /*zero_func=*/
            |core, _zero_range| {
                debug_assert!(!core.can_decommit);
                debug_assert!(!core.unused_pages_guarded);
                // No need to zero here during delete; we zero during allocate instead.
            },
        );
    }

    fn increment_guard_region_failure_inspect_data(&mut self) {
        assert!(!self.crash_on_guard_failure, "Crashing due to guard region failure");
        self.failed_guard_region_checks += 1;
        self.failed_guard_region_checks_property.set(self.failed_guard_region_checks);
        self.last_failed_guard_region_check_timestamp_ns_property
            .set(zx::MonotonicInstant::get().into_nanos() as u64);

        if let Some(owner_rc) = self.owner.upgrade() {
            let mut owner = owner_rc.borrow_mut();
            if let Some(register) = owner.snapshot_annotation_register() {
                register.increment_num_dma_corruptions();
            }
        }
    }

    fn stash_deleted_region(&mut self, region_data: &RegionData) {
        if self.deleted_regions.len() != NUM_DELETED_REGIONS {
            return;
        }
        let now = fasync::MonotonicInstant::now();
        self.deleted_regions[self.deleted_regions_next] = Some(DeletedRegion {
            region: region_data.region,
            when_freed: now,
            name: region_data.name.clone(),
        });
        self.deleted_regions_next += 1;
        debug_assert!(self.deleted_regions_next <= NUM_DELETED_REGIONS);
        if self.deleted_regions_next == NUM_DELETED_REGIONS {
            self.deleted_regions_next = 0;
        }
        if self.deleted_regions_count < NUM_DELETED_REGIONS {
            self.deleted_regions_count += 1;
        }
    }

    /// Searches recent deleted regions in reverse chronological order for one intersecting the
    /// page at `offset`.
    ///
    /// The ring buffer is optimized for bounded size and O(1) upkeep rather than lookup; this O(N)
    /// scan is acceptable because it only runs on rare pattern-check failures.
    fn find_most_recent_deleted_region(&self, offset: u64) -> Option<(usize, &DeletedRegion)> {
        if self.deleted_regions_count == 0 {
            return None;
        }
        let page_size = u64::from(zx::system_get_page_size());
        let offset_page = Region { base: offset, size: page_size };
        let mut index = if self.deleted_regions_next == 0 {
            NUM_DELETED_REGIONS - 1
        } else {
            self.deleted_regions_next - 1
        };
        for _ in 0..self.deleted_regions_count {
            if let Some(deleted) = self.deleted_regions[index].as_ref()
                && Region::intersect(offset_page, deleted.region).is_some()
            {
                return Some((index, deleted));
            }
            index = if index == 0 { NUM_DELETED_REGIONS - 1 } else { index - 1 };
        }
        None
    }

    // Logs `DeletedRegion` info and detailed byte-level diff info for a range detected to differ
    // from the previously written guard pattern.
    //
    // TODO(https://fxbug.dev/587282662): With some refactoring we could have common code for diff reporting, for
    // all of per-reserved-range guard pages, per-allocation guard pages, and unused page guard
    // pages.
    fn report_pattern_check_failed_range(&self, failed_range: Region, which_type: &str) {
        if !self.unused_pages_guarded {
            // TODO(https://fxbug.dev/587282662): Remove this restriction.
            log::error!(
                "!unused_pages_guarded so report_pattern_check_failed_range() returning early"
            );
            return;
        }
        let page_size = u64::from(zx::system_get_page_size());
        assert_eq!(self.deleted_regions.len(), NUM_DELETED_REGIONS);
        assert_eq!(failed_range.base % page_size, 0);
        assert_eq!(failed_range.size % page_size, 0);

        log::error!(
            "########################### SYSMEM DETECTS BAD DMA WRITE ({which_type}) - \
             paddr range start: {:#x} size: {:#x} (internal offset: {:#x})",
            self.phys_start + failed_range.base,
            failed_range.size,
            failed_range.base
        );

        // `None` = no prior page processed yet; `Some(None)` = prior page had no matching
        // `DeletedRegion` in the history window; `Some(Some(idx))` = matched slot `idx`. Comparing
        // `Some(None)` with `Some(None)` is intentional so consecutive "no previous region" pages
        // collapse into `...`.
        let mut prev_deleted_index: Option<Option<usize>> = None;
        let mut skipped_since_last = false;
        log::error!(
            "DeletedRegion info for failed range expanded by 1 page on either side \
             (... - omitted entries are same DeletedRegion info):"
        );
        let page_size_i64 = page_size as i64;
        let start_i64 = failed_range.base as i64 - page_size_i64;
        let end_i64 = failed_range.end() as i64 + page_size_i64;
        let mut offset_i64 = start_i64;
        while offset_i64 < end_i64 {
            if offset_i64 < 0 {
                log::error!("offset -page_size (out of bounds)");
                offset_i64 += page_size_i64;
                continue;
            }
            let offset = offset_i64 as u64;
            if offset >= self.size {
                log::error!("offset == size (out of bounds)");
                offset_i64 += page_size_i64;
                continue;
            }
            let found = self.find_most_recent_deleted_region(offset);
            let found_idx = found.map(|(idx, _)| idx);
            if prev_deleted_index == Some(found_idx) {
                skipped_since_last = true;
                offset_i64 += page_size_i64;
                continue;
            }
            prev_deleted_index = Some(found_idx);
            if skipped_since_last {
                log::error!("...");
                skipped_since_last = false;
            }
            if let Some((_, deleted)) = found {
                let now = fasync::MonotonicInstant::now();
                let deleted_micros_ago = (now - deleted.when_freed).into_micros();
                log::error!(
                    "paddr: {:#x} previous region: paddr base: {:#x} \
                     reserved-relative offset: {:#x} size: {:#x} freed micros ago: {} name: {}",
                    self.phys_start + offset,
                    self.phys_start + deleted.region.base,
                    deleted.region.base,
                    deleted.region.size,
                    deleted_micros_ago,
                    deleted.name
                );
            } else {
                log::error!(
                    "paddr: {:#x} no previous region found within history window",
                    self.phys_start + offset
                );
            }
            offset_i64 += page_size_i64;
        }
        if skipped_since_last {
            log::error!("...");
        }
        log::error!("END DeletedRangeInfo");

        log::error!(
            "Data not matching pattern (... - no diffs, ...... - skipping middle even if diffs):"
        );
        const BYTES_PER_LINE: usize = 32;
        const MAX_DIFF_BYTES: usize = 1024;
        const {
            assert!(BYTES_PER_LINE % std::mem::size_of::<u64>() == 0);
            assert!(MAX_DIFF_BYTES % 2 == 0);
            assert!((MAX_DIFF_BYTES / 2) % BYTES_PER_LINE == 0);
        }
        assert_eq!(page_size as usize % BYTES_PER_LINE, 0);
        assert_eq!(failed_range.size as usize % BYTES_PER_LINE, 0);

        let mapping = self.mapping.as_ref().expect("mapping must exist");
        let mut line_buf = [0u8; BYTES_PER_LINE];
        let mut diff_bytes: usize = 0;
        let mut line_skipped = false;
        let mut offset = failed_range.base;
        while offset < failed_range.end() {
            if failed_range.size as usize > MAX_DIFF_BYTES && diff_bytes >= MAX_DIFF_BYTES / 2 {
                // Skip past the middle to keep total logged diff bytes <= `MAX_DIFF_BYTES`.
                offset = failed_range.end() - (MAX_DIFF_BYTES / 2) as u64;
                if line_skipped {
                    log::error!("...");
                    line_skipped = false;
                }
                log::error!("......");
                // The trailing window starts `MAX_DIFF_BYTES / 2` bytes from `failed_range.end()`,
                // so the loop will terminate before `diff_bytes` can reach `MAX_DIFF_BYTES / 2`
                // again.
                diff_bytes = 0;
            }
            // Read via aligned 64-bit volatile loads into `line_buf`, avoiding creating any Rust
            // slice reference into concurrently-accessible VMO pages and avoiding `memcpy`
            // unaligned access faults on uncached aarch64 mappings. `failed_range.{base,size}` are
            // page-aligned and `BYTES_PER_LINE` (32) and `MAX_DIFF_BYTES / 2` (512) are multiples
            // of 8, so `offset` is always 32-byte aligned and each line is four 8-byte words.
            for (i, chunk) in line_buf.chunks_exact_mut(std::mem::size_of::<u64>()).enumerate() {
                let word_offset = usize::try_from(offset + (i * std::mem::size_of::<u64>()) as u64)
                    .expect("mapping offset exceeds usize");
                // SAFETY: `word_offset` is 8-byte aligned, `[word_offset, word_offset + 8)` is in
                // bounds of `failed_range`, committed, and not HW-protected.
                let word = unsafe { mapping.read_volatile_u64(word_offset) };
                chunk.copy_from_slice(&word.to_ne_bytes());
            }
            let pat_off = (offset % page_size) as usize;
            let expected = &self.guard_region_data[pat_off..pat_off + BYTES_PER_LINE];
            if line_buf != expected {
                if line_skipped {
                    log::error!("...");
                    line_skipped = false;
                }
                log::error!("paddr: {:#x} offset {:#x}", self.phys_start + offset, offset);
                let mut formatted = String::with_capacity(BYTES_PER_LINE * 3);
                for i in 0..BYTES_PER_LINE {
                    let marker = if line_buf[i] == expected[i] { '=' } else { '!' };
                    formatted.push_str(&format!("{:02x}{marker}", line_buf[i]));
                }
                diff_bytes += BYTES_PER_LINE;
                log::error!("{formatted}");
            } else {
                line_skipped = true;
            }
            offset += BYTES_PER_LINE as u64;
        }
        if line_skipped {
            log::error!("...");
        }
        log::error!("END data not matching pattern");
    }

    fn check_guard_region(
        &mut self,
        region_name: &str,
        region_size: u64,
        pre: bool,
        start_offset: u64,
    ) {
        let guard_region_size = self.guard_region_size;
        let status =
            self.vmo().op_range(zx::VmoOp::CACHE_CLEAN_INVALIDATE, start_offset, guard_region_size);
        assert_eq!(status, Ok(()), "CACHE_CLEAN_INVALIDATE failed on guard region");
        let vmo = self.contiguous_vmo.as_ref().expect("contiguous_vmo must be initialized");
        let status = vmo.read(&mut self.guard_region_copy, start_offset);
        assert_eq!(status, Ok(()), "vmo.read failed on guard region");

        let expected = &self.guard_region_data[..guard_region_size as usize];
        if self.guard_region_copy != expected {
            let mut error_start = usize::MAX;
            let mut error_end = 0usize;
            for (i, (&actual, &good)) in
                self.guard_region_copy.iter().zip(expected.iter()).enumerate()
            {
                if actual != good {
                    error_start = error_start.min(i);
                    error_end = error_end.max(i);
                }
            }
            debug_assert!(error_start < self.guard_region_copy.len());

            const REGION_SIZE_TO_OUTPUT: usize = 16;
            let dump_end = (error_start + REGION_SIZE_TO_OUTPUT).min(guard_region_size as usize);
            let mut bad_str = String::new();
            let mut good_str = String::new();
            for i in error_start..dump_end {
                bad_str.push_str(&format!(" {:#x}", self.guard_region_copy[i]));
                good_str.push_str(&format!(" {:#x}", expected[i]));
            }
            log::error!(
                "Region {region_name} of size {region_size} has corruption in {} guard pages \
                 between [{error_start:#x}, {error_end:#x}] - good \"{good_str}\" bad \"{bad_str}\"",
                if pre { "pre" } else { "post" }
            );

            // If unused-page checking is enabled, also log guard-region diffs using
            // `report_pattern_check_failed_range()`. While mainly intended for unused pages (vs.
            // per-allocation or external guard pages), `DeletedRegion` info and byte diffs may
            // still be useful here.
            //
            // TODO(https://fxbug.dev/587282662): In a later CL, integrate anything that's needed from the code
            // above into `report_pattern_check_failed_range()`, and make
            // `report_pattern_check_failed_range()` work even if unused page checking is disabled.
            let page_size = u64::from(zx::system_get_page_size());
            let page_aligned_base =
                check_round_down_u64(start_offset + error_start as u64, page_size).unwrap();
            let page_aligned_end =
                check_round_up_u64(start_offset + error_end as u64 + 1, page_size).unwrap();
            let diff_range =
                Region { base: page_aligned_base, size: page_aligned_end - page_aligned_base };
            self.report_pattern_check_failed_range(diff_range, "guard");
            self.increment_guard_region_failure_inspect_data();
        }
    }

    fn check_guard_region_data_for_entry(&mut self, region: Region, name: &str) {
        let guard_region_size = self.guard_region_size;
        if guard_region_size == 0 || !self.has_internal_guard_regions {
            return;
        }
        let vmo_size = region.size - guard_region_size * 2;
        debug_assert_eq!(self.guard_region_size as usize, self.guard_region_copy.len());
        self.check_guard_region(name, vmo_size, true, region.base);
        self.check_guard_region(
            name,
            vmo_size,
            false,
            region.base + region.size - guard_region_size,
        );
    }

    fn check_external_guard_regions(&mut self) {
        let guard_region_size = self.guard_region_size;
        if guard_region_size == 0 {
            return;
        }
        self.check_guard_region("External", 0, true, 0);
        self.check_guard_region("External", 0, false, self.size - guard_region_size);
    }

    fn check_unused_range(
        &mut self,
        protected_ranges: Option<&ProtectedRanges>,
        offset: u64,
        size: u64,
        and_also_zero: bool,
    ) {
        if !self.unused_pages_guarded && !and_also_zero {
            return;
        }
        debug_assert!(self.mapping.is_some());
        let mut succeeded_count: u32 = 0;
        let mut failed_count: u32 = 0;
        let page_size = u64::from(zx::system_get_page_size());
        let unused_range = Region { base: offset, size };

        self.for_unused_guard_pattern_ranges(
            protected_ranges,
            unused_range,
            /*pattern_func=*/
            |core, range| {
                // Ensure the CPU sees DMA writes up to this point.
                {
                    let mapping = core.mapping.as_ref().expect("mapping must exist");
                    // SAFETY: `range` is an unprotected, committed, non-loaned pattern range
                    // within the pool.
                    unsafe {
                        mapping.cache_flush(
                            range.base,
                            range.size,
                            zx::sys::ZX_CACHE_FLUSH_DATA | zx::sys::ZX_CACHE_FLUSH_INVALIDATE,
                        );
                    }
                }

                let mut zero_range: Option<Region> = None;
                let mut failed_range: Option<Region> = None;

                let flush_failed = |core: &mut PoolCore, failed_range: &mut Option<Region>| {
                    if let Some(fr) = failed_range.take() {
                        core.report_pattern_check_failed_range(fr, "unused");
                        core.increment_guard_region_failure_inspect_data();
                        // Re-write the pattern so we don't report the same corruption repeatedly.
                        if !and_also_zero {
                            core.fill_unused_range_with_guard(fr.base, fr.size);
                        }
                    }
                };
                let flush_zero = |core: &PoolCore, zero_range: &mut Option<Region>| {
                    if and_also_zero && let Some(zr) = zero_range.take() {
                        assert!(core.is_always_cpu_accessible);
                        // Caller in `LogicalBufferCollection` handles cache flushing after zeroing.
                        let mapping = core.mapping.as_ref().expect("mapping must exist");
                        // SAFETY: `core.is_always_cpu_accessible` is asserted above, so the
                        // mapping is cached and committed. This range was just reserved by
                        // `allocate()` and has not yet been handed out as a child VMO, and
                        // `PoolMapping` never creates Rust references into the mapping, so
                        // sysmem has exclusive non-aliasing access with no concurrent DMA.
                        unsafe {
                            mapping.zero_bytes(zr.base, zr.size);
                        }
                    }
                };

                let end = range.end();
                let mut iter = range.base;
                while iter < end {
                    let todo_size = core.unused_guard_data_size.min(end - iter);
                    assert_eq!(iter % page_size, 0);
                    assert_eq!(todo_size % page_size, 0);
                    assert_eq!(todo_size as usize % std::mem::size_of::<u64>(), 0);
                    let word_count = (todo_size as usize) / std::mem::size_of::<u64>();
                    let base_offset = usize::try_from(iter).expect("mapping offset exceeds usize");
                    let page_matches = {
                        let mapping = core.mapping.as_ref().expect("mapping must exist");
                        let expected = &core.unused_guard_pattern_words[..word_count];
                        // SAFETY: `[iter, iter + todo_size)` is unprotected, committed, and
                        // non-loaned, page-aligned (hence 8-byte aligned). Use bulk `memcmp` on
                        // cached `is_always_cpu_accessible` pools and hoisted volatile 64-bit
                        // loads on uncached mappings to avoid aarch64 unaligned faults.
                        unsafe {
                            if core.is_always_cpu_accessible {
                                mapping.eq_u64_slice(base_offset, expected)
                            } else {
                                mapping.eq_volatile_u64_slice(base_offset, expected)
                            }
                        }
                    };
                    if !page_matches {
                        let fr = failed_range.get_or_insert(Region { base: iter, size: 0 });
                        fr.size += todo_size;
                        failed_count += 1;
                    } else {
                        flush_failed(core, &mut failed_range);
                        succeeded_count += 1;
                    }

                    // Zero incrementally for L1 cache locality unless we need to preserve data
                    // while accumulating a `failed_range` for diff reporting.
                    if and_also_zero {
                        let zr = zero_range.get_or_insert(Region { base: iter, size: 0 });
                        zr.size += todo_size;
                        if failed_range.is_none() {
                            flush_zero(core, &mut zero_range);
                        }
                    }
                    iter += todo_size;
                }
                flush_failed(core, &mut failed_range);
                flush_zero(core, &mut zero_range);
            },
            /*loan_func=*/
            |_core, _range| {
                // Do not read or cache-flush loaned (decommitted) pages.
            },
            /*zero_func=*/
            |core, range| {
                if !and_also_zero {
                    return;
                }
                assert!(core.is_always_cpu_accessible);
                // Caller in `LogicalBufferCollection` handles cache flushing after zeroing.
                let mapping = core.mapping.as_ref().expect("mapping must exist");
                // SAFETY: `core.is_always_cpu_accessible` is asserted above (cached mapping, not
                // HW-protected). `range` is committed because `zero_func` only runs when
                // `!can_decommit` (pages are never decommitted), and `allocate()` also calls
                // `commit_region(region)` before invoking `check_unused_range(..., true)`. This
                // range was just reserved by `allocate()` and has not yet been handed out as a
                // child VMO, and `PoolMapping` never creates Rust references into the mapping, so
                // sysmem has exclusive non-aliasing access with no concurrent DMA.
                unsafe {
                    mapping.zero_bytes(range.base, range.size);
                }
            },
        );

        if self.unused_pages_guarded
            && let Some(owner_rc) = self.owner.upgrade()
        {
            owner_rc
                .borrow_mut()
                .metrics()
                .log_unused_page_check_counts(succeeded_count, failed_count);
        }
    }

    fn check_any_unused_pages(
        &mut self,
        protected_ranges: Option<&ProtectedRanges>,
        start_offset: u64,
        end_offset: u64,
    ) {
        let mut todo = Vec::new();
        let mut process_unused_region = |mut r: Region| {
            if r.end() <= start_offset || r.base >= end_offset {
                return;
            }
            debug_assert!(r.base < end_offset && r.end() > start_offset);
            if r.end() > end_offset {
                r.size = end_offset - r.base;
            }
            if r.base < start_offset {
                let delta = start_offset - r.base;
                r.base += delta;
                r.size -= delta;
            }
            todo.push(r);
        };

        if let Some(pr) = protected_ranges {
            // With `protected_ranges`, the checkable unused ranges are only the gaps between
            // protected ranges, as we cannot CPU-check HW-protected pages even if they are not in
            // use by an allocated VMO.
            //
            // Invariant: any range not protected by `protected_ranges` is guaranteed unused
            // according to `region_bookkeeper`, so we do not need to intersect with
            // `region_bookkeeper` here. Some ranges covered by `protected_ranges` are unused
            // according to `region_bookkeeper`, but cannot be CPU-checked.
            pr.for_unprotected_ranges(|range| {
                process_unused_region(Region { base: range.begin(), size: range.length() });
            });
        } else {
            self.region_bookkeeper.walk_available_regions(|r| {
                process_unused_region(r);
                true
            });
        }

        for r in todo {
            self.check_unused_range(
                protected_ranges,
                r.base,
                r.size,
                /*and_also_zero=*/ false,
            );
        }
    }

    fn calculate_large_contiguous_region_size(&self) -> u64 {
        const REGION_TRACKER_COUNT: usize = 10;
        let mut largest = [0u64; REGION_TRACKER_COUNT];
        let mut count = 0usize;
        self.region_bookkeeper.walk_available_regions(|r| {
            if count < REGION_TRACKER_COUNT {
                largest[count] = r.size;
                count += 1;
            } else {
                let (min_idx, &min_val) = largest
                    .iter()
                    .enumerate()
                    .min_by_key(|&(_, &val)| val)
                    .expect("REGION_TRACKER_COUNT > 0");
                if r.size > min_val {
                    largest[min_idx] = r.size;
                }
            }
            true
        });
        largest[..count].iter().sum()
    }

    fn dump_pool_stats(&self, regions: &BTreeMap<zx::sys::zx_handle_t, RegionData>) {
        let mut unused_size = 0u64;
        let mut max_free_size = 0u64;
        self.region_bookkeeper.walk_available_regions(|r| {
            unused_size += r.size;
            max_free_size = max_free_size.max(r.size);
            true
        });
        let top_region_sum = self.calculate_large_contiguous_region_size();
        log::info!(
            "{} unused total: {} bytes, max free size {} bytes \
             allocated_region_count(): {} available_region_count(): {}, largest 10 regions {}",
            self.heap_name_str,
            unused_size,
            max_free_size,
            self.region_bookkeeper.allocated_region_count(),
            self.region_bookkeeper.available_region_count(),
            top_region_sum
        );
        for region in regions.values() {
            log::info!(
                "Region koid {} name {} size {}",
                region.koid.raw_koid(),
                region.name,
                region.region.size
            );
        }
    }

    fn dump_pool_high_water_mark(&self) {
        log::info!(
            "{} high_water_mark_used_size: {} bytes, max_free_size_at_high_water_mark: {} bytes",
            self.heap_name_str,
            self.high_water_mark_used_size,
            self.max_free_size_at_high_water_mark
        );
    }

    fn trace_pool_size(&mut self, initial_trace: bool) {
        let used_size = self.region_bookkeeper.allocated_bytes();
        self.used_size_property.set(used_size);
        self.large_contiguous_region_sum_property
            .set(self.calculate_large_contiguous_region_size());
        fuchsia_trace::counter!(c"gfx", self.heap_name, self.counter_id, "size" => used_size);
        let mut trace_high_water_mark = initial_trace;
        if used_size > self.high_water_mark_used_size {
            self.high_water_mark_used_size = used_size;
            trace_high_water_mark = true;
            self.high_water_mark_property.set(self.high_water_mark_used_size);
            self.free_at_high_water_mark_property.set(self.size - self.high_water_mark_used_size);
            let mut max_free_size = 0u64;
            self.region_bookkeeper.walk_available_regions(|r| {
                max_free_size = max_free_size.max(r.size);
                true
            });
            self.max_free_size_at_high_water_mark = max_free_size;
            self.max_free_at_high_water_property.set(self.max_free_size_at_high_water_mark);
            self.dump_pool_high_water_mark();
        }
        if trace_high_water_mark {
            fuchsia_trace::instant!(
                c"gfx",
                c"Increased high water mark",
                fuchsia_trace::Scope::Thread,
                "heap_name" => self.heap_name_str,
                "size" => self.high_water_mark_used_size
            );
        }
    }

    /// Returns `loanable pages / unused pages`.
    ///
    /// Pages chosen to be patterned instead of loaned are still counted as loanable, despite not
    /// actually being loaned-in other words, patterned pages do not count against loaning
    /// efficiency.
    fn get_loanable_efficiency(&self, protected_ranges: Option<&ProtectedRanges>) -> f64 {
        if let Some(pr) = protected_ranges {
            pr.get_efficiency()
        } else if self.is_ever_cpu_accessible {
            1.0
        } else {
            0.0
        }
    }

    /// Returns `loanable pages / total pages`.
    ///
    /// Pages chosen to be patterned instead of loaned are still counted as loanable, despite not
    /// actually being loaned-in other words, patterned pages do not count against the loaned
    /// ratio.
    fn get_loanable_ratio(&self, protected_ranges: Option<&ProtectedRanges>) -> f64 {
        if let Some(pr) = protected_ranges {
            pr.get_loanable_ratio()
        } else if self.is_ever_cpu_accessible {
            if self.size == 0 {
                1.0
            } else {
                let loanable_bytes = self.size - self.allocated_bytes;
                (loanable_bytes as f64) / (self.size as f64)
            }
        } else {
            0.0
        }
    }

    /// Returns loanable bytes.
    ///
    /// Pages chosen to be patterned instead of loaned are still counted as loanable, despite not
    /// actually being loaned-in other words, patterned pages do not count against loanable bytes.
    fn get_loanable_bytes(&self, protected_ranges: Option<&ProtectedRanges>) -> u64 {
        if let Some(pr) = protected_ranges {
            pr.get_loanable_bytes()
        } else if self.is_ever_cpu_accessible {
            self.size - self.allocated_bytes
        } else {
            0
        }
    }

    fn update_loanable_metrics(&mut self, protected_ranges: Option<&ProtectedRanges>) {
        let efficiency = self.get_loanable_efficiency(protected_ranges);
        self.loanable_efficiency_property.set(efficiency);
        self.loanable_ratio_property.set(self.get_loanable_ratio(protected_ranges));
        let loanable_bytes = self.get_loanable_bytes(protected_ranges);
        self.loanable_bytes_property.set(loanable_bytes);
        self.loanable_mebibytes_property.set(loanable_bytes / MIB);
    }
}

/// Transient adapter implementing [`ProtectedRangesControl`] over [`PoolCore`].
///
/// Coordinate-space invariant: [`ProtectedRanges`] operates in `[0, size)` pool-relative offset
/// space matching [`RegionBookkeeper`]; `RangesControl` adds `phys_start` to convert to physical
/// addresses before forwarding to [`ProtectedRangesCoreControl`].
///
/// Pin/HW-protect ordering invariant: every HW-protected page must maintain kernel `pin_count >= 1`
/// across all transitions. Accordingly, `add_protected_range` and `mod_protected_range` pin the
/// new range *before* calling into `ProtectedRangesCoreControl`, while `mod_protected_range` and
/// `del_protected_range` unpin the old range *after* hardware protection has been updated/removed.
struct RangesControl<'a> {
    core: &'a mut PoolCore,
}

impl ProtectedRangesControl for RangesControl<'_> {
    fn is_dynamic(&self) -> bool {
        let heap = self.core.heap.as_ref().expect("heap must be set");
        self.core.owner_rc().borrow_mut().protected_ranges_core_control(heap).is_dynamic()
    }

    fn max_range_count(&self) -> u64 {
        let heap = self.core.heap.as_ref().expect("heap must be set");
        self.core.owner_rc().borrow_mut().protected_ranges_core_control(heap).max_range_count()
    }

    fn range_granularity(&self) -> u64 {
        let heap = self.core.heap.as_ref().expect("heap must be set");
        self.core.owner_rc().borrow_mut().protected_ranges_core_control(heap).range_granularity()
    }

    fn has_mod_protected_range(&self) -> bool {
        let heap = self.core.heap.as_ref().expect("heap must be set");
        self.core
            .owner_rc()
            .borrow_mut()
            .protected_ranges_core_control(heap)
            .has_mod_protected_range()
    }

    fn base(&self) -> u64 {
        0
    }

    fn size(&self) -> u64 {
        self.core.size
    }

    fn add_protected_range(
        &mut self,
        _pr: &ProtectedRanges,
        zero_based_range: Range,
    ) -> Option<zx::Pmt> {
        // We pin/unpin in `add_protected_range` / `del_protected_range` rather than
        // `use_range` / `un_use_range`, because `un_use_range` isn't guaranteed to match previous
        // `use_range` boundaries, while protected ranges are tracked exactly. Pinning prevents
        // Zircon from reclaiming HW-protected pages between a hypothetical sysmem crash and the
        // resulting hard reboot.
        //
        // Pin *before* instructing hardware to protect the range so every HW-protected page keeps
        // kernel `pin_count >= 1` across the transition.
        //
        // TODO(https://fxbug.dev/42178137): When possible, configure sysmem to trigger reboot on
        // driver remove.
        let mut paddr = [0usize; 1];
        // If sysmem cannot pin an already-committed range, panic (triggering hard reboot). Unlike
        // `use_range()`'s commit-which fails cleanly-pinning already-committed pages needs no new
        // page allocation because Zircon does not implicitly decommit pages from contiguous VMOs
        // (and is unlikely to in the future). If Zircon ever changes this, this panic alerts us to
        // handle pin failure explicitly.
        let pmt = {
            let owner_rc = self.core.owner_rc();
            let owner = owner_rc.borrow();
            owner.bti().expect("bti must be initialized for protected ranges").pin(
                zx::BtiOptions::PERM_READ | zx::BtiOptions::CONTIGUOUS,
                self.core.vmo(),
                zero_based_range.begin(),
                zero_based_range.length(),
                &mut paddr,
            )
        }
        .expect("pinning already-committed protected range must succeed");

        let phys_range = Range::begin_length(
            self.core.phys_start + zero_based_range.begin(),
            zero_based_range.length(),
        );
        let heap = self.core.heap.as_ref().expect("heap must be set");
        self.core
            .owner_rc()
            .borrow_mut()
            .protected_ranges_core_control(heap)
            .add_protected_range(phys_range);
        Some(pmt)
    }

    fn del_protected_range(
        &mut self,
        _pr: &ProtectedRanges,
        zero_based_range: Range,
        pmt: Option<zx::Pmt>,
    ) {
        // Remove HW protection *before* unpinning so no HW-protected page ever drops to
        // `pin_count == 0`.
        let phys_range = Range::begin_length(
            self.core.phys_start + zero_based_range.begin(),
            zero_based_range.length(),
        );
        let heap = self.core.heap.as_ref().expect("heap must be set");
        self.core
            .owner_rc()
            .borrow_mut()
            .protected_ranges_core_control(heap)
            .del_protected_range(phys_range);

        // The kernel's pin_count keeps any page pinned if still covered by another active range.
        if let Some(pmt) = pmt {
            // SAFETY: HW protection covering `zero_based_range` was just removed above (or another
            // overlapping range still holds its own pin), so hardware is no longer accessing these
            // pages through this protection range.
            let unpin_status = unsafe { pmt.unpin() };
            assert_eq!(unpin_status, Ok(()), "pmt.unpin() failed");
        }
    }

    fn mod_protected_range(
        &mut self,
        _pr: &ProtectedRanges,
        old_zero_based_range: Range,
        old_pmt: Option<zx::Pmt>,
        new_zero_based_range: Range,
    ) -> Option<zx::Pmt> {
        // Pin the new range *before* modifying HW protection, then unpin `old_pmt` *after* so
        // every HW-protected page maintains `pin_count >= 1` throughout the transition.
        //
        // See `add_protected_range` for why pinning already-committed contiguous VMO pages is
        // expected not to fail (and panics to trigger reboot if Zircon behavior ever changes).
        let mut paddr = [0usize; 1];
        let new_pmt = {
            let owner_rc = self.core.owner_rc();
            let owner = owner_rc.borrow();
            owner.bti().expect("bti must be initialized for protected ranges").pin(
                zx::BtiOptions::PERM_READ | zx::BtiOptions::CONTIGUOUS,
                self.core.vmo(),
                new_zero_based_range.begin(),
                new_zero_based_range.length(),
                &mut paddr,
            )
        }
        .expect("pinning already-committed modified protected range must succeed");

        let old_phys = Range::begin_length(
            self.core.phys_start + old_zero_based_range.begin(),
            old_zero_based_range.length(),
        );
        let new_phys = Range::begin_length(
            self.core.phys_start + new_zero_based_range.begin(),
            new_zero_based_range.length(),
        );
        let heap = self.core.heap.as_ref().expect("heap must be set");
        self.core
            .owner_rc()
            .borrow_mut()
            .protected_ranges_core_control(heap)
            .mod_protected_range(old_phys, new_phys);

        if let Some(pmt) = old_pmt {
            // SAFETY: `new_pmt` is already pinned and HW protection was updated from `old_phys` to
            // `new_phys` above; any pages removed from `old_phys` are no longer HW-protected.
            let unpin_status = unsafe { pmt.unpin() };
            assert_eq!(unpin_status, Ok(()), "pmt.unpin() failed during mod");
        }
        Some(new_pmt)
    }

    fn zero_protected_sub_range(
        &mut self,
        _pr: &ProtectedRanges,
        is_covering_range_explicit: bool,
        zero_based_range: Range,
    ) {
        let phys_range = Range::begin_length(
            self.core.phys_start + zero_based_range.begin(),
            zero_based_range.length(),
        );
        let heap = self.core.heap.as_ref().expect("heap must be set");
        self.core
            .owner_rc()
            .borrow_mut()
            .protected_ranges_core_control(heap)
            .zero_protected_sub_range(is_covering_range_explicit, phys_range);
    }

    fn use_range(&mut self, _pr: &ProtectedRanges, range: Range) -> bool {
        self.core.commit_region(Region { base: range.begin(), size: range.length() }).is_ok()
    }

    fn un_use_range(&mut self, pr: &ProtectedRanges, range: Range) {
        self.core.on_region_unused(Some(pr), Region { base: range.begin(), size: range.length() });
    }
}

/// Configuration for [`ContiguousPooledMemoryAllocator::init_guard_region`].
#[derive(Clone, Copy, Debug)]
pub struct GuardRegionConfig {
    pub guard_region_size: u64,
    pub unused_pages_guarded: bool,
    pub unused_guard_pattern_period_bytes: Option<u64>,
    pub unused_page_check_cycle_period: zx::MonotonicDuration,
    pub internal_guard_regions: bool,
    pub crash_on_guard_failure: bool,
    pub enable_timers: bool,
}

/// Configuration for creating a [`ContiguousPooledMemoryAllocator`].
pub struct ContiguousPooledConfig {
    pub heap_name: &'static CStr,
    /// May be `None` initially, in which case [`ContiguousPooledMemoryAllocator::set_heap`] must
    /// be called before [`MemoryAllocator::set_ready`].
    pub heap: Option<fsysmem2::Heap>,
    pub size: u64,
    /// Requires `is_ever_cpu_accessible` to also be `true`; `ContiguousPooledMemoryAllocator::new`
    /// asserts `!is_always_cpu_accessible || is_ever_cpu_accessible`.
    pub is_always_cpu_accessible: bool,
    pub is_ever_cpu_accessible: bool,
    pub is_ever_zircon_accessible: bool,
    pub is_ready: bool,
    pub can_be_torn_down: bool,
    /// When `true`, spawns background async tasks (trace observer, guard/unused checkers,
    /// protected-range optimization stepper) on the active `fuchsia_async` executor.
    pub enable_async_tasks: bool,
}

/// Contiguous / protected pooled memory allocator.
pub struct ContiguousPooledMemoryAllocator {
    self_weak: Weak<RefCell<Self>>,
    core: PoolCore,
    // Keyed by the returned child `parent_vmo`'s raw `zx_handle_t`. Kept as a sibling field to
    // `core` so `check_guard_page_tick` can iterate `regions` while mutably borrowing `core`
    // without cloning region names. Sound against handle reuse (ABA) because the caller retains
    // `parent_vmo` open until passing it by value to `delete()`, and `delete()` removes the handle
    // from `regions` before `drop(parent_vmo)`.
    regions: BTreeMap<zx::sys::zx_handle_t, RegionData>,
    // Runs in `[0, size)` pool-relative offset space matching `core.region_bookkeeper`;
    // `RangesControl` adds `core.phys_start` to convert to physical addresses.
    protected_ranges: Option<ProtectedRanges>,
    has_protected_ranges_control: bool,
    // On allocate/delete we immediately make the necessary/possible changes via `protected_ranges`
    // to make buffer space usable/best-effort-reclaimable, while this timer spreads further
    // optimization steps over time to avoid churning all loaned pages at once.
    // `step_toward_optimal_min_time` is pushed forward on every allocate/delete so optimization
    // churn does not compound with active allocation churn until the pool settles.
    step_toward_optimal_min_time: Option<fasync::MonotonicInstant>,
    step_timer_task: Option<fasync::Task<()>>,
    enable_async_tasks: bool,
    scope: Option<fasync::Scope>,
    destroy_callbacks: DestroyCallbacks,
}

impl Drop for ContiguousPooledMemoryAllocator {
    fn drop(&mut self) {
        if !std::thread::panicking() && !self.is_empty() {
            log::warn!(
                "ContiguousPooledMemoryAllocator({}) dropped while non-empty (allocated_bytes={})",
                self.core.heap_name_str,
                self.core.allocated_bytes
            );
        }
        // Explicitly cancel `step_timer_task` and drop `scope` first so all background timer and
        // trace-observer tasks stop before unmapping `PoolMapping` or tearing down
        // `protected_ranges`.
        self.step_timer_task.take();
        self.scope.take();
    }
}

impl ContiguousPooledMemoryAllocator {
    /// Creates a new `ContiguousPooledMemoryAllocator` wrapped in `Rc<RefCell<Self>>`.
    pub fn new(
        owner: Weak<RefCell<dyn MemoryAllocatorOwner>>,
        parent_node: &inspect::Node,
        config: ContiguousPooledConfig,
    ) -> Rc<RefCell<Self>> {
        assert!(!config.is_always_cpu_accessible || config.is_ever_cpu_accessible);
        let id = next_allocator_id();
        let heap_name_str = config.heap_name.to_str().expect("heap_name must be valid UTF-8");
        let child_name = zx::Name::new_lossy(&format!("{heap_name_str}-child"));
        let counter_id = NEXT_COUNTER_ID.fetch_add(1, Ordering::Relaxed);
        let page_size = u64::from(zx::system_get_page_size());

        let node = parent_node.create_child(heap_name_str);
        node.record_uint("size", config.size);
        node.record_uint("id", id);
        let high_water_mark_property = node.create_uint("high_water_mark", 0);
        let free_at_high_water_mark_property =
            node.create_uint("free_at_high_water_mark", config.size);
        let used_size_property = node.create_uint("used_size", 0);
        let allocations_failed_property = node.create_uint("allocations_failed", 0);
        let last_allocation_failed_timestamp_ns_property =
            node.create_uint("last_allocation_failed_timestamp_ns", 0);
        let commits_failed_property = node.create_uint("commits_failed", 0);
        // Keep historical Inspect property name spelling ("last_commit_failed_timstamp_ns") for
        // Inspect-selector compatibility.
        let last_commit_failed_timestamp_ns_property =
            node.create_uint("last_commit_failed_timstamp_ns", 0);
        let allocations_failed_fragmentation_property =
            node.create_uint("allocations_failed_fragmentation", 0);
        let max_free_at_high_water_property =
            node.create_uint("max_free_at_high_water", config.size);
        let is_ready_property = node.create_bool("is_ready", config.is_ready);
        let failed_guard_region_checks_property = node.create_uint("failed_guard_region_checks", 0);
        let last_failed_guard_region_check_timestamp_ns_property =
            node.create_uint("last_failed_guard_region_check_timestamp_ns", 0);
        let large_contiguous_region_sum_property =
            node.create_uint("large_contiguous_region_sum", 0);

        let loanable_efficiency_property = node.create_double(
            "loanable_efficiency",
            if config.is_ever_cpu_accessible { 1.0 } else { 0.0 },
        );
        let loanable_ratio_property = node
            .create_double("loanable_ratio", if config.is_ever_cpu_accessible { 1.0 } else { 0.0 });
        let loanable_bytes_property = node.create_uint(
            "loanable_bytes",
            if config.is_ever_cpu_accessible { config.size } else { 0 },
        );
        let loanable_mebibytes_property = node.create_uint(
            "loanable_mebibytes",
            if config.is_ever_cpu_accessible { config.size / MIB } else { 0 },
        );

        let heap_properties = build_heap_properties(
            config.is_always_cpu_accessible,
            config.is_ever_zircon_accessible,
        );

        let scope = if config.enable_async_tasks {
            Some(fasync::Scope::new_with_name(format!("pool-{heap_name_str}")))
        } else {
            None
        };

        let rc = Rc::new_cyclic(|weak| {
            let core = PoolCore {
                id,
                owner,
                heap_properties,
                heap_name: config.heap_name,
                heap_name_str,
                heap: config.heap,
                counter_id,
                child_name,
                guard_region_size: 0,
                guard_region_data: Vec::new(),
                guard_region_copy: Vec::new(),
                crash_on_guard_failure: false,
                has_internal_guard_regions: false,
                contiguous_vmo: None,
                region_bookkeeper: RegionBookkeeper::new(),
                allocated_bytes: 0,
                phys_start: 0,
                size: config.size,
                is_always_cpu_accessible: config.is_always_cpu_accessible,
                is_ever_cpu_accessible: config.is_ever_cpu_accessible,
                can_decommit: false,
                #[cfg(test)]
                fail_commit_region_after: std::cell::Cell::new(None),
                is_ready: config.is_ready,
                can_be_torn_down: config.can_be_torn_down,
                is_setup_unused_pages_called: false,
                failed_guard_region_checks: 0,
                high_water_mark_used_size: 0,
                max_free_size_at_high_water_mark: 0,
                node,
                high_water_mark_property,
                free_at_high_water_mark_property,
                used_size_property,
                allocations_failed_property,
                last_allocation_failed_timestamp_ns_property,
                commits_failed_property,
                last_commit_failed_timestamp_ns_property,
                allocations_failed_fragmentation_property,
                max_free_at_high_water_property,
                is_ready_property,
                failed_guard_region_checks_property,
                last_failed_guard_region_check_timestamp_ns_property,
                large_contiguous_region_sum_property,
                loanable_efficiency_property,
                loanable_ratio_property,
                loanable_bytes_property,
                loanable_mebibytes_property,
                unused_guard_data_size: page_size,
                unused_guard_pattern_words: Vec::new(),
                unused_pages_guarded: false,
                unused_page_check_cycle_period: DEFAULT_UNUSED_PAGE_CHECK_CYCLE_PERIOD,
                unused_check_phase: 0,
                mapping: None,
                unused_guard_pattern_period_bytes: UNUSED_GUARD_PATTERN_PERIOD_PAGES * page_size,
                unused_to_pattern_bytes: UNUSED_TO_PATTERN_PAGES * page_size,
                deleted_regions_count: 0,
                deleted_regions_next: 0,
                deleted_regions: Vec::new(),
                decommit_error_next_log_time: zx::MonotonicInstant::INFINITE_PAST,
                max_supported_alignment_log2: 0,
                #[cfg(test)]
                fail_next_allocate: None,
            };
            RefCell::new(Self {
                self_weak: weak.clone(),
                core,
                regions: BTreeMap::new(),
                protected_ranges: None,
                has_protected_ranges_control: false,
                step_toward_optimal_min_time: None,
                step_timer_task: None,
                enable_async_tasks: config.enable_async_tasks,
                scope,
                destroy_callbacks: DestroyCallbacks::default(),
            })
        });

        if config.enable_async_tasks {
            let weak = Rc::downgrade(&rc);
            if let Some(scope) = rc.borrow().scope.as_ref() {
                scope.spawn_local(async move {
                    let observer = fuchsia_trace_observer::TraceObserver::new();
                    while observer.on_state_changed().await.is_ok() {
                        let Some(strong) = weak.upgrade() else {
                            return;
                        };
                        // Emit an initial pool size counter datapoint at/near the start of tracing.
                        strong.borrow_mut().core.trace_pool_size(true);
                    }
                });
            }
        }

        rc
    }

    /// Initializes the pool backed by a contiguous VMO created via `zx::Vmo::create_contiguous`.
    /// `alignment_log2` is clamped up to system page alignment.
    pub fn init(&mut self, mut alignment_log2: u32) -> Result<(), zx::Status> {
        let page_size = u64::from(zx::system_get_page_size());
        let system_page_alignment = page_size.trailing_zeros();
        if alignment_log2 < system_page_alignment {
            alignment_log2 = system_page_alignment;
        }
        self.core.max_supported_alignment_log2 = alignment_log2;
        let vmo_size = check_round_up_u64(self.core.size, page_size).ok_or_else(|| {
            log::error!("size overflow heap_name: {}", self.core.heap_name_str);
            zx::Status::INVALID_ARGS
        })?;
        let vmo_size_usize = usize::try_from(vmo_size).map_err(|_| zx::Status::INVALID_ARGS)?;
        let local_contiguous_vmo = {
            let owner_rc = self.core.owner_rc();
            let owner = owner_rc.borrow();
            let bti = owner.bti().ok_or_else(|| {
                log::error!(
                    "Could not allocate contiguous memory: no BTI initialized, heap_name: {}",
                    self.core.heap_name_str
                );
                zx::Status::NO_MEMORY
            })?;
            zx::Vmo::create_contiguous(bti, vmo_size_usize, alignment_log2)
        }
        .map_err(|status| {
            log::error!(
                "Could not allocate contiguous memory, status {status} heap_name: {}",
                self.core.heap_name_str
            );
            status
        })?;
        self.init_common(local_contiguous_vmo)
    }

    /// Initializes the pool backed by a physical VMO at `paddr` (used for VDEC / TEE-managed
    /// physical ranges).
    pub fn init_physical(&mut self, paddr: u64) -> Result<(), zx::Status> {
        self.core.max_supported_alignment_log2 =
            if paddr != 0 { paddr.trailing_zeros() } else { u64::BITS };
        let page_size = u64::from(zx::system_get_page_size());
        let vmo_size = check_round_up_u64(self.core.size, page_size).ok_or_else(|| {
            log::error!("size overflow heap_name: {}", self.core.heap_name_str);
            zx::Status::INVALID_ARGS
        })?;
        let local_contiguous_vmo = {
            let owner_rc = self.core.owner_rc();
            let owner = owner_rc.borrow();
            owner.create_physical_vmo(paddr, vmo_size)
        }
        .map_err(|status| {
            log::error!(
                "Failed to create physical VMO: {status} heap_name: {}",
                self.core.heap_name_str
            );
            status
        })?;
        self.init_common(local_contiguous_vmo)
    }

    fn init_common(&mut self, local_contiguous_vmo: zx::Vmo) -> Result<(), zx::Status> {
        local_contiguous_vmo.set_name(&zx::Name::new_lossy(self.core.heap_name_str)).map_err(
            |status| {
                log::error!("Failed vmo.set_name(...): {status}");
                status
            },
        )?;

        let info = local_contiguous_vmo.info().map_err(|status| {
            log::error!("Failed local_contiguous_vmo.info() - status: {status}");
            status
        })?;
        let is_paged = info.flags.contains(zx::VmoInfoFlags::PAGED);
        // Only secure/protected RAM ever uses a physical VMO.
        debug_assert!(is_paged || !self.core.is_ever_cpu_accessible);
        // Paged VMOs are cached by default; physical VMOs are uncached by default.
        debug_assert_eq!(is_paged, info.cache_policy() == zx::CachePolicy::Cached);
        // We do not assert `info.flags.contains(zx::VmoInfoFlags::CONTIGUOUS)` because `fake-bti`
        // in unit tests does not produce a contiguous VMO; outside tests we rely on the VMO
        // actually having `VmoInfoFlags::CONTIGUOUS`.

        // Regardless of CPU or RAM domain, and regardless of contiguous or physical VMO, use the
        // CPU cache whenever safe:
        //
        // * When `is_always_cpu_accessible`: cached for performance and because on uncached
        //   mappings `memcpy` can fail obscurely with non-aligned access faults (including inside
        //   syscalls copying directly to the VMO).
        // * When `!is_always_cpu_accessible && is_ever_cpu_accessible` (part-time protected pools):
        //   uncached prevents speculative prefetching into HW-protected ranges (which causes
        //   aarch64 DECERR SErrors). An alternative would be dynamically mapping only pages known
        //   to be unprotected, but a whole-VMO uncached mapping is simpler and fast enough since
        //   only a small fraction of pages are accessed.
        // * When `!is_ever_cpu_accessible` (full-time protected pools): keep the VMO uncached and
        //   do not map it into sysmem's VMAR at all.
        // Zircon only permits `ZX_VMO_CHILD_SLICE` on `UnCached` paged VMOs when
        // `ZX_INFO_VMO_CONTIGUOUS` is set; under `fake-bti` in unit tests, `create_contiguous`
        // returns a non-contiguous paged VMO (where HW-protected speculative prefetching does not
        // exist), so keep it `Cached` so slice children succeed.
        let is_fake_bti_paged = is_paged && !info.flags.contains(zx::VmoInfoFlags::CONTIGUOUS);
        let desired_cache_policy = if self.core.is_always_cpu_accessible || is_fake_bti_paged {
            zx::CachePolicy::Cached
        } else {
            zx::CachePolicy::UnCached
        };
        if info.cache_policy() != desired_cache_policy {
            local_contiguous_vmo.set_cache_policy(desired_cache_policy).map_err(|status| {
                log::error!(
                    "Failed to set_cache_policy() ({}) - status: {status}",
                    if is_paged { "contig paged VMO" } else { "not paged VMO" }
                );
                status
            })?;
        }

        let mut addrs = [0usize; 1];
        // In unit tests, `fake-bti` provides a fake `zx_bti_pin` that tolerates
        // `zx::BtiOptions::CONTIGUOUS` even though `local_contiguous_vmo` does not actually have
        // `zx::VmoInfoFlags::CONTIGUOUS`.
        let pool_pmt = {
            let owner_rc = self.core.owner_rc();
            let owner = owner_rc.borrow();
            let bti = owner.bti().ok_or_else(|| {
                log::error!("Could not pin memory: no BTI initialized");
                zx::Status::NO_MEMORY
            })?;
            bti.pin(
                zx::BtiOptions::PERM_READ | zx::BtiOptions::PERM_WRITE | zx::BtiOptions::CONTIGUOUS,
                &local_contiguous_vmo,
                0,
                self.core.size,
                &mut addrs,
            )
        }
        .map_err(|status| {
            log::error!("Could not pin memory, status {status}");
            status
        })?;
        self.core.phys_start = addrs[0] as u64;
        // Intentionally do not relax `max_supported_alignment_log2` based on lucky `phys_start`.

        // Contiguous/physical VMOs remain physically contiguous without staying pinned; unpinning
        // is required so unused pages of a contiguous VMO can be decommitted/loaned.
        // SAFETY: We only pinned to discover `phys_start`; no DMA has been started on this pool.
        let unpin_status = unsafe { pool_pmt.unpin() };
        debug_assert_eq!(unpin_status, Ok(()));

        // Map `contiguous_vmo` only when `is_ever_cpu_accessible`, and cached only when
        // `is_always_cpu_accessible`, to avoid wasting VMAR space or triggering SErrors from
        // speculative prefetching of full-time HW-protected pages.
        //
        // TODO(https://fxbug.dev/42179016): Currently Zircon's physmap has
        // `!is_always_cpu_accessible` pages mapped cached, which is suspected to be the cause of
        // some SErrors related to `protected_memory_size` (one fix would be mapping those
        // contiguous VMO pages uncached in the physmap).
        self.core.mapping = if self.core.is_ever_cpu_accessible {
            let mapping =
                PoolMapping::map(&local_contiguous_vmo, self.core.size).map_err(|status| {
                    log::error!("mapping contiguous_vmo failed - fatal - status: {status}");
                    status
                })?;
            Some(mapping)
        } else {
            None
        };

        // Assume cannot decommit until proven otherwise. Paged CPU-accessible VMOs may or may not
        // support decommit depending on whether it was enabled via kernel command-line flag; probe
        // support by attempting a decommit and committing the page back. Full-time protected
        // (`!is_ever_cpu_accessible`) pools must never be decommitted/loaned.
        self.core.can_decommit = false;
        if is_paged && self.core.is_ever_cpu_accessible {
            let page_size = u64::from(zx::system_get_page_size());
            if local_contiguous_vmo.op_range(zx::VmoOp::DECOMMIT, 0, page_size).is_ok() {
                local_contiguous_vmo.op_range(zx::VmoOp::COMMIT, 0, page_size).map_err(
                    |status| {
                        log::error!(
                            "ZX_VMO_OP_COMMIT failed on contiguous vmo where ZX_VMO_OP_DECOMMIT \
                         succeeded - status: {status}"
                        );
                        status
                    },
                )?;
                self.core.can_decommit = true;
            }
        }

        self.core.contiguous_vmo = Some(local_contiguous_vmo);
        self.core
            .region_bookkeeper
            .add_region(Region { base: 0, size: self.core.size })
            .expect("adding initial pool region must succeed");
        Ok(())
    }

    /// Initializes external/internal guard regions and unused-page DMA-corruption checking.
    /// Must be called after `init()`.
    pub fn init_guard_region(&mut self, config: GuardRegionConfig) {
        assert!(self.regions.is_empty());
        assert_eq!(self.core.guard_region_size, 0);
        assert!(self.core.guard_region_data.is_empty());
        assert!(self.core.contiguous_vmo.is_some());
        assert!(self.core.mapping.is_some());
        assert!(!self.core.unused_pages_guarded);
        assert!(self.core.is_ever_cpu_accessible);

        let page_size = u64::from(zx::system_get_page_size());
        assert_eq!(config.guard_region_size % page_size, 0);
        assert!(config.guard_region_size.checked_mul(2).is_some_and(|v| v <= self.core.size));
        if let Some(period) = config.unused_guard_pattern_period_bytes {
            assert!(
                period >= self.core.unused_to_pattern_bytes && period % page_size == 0,
                "invalid unused_guard_pattern_period_bytes: {period:#x}"
            );
        }

        let mut min_guard_data_size = config.guard_region_size;
        if config.enable_timers && self.scope.is_none() {
            self.scope =
                Some(fasync::Scope::new_with_name(format!("pool-{}", self.core.heap_name_str)));
            self.enable_async_tasks = true;
        }

        if config.unused_pages_guarded {
            self.core.unused_pages_guarded = true;
            if let Some(period) = config.unused_guard_pattern_period_bytes {
                self.core.unused_guard_pattern_period_bytes = period;
            }
            self.core.unused_page_check_cycle_period = config.unused_page_check_cycle_period;
            self.core.deleted_regions = vec![None; NUM_DELETED_REGIONS];
            min_guard_data_size = min_guard_data_size.max(self.core.unused_guard_data_size);
        }

        assert_eq!(min_guard_data_size % page_size, 0);
        self.core.guard_region_data =
            (0..min_guard_data_size as usize).map(|i| ((i + 1) % 256) as u8).collect();
        if config.unused_pages_guarded {
            let guard_bytes =
                &self.core.guard_region_data[..self.core.unused_guard_data_size as usize];
            self.core.unused_guard_pattern_words = guard_bytes
                .chunks_exact(std::mem::size_of::<u64>())
                .map(|chunk| u64::from_ne_bytes(chunk.try_into().expect("8-byte chunk")))
                .collect();
            if config.enable_timers {
                self.spawn_unused_page_checkers();
            }
        }

        if config.guard_region_size == 0 {
            return;
        }
        self.core.guard_region_size = config.guard_region_size;
        // Internal guard regions expect pages to be always CPU-accessible. For part-time protected
        // memory they would be severely limited anyway due to HW protection range granularity and
        // limited HW protection range count.
        self.core.has_internal_guard_regions =
            config.internal_guard_regions && self.core.is_always_cpu_accessible;
        self.core.guard_region_copy = vec![0u8; config.guard_region_size as usize];
        self.core.crash_on_guard_failure = config.crash_on_guard_failure;

        // Initialize external guard regions at beginning and end of pool.
        let ext_regions = [
            Region { base: 0, size: config.guard_region_size },
            Region {
                base: self.core.size - config.guard_region_size,
                size: config.guard_region_size,
            },
        ];
        for r in ext_regions {
            let status = self.core.region_bookkeeper.subtract_region(r);
            assert_eq!(status, Ok(()));
            let write_status = self
                .core
                .vmo()
                .write(&self.core.guard_region_data[..config.guard_region_size as usize], r.base);
            assert_eq!(write_status, Ok(()));
        }

        if config.enable_timers {
            self.spawn_guard_checker();
        }
    }

    /// Sets up unused pages (patterning guard pages and loaning/decommitting the rest).
    ///
    /// # Executor-turn ordering constraint
    ///
    /// * When `is_always_cpu_accessible`, this must be called after `init_guard_region()` (if any)
    ///   during the *same* executor turn (before yielding back to the executor), because
    ///   `is_ready` is already `true` and allocations could otherwise arrive before unused pages
    ///   are patterned/loaned.
    /// * When `!is_always_cpu_accessible`, this is called during `set_ready()`.
    pub fn setup_unused_pages(&mut self) {
        assert!(self.core.is_ever_cpu_accessible);
        assert!(
            (self.core.is_always_cpu_accessible
                && self.core.is_ready
                && self.protected_ranges.is_none())
                || self.protected_ranges.as_ref().is_some_and(|pr| pr.ranges().is_empty())
        );
        assert!(!self.core.is_setup_unused_pages_called);
        self.core.is_setup_unused_pages_called = true;
        let mut todo = Vec::new();
        self.core.region_bookkeeper.walk_available_regions(|r| {
            todo.push(r);
            true
        });
        for region in todo {
            self.core.on_region_unused(self.protected_ranges.as_ref(), region);
        }
    }

    /// Sets the `Heap` identity before `set_ready()` if it was not known at construction time.
    pub fn set_heap(&mut self, heap: fsysmem2::Heap) {
        debug_assert!(self.core.heap.is_none());
        debug_assert!(!self.core.is_ready);
        self.core.heap = Some(heap);
    }

    /// Returns the underlying pool VMO (for unit tests).
    #[cfg(test)]
    pub fn pool_vmo_for_test(&self) -> &zx::Vmo {
        self.core.vmo()
    }

    /// Returns the offset of an allocated child VMO inside the pool (for unit tests).
    #[cfg(test)]
    pub fn vmo_region_offset_for_test(&self, vmo: &zx::Vmo) -> u64 {
        self.regions[&vmo.raw_handle()].region.base + self.core.guard_region_size
    }

    /// Returns the number of detected guard-region or unused-page pattern check failures.
    #[cfg(test)]
    pub fn failed_guard_region_checks(&self) -> u64 {
        self.core.failed_guard_region_checks
    }

    fn spawn_guard_checker(&mut self) {
        let weak = self.self_weak.clone();
        if let Some(scope) = self.scope.as_ref() {
            scope.spawn_local(async move {
                loop {
                    fasync::Timer::new(fasync::MonotonicInstant::after(GUARD_CHECK_INTERVAL)).await;
                    let Some(strong) = weak.upgrade() else {
                        return;
                    };
                    strong.borrow_mut().check_guard_page_tick();
                }
            });
        }
    }

    fn check_guard_page_tick(&mut self) {
        self.core.check_external_guard_regions();
        if !self.core.has_internal_guard_regions {
            return;
        }
        for region_data in self.regions.values() {
            self.core.check_guard_region_data_for_entry(region_data.region, &region_data.name);
        }
    }

    fn spawn_unused_page_checkers(&mut self) {
        let step_period = zx::MonotonicDuration::from_nanos(
            self.core.unused_page_check_cycle_period.into_nanos()
                / (UNUSED_CHECK_PARTIAL_COUNT as i64),
        );
        let weak_unused = self.self_weak.clone();
        let weak_recent = self.self_weak.clone();
        if let Some(scope) = self.scope.as_ref() {
            scope.spawn_local(async move {
                loop {
                    fasync::Timer::new(fasync::MonotonicInstant::after(step_period)).await;
                    let Some(strong) = weak_unused.upgrade() else {
                        return;
                    };
                    strong.borrow_mut().check_unused_pages_tick();
                }
            });
            scope.spawn_local(async move {
                // Run the first check immediately on the next executor poll, then repeat
                // periodically.
                loop {
                    {
                        let Some(strong) = weak_recent.upgrade() else {
                            return;
                        };
                        strong.borrow_mut().check_unused_recently_pages_tick();
                    }
                    fasync::Timer::new(fasync::MonotonicInstant::after(
                        UNUSED_RECENTLY_PAGE_CHECK_PERIOD,
                    ))
                    .await;
                }
            });
        }
    }

    fn check_unused_pages_tick(&mut self) {
        if !self.core.is_ready {
            return;
        }
        let page_size = u64::from(zx::system_get_page_size());
        let phase = self.core.unused_check_phase;
        let start = check_round_down_u64(
            phase.checked_mul(self.core.size).expect("unused_check start overflow")
                / UNUSED_CHECK_PARTIAL_COUNT,
            page_size,
        )
        .unwrap();
        let end = check_round_down_u64(
            (phase + 1).checked_mul(self.core.size).expect("unused_check end overflow")
                / UNUSED_CHECK_PARTIAL_COUNT,
            page_size,
        )
        .unwrap();
        self.core.check_any_unused_pages(self.protected_ranges.as_ref(), start, end);
        self.core.unused_check_phase = (phase + 1) % UNUSED_CHECK_PARTIAL_COUNT;
    }

    fn check_unused_recently_pages_tick(&mut self) {
        if !self.core.is_ready {
            return;
        }
        let now_ish = fasync::MonotonicInstant::now();
        let mut to_check = Vec::new();
        if self.core.deleted_regions_count > 0 {
            let mut idx = if self.core.deleted_regions_next == 0 {
                NUM_DELETED_REGIONS - 1
            } else {
                self.core.deleted_regions_next - 1
            };
            for _ in 0..self.core.deleted_regions_count {
                if let Some(deleted) = self.core.deleted_regions[idx].as_ref() {
                    if now_ish - deleted.when_freed > UNUSED_RECENTLY_AGE_THRESHOLD {
                        break;
                    }
                    to_check.push(deleted.region);
                }
                idx = if idx == 0 { NUM_DELETED_REGIONS - 1 } else { idx - 1 };
            }
        }
        for region in to_check {
            self.core.check_any_unused_pages(
                self.protected_ranges.as_ref(),
                region.base,
                region.end(),
            );
        }
    }

    // Schedules or pushes forward the incremental protection-range optimization timer. Every
    // allocate/delete resets `step_toward_optimal_min_time` so optimization steps spread over time
    // and wait for active allocation churn to settle rather than compounding churn on loaned pages.
    fn ensure_stepping_toward_optimal_protected_ranges(&mut self) {
        if !self.enable_async_tasks {
            return;
        }
        let min_time = fasync::MonotonicInstant::after(STEP_TOWARD_OPTIMAL_PROTECTED_RANGES_PERIOD);
        self.step_toward_optimal_min_time = Some(min_time);
        if self.step_timer_task.is_some() {
            return;
        }
        let weak = self.self_weak.clone();
        if let Some(scope) = self.scope.as_ref() {
            let task = scope.compute_local(async move {
                loop {
                    let deadline = {
                        let Some(strong) = weak.upgrade() else {
                            return;
                        };
                        let mut this = strong.borrow_mut();
                        match this.step_toward_optimal_min_time {
                            Some(t) => t,
                            None => {
                                let _old_task = this.step_timer_task.take();
                                drop(this);
                                return;
                            }
                        }
                    };
                    fasync::Timer::new(deadline).await;
                    let Some(strong) = weak.upgrade() else {
                        return;
                    };
                    let mut this_guard = strong.borrow_mut();
                    let this = &mut *this_guard;
                    let now = fasync::MonotonicInstant::now();
                    if this.step_toward_optimal_min_time.is_some_and(|min_t| now >= min_t) {
                        let done = match this.protected_ranges.as_mut() {
                            Some(pr) => {
                                let mut control = RangesControl { core: &mut this.core };
                                pr.step_toward_optimal_ranges(&mut control)
                            }
                            None => true,
                        };
                        this.core.update_loanable_metrics(this.protected_ranges.as_ref());
                        let ratio = this.core.get_loanable_ratio(this.protected_ranges.as_ref());
                        let eff = this.core.get_loanable_efficiency(this.protected_ranges.as_ref());
                        if done {
                            log::info!(
                                "step_toward_optimal_protected_ranges() - done: {done} \
                                 loaned ratio: {ratio} loaning efficiency: {eff}"
                            );
                            let _old_task = this.step_timer_task.take();
                            drop(this_guard);
                            return;
                        } else {
                            log::debug!(
                                "step_toward_optimal_protected_ranges() - done: {done} \
                                 loaned ratio: {ratio} loaning efficiency: {eff}"
                            );
                            this.step_toward_optimal_min_time =
                                Some(now + STEP_TOWARD_OPTIMAL_PROTECTED_RANGES_PERIOD);
                        }
                    }
                }
            });
            self.step_timer_task = Some(task);
        }
    }

    /// Undoes the post-commit portion of a failed `allocate()` and returns `region` to
    /// `region_bookkeeper`.
    ///
    /// * If `added_protected_range` is `Some`, deletes that protected range (mirroring the
    ///   protected-range branch of `delete()`); the region's pages are covered by HW protection
    ///   bookkeeping, so they're not re-patterned or re-loaned here.
    /// * Otherwise, if the pool is ever CPU-accessible, re-patterns/re-loans the region's unused
    ///   (unprotected) pages via `on_region_unused` (mirroring the non-protected branch of
    ///   `delete()`), undoing `check_unused_range`'s zeroing and `commit_region`'s re-commit.
    ///
    /// Preconditions:
    /// * `region` was obtained from `region_bookkeeper` and committed earlier in the same
    ///   `allocate()` call, and hasn't been inserted into `self.regions`.
    /// * No child VMO (or other handle) aliasing `region` is still alive, since
    ///   `on_region_unused` writes guard patterns into / decommits the region's pages.
    /// * `added_protected_range` is `Some` iff `ProtectedRanges::add_range` succeeded for
    ///   `region` in this `allocate()` call (`None` if it failed or wasn't attempted).
    fn rollback_post_commit_allocation(
        &mut self,
        region: Region,
        added_protected_range: Option<Range>,
    ) {
        if let Some(old_range) = added_protected_range {
            if let Some(pr) = self.protected_ranges.as_mut() {
                let mut control = RangesControl { core: &mut self.core };
                pr.delete_range(&mut control, old_range);
            }
            self.ensure_stepping_toward_optimal_protected_ranges();
            self.core.update_loanable_metrics(self.protected_ranges.as_ref());
        } else if self.core.is_ever_cpu_accessible {
            self.core.on_region_unused(self.protected_ranges.as_ref(), region);
        }
        self.core.region_bookkeeper.return_region(region);
    }
}

impl MemoryAllocator for ContiguousPooledMemoryAllocator {
    fn allocate(
        &mut self,
        raw_vmo_size: u64,
        min_physical_alignment: Option<u64>,
        settings: &fsysmem2::SingleBufferSettings,
        name: Option<&str>,
        _buffer_collection_id: u64,
        _buffer_index: u32,
    ) -> Result<zx::Vmo, zx::Status> {
        let size_bytes = settings.buffer_settings.as_ref().and_then(|s| s.size_bytes).unwrap_or(0);
        fuchsia_trace::duration!(
            c"gfx",
            c"ContiguousPooledMemoryAllocator::Allocate",
            "size_bytes" => size_bytes
        );

        let page_size = u64::from(zx::system_get_page_size());
        debug_assert_eq!(raw_vmo_size % page_size, 0, "raw_vmo_size: {raw_vmo_size:#x}");
        debug_assert_eq!(
            settings.buffer_settings.as_ref().and_then(|s| s.raw_vmo_size),
            Some(raw_vmo_size)
        );
        if !self.core.is_ready {
            log::error!("heap_name: {} is not ready, failing", self.core.heap_name_str);
            return Err(zx::Status::BAD_STATE);
        }

        let internal_guard_size =
            if self.core.has_internal_guard_regions { self.core.guard_region_size } else { 0 };
        // Reserve `raw_vmo_size + self.core.guard_region_size * 2` even when only external guard
        // regions are enabled, keeping allocation sizing uniform regardless of internal guard
        // enablement.
        let allocation_size = raw_vmo_size
            .checked_add(self.core.guard_region_size.saturating_mul(2))
            .ok_or(zx::Status::NO_MEMORY)?;

        let mut alignment = page_size;
        if let Some(min_align) = min_physical_alignment {
            if self.core.has_internal_guard_regions {
                log::error!(
                    "has_internal_guard_regions and min_physical_alignment not supported together"
                );
                return Err(zx::Status::NOT_SUPPORTED);
            }
            alignment = alignment.max(min_align);
            let max_supported =
                1u64.checked_shl(self.core.max_supported_alignment_log2).unwrap_or(u64::MAX);
            if alignment > max_supported {
                log::error!("alignment > (1 << max_supported_alignment_log2)");
                return Err(zx::Status::NOT_SUPPORTED);
            }
        }

        let region = match self.core.region_bookkeeper.get_region(allocation_size, alignment) {
            Ok(r) => r,
            Err(status) => {
                log::warn!(
                    "get_region failed (out of space?) - size: {raw_vmo_size} status: {status}"
                );
                self.core.dump_pool_stats(&self.regions);
                if let Some(owner_rc) = self.core.owner.upgrade() {
                    owner_rc.borrow_mut().on_allocation_failure();
                }
                self.core.allocations_failed_property.add(1);
                self.core
                    .last_allocation_failed_timestamp_ns_property
                    .set(zx::MonotonicInstant::get().into_nanos() as u64);
                let mut unused_size = 0u64;
                self.core.region_bookkeeper.walk_available_regions(|r| {
                    unused_size += r.size;
                    true
                });
                if unused_size >= allocation_size {
                    // Enough unused memory total, so failure was due to fragmentation.
                    self.core.allocations_failed_fragmentation_property.add(1);
                }
                return Err(status);
            }
        };

        // Commit the whole `region` at once (unlike decommitting, where we only decommit the
        // non-patterned gaps): committing a range that overlaps already-committed unused guard
        // pages (never decommitted) or protected pages (not decommitted) leaves them untouched and
        // commits only any decommitted gaps between them. This `commit_region()` can also overlap
        // (spatially, not temporally) a possibly-larger `commit_region()` issued by
        // `protected_ranges` via `RangesControl::use_range()`.
        if let Err(status) = self.core.commit_region(region) {
            log::warn!(
                "commit_region() failed (OOM?) - allocation_size: {allocation_size} status: {status}"
            );
            self.core.commits_failed_property.add(1);
            self.core
                .last_commit_failed_timestamp_ns_property
                .set(zx::MonotonicInstant::get().into_nanos() as u64);
            self.core.region_bookkeeper.return_region(region);
            return Err(status);
        }

        // When `!is_always_cpu_accessible`, skip CPU zeroing because any HW "scramble" feature
        // would potentially make REE zeroes appear non-zero to protected-mode devices; the TEE
        // zeroes the range once HW protection is active.
        self.core.check_unused_range(
            self.protected_ranges.as_ref(),
            region.base,
            region.size,
            /*and_also_zero=*/ self.core.is_always_cpu_accessible,
        );

        debug_assert_eq!(
            self.protected_ranges.is_some(),
            !self.core.is_always_cpu_accessible && self.core.is_ever_cpu_accessible
        );
        let mut added_protected_range: Option<Range> = None;
        if !self.core.is_always_cpu_accessible {
            let new_range = Range::begin_length(region.base, region.size);
            if let Some(pr) = self.protected_ranges.as_mut() {
                let added = {
                    let mut control = RangesControl { core: &mut self.core };
                    pr.add_range(&mut control, new_range)
                };
                if !added {
                    self.rollback_post_commit_allocation(region, None);
                    return Err(zx::Status::NO_MEMORY);
                }
                added_protected_range = Some(new_range);
                self.ensure_stepping_toward_optimal_protected_ranges();
            } else {
                debug_assert!(!self.core.is_ever_cpu_accessible);
                // The covering range is VDEC (or similar), which is an implicit range
                // (`is_covering_range_explicit = false`) rather than an explicitly added range.
                // With newer firmware `is_dynamic()` is true and we zero via
                // `zero_protected_sub_range`; on older firmware where `is_dynamic()` is false,
                // `ZeroProtectedSubRange` is unavailable so we cannot zero the protected buffer.
                if self.has_protected_ranges_control {
                    let heap = self.core.heap.as_ref().expect("heap must be set");
                    let phys_range = Range::begin_length(
                        self.core.phys_start + new_range.begin(),
                        new_range.length(),
                    );
                    let owner_rc = self.core.owner_rc();
                    let mut owner = owner_rc.borrow_mut();
                    let ctrl = owner.protected_ranges_core_control(heap);
                    if ctrl.is_dynamic() {
                        ctrl.zero_protected_sub_range(false, phys_range);
                    }
                }
            }
        }

        // We do not place internal guard regions around `!is_always_cpu_accessible` buffers, since
        // a guard page could already be under a protected range and deprotecting a page is
        // expected to change/scramble its contents (to ensure no protected data can be read back).
        debug_assert!(self.core.is_always_cpu_accessible || internal_guard_size == 0);
        if internal_guard_size > 0 {
            let guard_section_len = self.core.guard_region_size as usize;
            let pre_write_res = self
                .core
                .vmo()
                .write(&self.core.guard_region_data[..guard_section_len], region.base);
            if let Err(status) = pre_write_res {
                log::error!("Failed to write pre-guard region: {status}");
                self.rollback_post_commit_allocation(region, added_protected_range);
                return Err(status);
            }
            let post_write_res = self.core.vmo().write(
                &self.core.guard_region_data[..guard_section_len],
                region.base + internal_guard_size + raw_vmo_size,
            );
            if let Err(status) = post_write_res {
                log::error!("Failed to write post-guard region: {status}");
                self.rollback_post_commit_allocation(region, added_protected_range);
                return Err(status);
            }
        }

        let create_child_res = {
            #[cfg(test)]
            let injected = match self.core.fail_next_allocate {
                Some(AllocateFailPoint::CreateChild(status)) => {
                    self.core.fail_next_allocate = None;
                    Some(Err(status))
                }
                _ => None,
            };
            #[cfg(not(test))]
            let injected: Option<Result<zx::Vmo, zx::Status>> = None;
            injected.unwrap_or_else(|| {
                self.core.vmo().create_child(
                    zx::VmoChildOptions::SLICE,
                    region.base + internal_guard_size,
                    raw_vmo_size,
                )
            })
        };
        let result_parent_vmo = match create_child_res {
            Ok(vmo) => vmo,
            Err(status) => {
                log::error!("Failed vmo.create_child(SLICE, ...): {status}");
                self.rollback_post_commit_allocation(region, added_protected_range);
                return Err(status);
            }
        };

        // `Sysmem*-child` VMOs are slices backed by `contiguous_vmo` and take no extra RAM.
        let set_name_res = {
            #[cfg(test)]
            let injected = match self.core.fail_next_allocate {
                Some(AllocateFailPoint::SetName(status)) => {
                    self.core.fail_next_allocate = None;
                    Some(Err(status))
                }
                _ => None,
            };
            #[cfg(not(test))]
            let injected: Option<Result<(), zx::Status>> = None;
            injected.unwrap_or_else(|| result_parent_vmo.set_name(&self.core.child_name))
        };
        if let Err(status) = set_name_res {
            log::error!("Failed vmo.set_name(...): {status}");
            // Close the child slice before rollback re-patterns/re-loans `region` so no live handle
            // aliases pages that `on_region_unused` writes to or decommits.
            drop(result_parent_vmo);
            self.rollback_post_commit_allocation(region, added_protected_range);
            return Err(status);
        }

        self.core.trace_pool_size(false);

        let koid = result_parent_vmo.koid().expect("result_parent_vmo.koid() failed");
        let child_node = self.core.node.create_child(format!("vmo-{}", koid.raw_koid()));
        let size_property = child_node.create_uint("raw_vmo_size", raw_vmo_size);
        let koid_property = child_node.create_uint("koid", koid.raw_koid());

        self.core.allocated_bytes += region.size;
        // Caller retains `result_parent_vmo` open until passing it by value to `delete()`,
        // preventing raw handle reuse (ABA) while this entry is in `regions`.
        self.regions.insert(
            result_parent_vmo.raw_handle(),
            RegionData {
                name: name.unwrap_or("Unknown").to_string(),
                koid,
                _node: child_node,
                _size_property: size_property,
                _koid_property: koid_property,
                region,
            },
        );

        self.core.update_loanable_metrics(self.protected_ranges.as_ref());
        log::debug!(
            "allocate() - loaned ratio: {} loaning efficiency: {}",
            self.core.get_loanable_ratio(self.protected_ranges.as_ref()),
            self.core.get_loanable_efficiency(self.protected_ranges.as_ref())
        );

        Ok(result_parent_vmo)
    }

    fn delete(&mut self, parent_vmo: zx::Vmo) {
        fuchsia_trace::duration!(c"gfx", c"ContiguousPooledMemoryAllocator::Delete");
        // Remove the raw handle entry *before* `drop(parent_vmo)` below so no reused handle can
        // collide with a stale entry.
        let region_data = self
            .regions
            .remove(&parent_vmo.raw_handle())
            .expect("delete called with unknown parent_vmo");

        self.core.check_guard_region_data_for_entry(region_data.region, &region_data.name);
        self.core.stash_deleted_region(&region_data);

        // After `clear_ready()` (clean SecureMem disconnect) or `on_server_shutdown()`,
        // `protected_ranges` has already been taken and HW protection may still be (or may
        // have been) torn down outside our control, so skip `ProtectedRanges` bookkeeping and
        // don't touch the freed region's pages via REE (no re-patterning or loaning). The
        // freed region stays committed and unpatterned until a later `set_ready()` ->
        // `setup_unused_pages()` walks all available regions, if that ever happens.
        if self.core.is_ready {
            debug_assert_eq!(
                self.protected_ranges.is_some(),
                !self.core.is_always_cpu_accessible && self.core.is_ever_cpu_accessible
            );
            if let Some(pr) = self.protected_ranges.as_mut() {
                let old_range =
                    Range::begin_length(region_data.region.base, region_data.region.size);
                {
                    let mut control = RangesControl { core: &mut self.core };
                    pr.delete_range(&mut control, old_range);
                }
                self.ensure_stepping_toward_optimal_protected_ranges();
            } else if self.core.is_ever_cpu_accessible {
                self.core.on_region_unused(None, region_data.region);
            }
        }

        self.core.allocated_bytes -= region_data.region.size;
        self.core.region_bookkeeper.return_region(region_data.region);
        drop(parent_vmo);

        self.core.trace_pool_size(false);
        self.core.update_loanable_metrics(self.protected_ranges.as_ref());
        log::debug!(
            "delete() - loaned ratio: {} loaning efficiency: {}",
            self.core.get_loanable_ratio(self.protected_ranges.as_ref()),
            self.core.get_loanable_efficiency(self.protected_ranges.as_ref())
        );

        if self.is_empty()
            && let Some(owner_rc) = self.core.owner.upgrade()
        {
            owner_rc.borrow_mut().check_for_unbind();
        }
    }

    fn get_physical_memory_info(&self) -> Result<(u64, u64), zx::Status> {
        Ok((self.core.phys_start, self.core.size))
    }

    fn heap_properties(&self) -> &fhw_sysmem::HeapProperties {
        &self.core.heap_properties
    }

    fn set_ready(&mut self) {
        assert!(!self.core.is_ready);
        if !self.core.is_always_cpu_accessible {
            self.has_protected_ranges_control = true;
            if self.core.is_ever_cpu_accessible {
                let disable_dynamic =
                    self.core.owner_rc().borrow().protected_ranges_disable_dynamic();
                let pr = {
                    let control = RangesControl { core: &mut self.core };
                    ProtectedRanges::new(&control, disable_dynamic)
                };
                self.protected_ranges = Some(pr);
                self.setup_unused_pages();
            }
        }
        self.core.is_ready = true;
        self.core.is_ready_property.set(true);
    }

    unsafe fn clear_ready(&mut self) {
        assert!(self.core.is_ready);
        self.step_toward_optimal_min_time = None;
        self.step_timer_task.take();
        if !self.core.is_always_cpu_accessible {
            self.has_protected_ranges_control = false;
            if let Some(mut pr) = self.protected_ranges.take() {
                // Clean SecureMem disconnect: HW ranges have been cleared by the driver.
                let pmts = pr.discard_all_ranges();
                for pmt in pmts {
                    // SAFETY: Per the `MemoryAllocator::clear_ready` `# Safety` contract, callers
                    // only invoke `clear_ready` on a clean SecureMem disconnect after all HW
                    // protection ranges have already been torn down. Errors are ignored here
                    // (unlike `del_protected_range`/`mod_protected_range`) because this is
                    // best-effort teardown across all discarded PMTs during disconnect.
                    let _ = unsafe { pmt.unpin() };
                }
            }
            self.core.is_setup_unused_pages_called = false;
        }
        self.core.is_ready = false;
        self.core.is_ready_property.set(false);
    }

    fn on_server_shutdown(&mut self) {
        self.step_toward_optimal_min_time = None;
        self.step_timer_task.take();
        if !self.core.is_always_cpu_accessible {
            self.has_protected_ranges_control = false;
            if let Some(mut pr) = self.protected_ranges.take() {
                // Unlike `clear_ready`, hardware protection ranges may still be active during
                // forced in-process shutdown. Discard `ProtectedRanges` tracking and drop the
                // `zx::Pmt` handles *without* calling `unsafe { pmt.unpin() }` so Zircon safely
                // quarantines any pinned physical pages while satisfying `ProtectedRanges::drop`'s
                // empty-ranges invariant.
                let _quarantined_pmts = pr.discard_all_ranges();
            }
            self.core.is_setup_unused_pages_called = false;
        }
        self.core.is_ready = false;
        self.core.is_ready_property.set(false);
    }

    fn is_ready(&self) -> bool {
        self.core.is_ready
    }

    fn add_destroy_callback(&mut self, key: u64, callback: Box<dyn FnOnce()>) {
        self.destroy_callbacks.add(key, callback);
    }

    fn remove_destroy_callback(&mut self, key: u64) {
        self.destroy_callbacks.remove(key);
    }

    fn is_empty(&self) -> bool {
        // If the contiguous VMO has been marked as secure there's no way to unmark it as secure,
        // so unbinding would never be safe.
        self.regions.is_empty() && (self.core.can_be_torn_down || !self.core.is_ready)
    }

    fn id(&self) -> u64 {
        self.core.id
    }

    fn is_already_cleared_on_allocate(&self) -> bool {
        // Accurate for CPU-accessible, non-VDEC part-time protected, and VDEC full-time protected:
        // we zero via Zircon reclaimed pages, zeroing checked pattern pages, or TEE zeroing.
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::SysmemMetrics;
    use crate::protected_ranges::ProtectedRangesCoreControl;
    use crate::snapshot_annotation::SnapshotAnnotationRegister;
    use fuchsia_inspect::reader;
    use std::collections::BTreeSet;

    const VMO_SIZE: u64 = 4096;
    const VMO_COUNT: u64 = 1024;
    const BIG_VMO_SIZE: u64 = VMO_SIZE * VMO_COUNT / 2;
    const VMO_NAME: &CStr = c"test-pool";
    const BUFFER_COLLECTION_ID: u64 = 12;
    const BUFFER_INDEX: u32 = 24;

    struct FakeProtectedRangesCoreControl {
        is_dynamic: bool,
        granularity: u64,
        max_range_count: u64,
        active_ranges: BTreeSet<Range>,
        add_count: usize,
        del_count: usize,
        mod_count: usize,
        disconnected: bool,
    }

    impl FakeProtectedRangesCoreControl {
        fn with_config(granularity: u64, max_range_count: u64) -> Self {
            Self {
                is_dynamic: true,
                granularity,
                max_range_count,
                active_ranges: BTreeSet::new(),
                add_count: 0,
                del_count: 0,
                mod_count: 0,
                disconnected: false,
            }
        }
    }

    impl ProtectedRangesCoreControl for FakeProtectedRangesCoreControl {
        fn is_dynamic(&self) -> bool {
            assert!(!self.disconnected);
            self.is_dynamic
        }

        fn max_range_count(&self) -> u64 {
            assert!(!self.disconnected);
            self.max_range_count
        }

        fn range_granularity(&self) -> u64 {
            assert!(!self.disconnected);
            self.granularity
        }

        fn has_mod_protected_range(&self) -> bool {
            assert!(!self.disconnected);
            true
        }

        fn add_protected_range(&mut self, range: Range) {
            assert!(!self.disconnected);
            assert!(self.active_ranges.insert(range));
            self.add_count += 1;
        }

        fn del_protected_range(&mut self, range: Range) {
            assert!(!self.disconnected);
            assert!(self.active_ranges.remove(&range));
            self.del_count += 1;
        }

        fn mod_protected_range(&mut self, old_range: Range, new_range: Range) {
            assert!(!self.disconnected);
            assert!(self.active_ranges.remove(&old_range));
            assert!(self.active_ranges.insert(new_range));
            self.mod_count += 1;
        }

        fn zero_protected_sub_range(&mut self, _is_covering_range_explicit: bool, _range: Range) {
            assert!(!self.disconnected);
        }
    }

    struct FakeOwner {
        inspector: inspect::Inspector,
        bti: fake_bti::FakeBti,
        snapshot_annotation_register: Option<SnapshotAnnotationRegister>,
        metrics: SysmemMetrics,
        protected_ranges_control: FakeProtectedRangesCoreControl,
    }

    impl FakeOwner {
        fn new() -> Self {
            Self::with_protected_config(64 * 1024, 8)
        }

        fn with_protected_config(granularity: u64, max_range_count: u64) -> Self {
            Self {
                inspector: inspect::Inspector::default(),
                bti: fake_bti::FakeBti::create().unwrap(),
                snapshot_annotation_register: None,
                metrics: SysmemMetrics::new(),
                protected_ranges_control: FakeProtectedRangesCoreControl::with_config(
                    granularity,
                    max_range_count,
                ),
            }
        }
    }

    impl MemoryAllocatorOwner for FakeOwner {
        fn heap_node(&self) -> &inspect::Node {
            self.inspector.root()
        }
        fn bti(&self) -> Option<&zx::Bti> {
            Some(&self.bti)
        }
        fn create_physical_vmo(&self, _base: u64, size: u64) -> Result<zx::Vmo, zx::Status> {
            zx::Vmo::create(size)
        }
        fn snapshot_annotation_register(&mut self) -> Option<&mut SnapshotAnnotationRegister> {
            self.snapshot_annotation_register.as_mut()
        }
        fn metrics(&mut self) -> &mut SysmemMetrics {
            &mut self.metrics
        }
        fn protected_ranges_core_control(
            &mut self,
            _heap: &fsysmem2::Heap,
        ) -> &mut dyn ProtectedRangesCoreControl {
            &mut self.protected_ranges_control
        }
    }

    fn make_settings(raw_vmo_size: u64) -> fsysmem2::SingleBufferSettings {
        fsysmem2::SingleBufferSettings {
            buffer_settings: Some(fsysmem2::BufferMemorySettings {
                raw_vmo_size: Some(raw_vmo_size),
                size_bytes: Some(raw_vmo_size),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn make_allocator(
        owner: &Rc<RefCell<FakeOwner>>,
        enable_async_tasks: bool,
    ) -> Rc<RefCell<ContiguousPooledMemoryAllocator>> {
        let root = owner.borrow().inspector.root().clone_weak();
        let owner_weak =
            Rc::downgrade(&(Rc::clone(owner) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
        ContiguousPooledMemoryAllocator::new(
            owner_weak,
            &root,
            ContiguousPooledConfig {
                heap_name: VMO_NAME,
                heap: Some(sysmem_version::make_heap("HEAP_TYPE.TEST_HEAP", 0)),
                size: VMO_SIZE * VMO_COUNT,
                is_always_cpu_accessible: true,
                is_ever_cpu_accessible: true,
                is_ever_zircon_accessible: true,
                is_ready: false,
                can_be_torn_down: true,
                enable_async_tasks,
            },
        )
    }

    fn prepare_allocator(alloc: &Rc<RefCell<ContiguousPooledMemoryAllocator>>) {
        let mut a = alloc.borrow_mut();
        a.init(20).unwrap();
        a.set_ready();
    }

    async fn read_uint_prop_async(inspector: &inspect::Inspector, prop_name: &str) -> u64 {
        let hierarchy = reader::read(inspector).await.unwrap();
        let child = hierarchy.get_child("test-pool").expect("test-pool child missing");
        child
            .get_property(prop_name)
            .unwrap_or_else(|| panic!("property {prop_name} missing"))
            .uint()
            .unwrap_or_else(|| panic!("property {prop_name} is not uint"))
    }

    fn read_uint_prop(inspector: &inspect::Inspector, prop_name: &str) -> u64 {
        let mut exec = fasync::LocalExecutor::default();
        exec.run_singlethreaded(read_uint_prop_async(inspector, prop_name))
    }

    /// Advances a fake-time `TestExecutor` by `duration`, waking each scheduled timer in order.
    fn run_for(exec: &mut fasync::TestExecutor, duration: zx::MonotonicDuration) {
        let target = exec.now() + duration;
        let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        while let Some(next) = fasync::TestExecutor::next_timer() {
            if next > target {
                break;
            }
            exec.set_fake_time(next);
            exec.wake_expired_timers();
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        }
        if exec.now() < target {
            exec.set_fake_time(target);
            exec.wake_expired_timers();
            let _ = exec.run_until_stalled(&mut futures::future::pending::<()>());
        }
    }

    #[fuchsia::test]
    fn vmo_names_are_set() {
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        prepare_allocator(&alloc);

        assert_eq!(alloc.borrow().pool_vmo_for_test().get_name().unwrap().as_bstr(), "test-pool");

        let settings = make_settings(VMO_SIZE);
        let vmo = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
            .unwrap();
        assert_eq!(vmo.get_name().unwrap().as_bstr(), "test-pool-child");
        alloc.borrow_mut().delete(vmo);
    }

    #[fuchsia::test]
    fn full_and_fragmentation_inspect_reporting() {
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        prepare_allocator(&alloc);

        assert!(read_uint_prop(&owner.borrow().inspector, "free_at_high_water_mark") > 0);

        let settings = make_settings(VMO_SIZE);
        let mut vmos = Vec::with_capacity(VMO_COUNT as usize);
        for _ in 0..VMO_COUNT {
            let vmo = alloc
                .borrow_mut()
                .allocate(VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
                .unwrap();
            vmos.push(Some(vmo));
        }

        assert_eq!(
            read_uint_prop(&owner.borrow().inspector, "last_allocation_failed_timestamp_ns"),
            0
        );
        let before_time = zx::MonotonicInstant::get().into_nanos() as u64;
        assert!(
            alloc
                .borrow_mut()
                .allocate(VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
                .is_err()
        );
        let after_time = zx::MonotonicInstant::get().into_nanos() as u64;
        let failed_ts =
            read_uint_prop(&owner.borrow().inspector, "last_allocation_failed_timestamp_ns");
        assert!(failed_ts >= before_time && failed_ts <= after_time);

        alloc.borrow_mut().delete(vmos[0].take().unwrap());
        vmos[0] = Some(
            alloc
                .borrow_mut()
                .allocate(VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
                .unwrap(),
        );

        // Destroy half of all VMOs (alternating indices -> fragmented).
        for i in (0..VMO_COUNT as usize).step_by(2) {
            alloc.borrow_mut().delete(vmos[i].take().unwrap());
        }

        // There shouldn't be enough contiguous address space for even 1 extra page. Note that this
        // relies on sequential `allocate()` calls to a fresh allocator being laid out sequentially
        // (not a fundamental allocator contract-if the layout strategy changes, this check might
        // start failing without indicating a real bug).
        let bigger_size = VMO_SIZE + u64::from(zx::system_get_page_size());
        let bigger_settings = make_settings(bigger_size);
        assert!(
            alloc
                .borrow_mut()
                .allocate(
                    bigger_size,
                    None,
                    &bigger_settings,
                    Some(""),
                    BUFFER_COLLECTION_ID,
                    BUFFER_INDEX,
                )
                .is_err()
        );

        // Fails due to insufficient total pool space, with or without fragmentation.
        let total_size = VMO_SIZE * VMO_COUNT;
        let total_settings = make_settings(total_size);
        assert!(
            alloc
                .borrow_mut()
                .allocate(
                    total_size,
                    None,
                    &total_settings,
                    Some(""),
                    BUFFER_COLLECTION_ID,
                    BUFFER_INDEX,
                )
                .is_err()
        );

        assert_eq!(read_uint_prop(&owner.borrow().inspector, "allocations_failed"), 3);
        assert_eq!(
            read_uint_prop(&owner.borrow().inspector, "allocations_failed_fragmentation"),
            1
        );
        assert_eq!(read_uint_prop(&owner.borrow().inspector, "max_free_at_high_water"), 0);
        assert_eq!(read_uint_prop(&owner.borrow().inspector, "free_at_high_water_mark"), 0);

        for slot in &mut vmos {
            if let Some(vmo) = slot.take() {
                alloc.borrow_mut().delete(vmo);
            }
        }
    }

    #[fuchsia::test]
    fn get_physical_memory_info() {
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        prepare_allocator(&alloc);

        let (base, size) = alloc.borrow().get_physical_memory_info().unwrap();
        assert_eq!(base, fake_bti::FakeBti::phys_addr() as u64);
        assert_eq!(size, VMO_SIZE * VMO_COUNT);
    }

    #[fuchsia::test]
    fn init_physical() {
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        {
            let mut a = alloc.borrow_mut();
            a.init_physical(fake_bti::FakeBti::phys_addr() as u64).unwrap();
            a.set_ready();
        }

        let (base, size) = alloc.borrow().get_physical_memory_info().unwrap();
        assert_eq!(base, fake_bti::FakeBti::phys_addr() as u64);
        assert_eq!(size, VMO_SIZE * VMO_COUNT);

        let settings = make_settings(VMO_SIZE);
        let vmo = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
            .unwrap();
        alloc.borrow_mut().delete(vmo);
    }

    #[fuchsia::test]
    fn set_ready() {
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        alloc.borrow_mut().init(0).unwrap();
        assert!(!alloc.borrow().is_ready());

        let settings = make_settings(VMO_SIZE);
        assert_eq!(
            alloc.borrow_mut().allocate(
                VMO_SIZE,
                None,
                &settings,
                Some(""),
                BUFFER_COLLECTION_ID,
                BUFFER_INDEX
            ),
            Err(zx::Status::BAD_STATE)
        );
        alloc.borrow_mut().set_ready();
        assert!(alloc.borrow().is_ready());
        let vmo = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
            .unwrap();
        alloc.borrow_mut().delete(vmo);
    }

    #[fuchsia::test]
    fn guard_pages() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        let guard_region_size = u64::from(zx::system_get_page_size());

        {
            let mut a = alloc.borrow_mut();
            a.init(0).unwrap();
            a.init_guard_region(GuardRegionConfig {
                guard_region_size,
                unused_pages_guarded: false,
                unused_guard_pattern_period_bytes: None,
                unused_page_check_cycle_period: zx::MonotonicDuration::from_seconds(600),
                internal_guard_regions: true,
                crash_on_guard_failure: false,
                enable_timers: true,
            });
            a.set_ready();
            a.setup_unused_pages();
        }

        let settings = make_settings(VMO_SIZE);
        let vmo = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
            .unwrap();
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);

        // Guard check runs every 5s; run 6s to ensure one pass completes.
        run_for(&mut exec, zx::MonotonicDuration::from_seconds(6));
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);

        let vmo_offset = alloc.borrow().vmo_region_offset_for_test(&vmo);
        alloc.borrow().pool_vmo_for_test().write(&[1u8], vmo_offset - 1).unwrap();
        alloc
            .borrow()
            .pool_vmo_for_test()
            .write(&[1u8], vmo_offset + VMO_SIZE + guard_region_size - 1)
            .unwrap();

        run_for(&mut exec, zx::MonotonicDuration::from_seconds(6));
        // One each for pre-guard and post-guard.
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 2);

        alloc.borrow_mut().delete(vmo);
        // Two more on delete.
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 4);
    }

    #[fuchsia::test]
    fn external_guard_pages() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        let guard_region_size = u64::from(zx::system_get_page_size());

        {
            let mut a = alloc.borrow_mut();
            a.init(0).unwrap();
            a.init_guard_region(GuardRegionConfig {
                guard_region_size,
                unused_pages_guarded: true,
                unused_guard_pattern_period_bytes: None,
                unused_page_check_cycle_period: zx::MonotonicDuration::from_seconds(2),
                internal_guard_regions: false,
                crash_on_guard_failure: false,
                enable_timers: true,
            });
            a.set_ready();
            a.setup_unused_pages();
        }

        let settings = make_settings(VMO_SIZE);
        let vmo = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
            .unwrap();
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);

        run_for(&mut exec, zx::MonotonicDuration::from_seconds(6));
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);

        // Corrupt both external guards.
        alloc.borrow().pool_vmo_for_test().write(&[1u8], 1).unwrap();
        alloc.borrow().pool_vmo_for_test().write(&[1u8], VMO_SIZE * VMO_COUNT - 1).unwrap();

        // Write into what would be the internal guard regions; should NOT be caught.
        let vmo_offset = alloc.borrow().vmo_region_offset_for_test(&vmo);
        alloc.borrow().pool_vmo_for_test().write(&[1u8], vmo_offset - 1).unwrap();
        alloc
            .borrow()
            .pool_vmo_for_test()
            .write(&[1u8], vmo_offset + VMO_SIZE + guard_region_size - 1)
            .unwrap();

        run_for(&mut exec, zx::MonotonicDuration::from_seconds(6));
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 2);

        alloc.borrow_mut().delete(vmo);
        // Delete does not re-check external guards.
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 2);
    }

    #[fuchsia::test]
    fn unused_guard_pages() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        let page_size = u64::from(zx::system_get_page_size());
        let unused_cycle = zx::MonotonicDuration::from_seconds(2);
        let loop_duration = zx::MonotonicDuration::from_seconds(3);

        assert_eq!(BIG_VMO_SIZE % (UNUSED_GUARD_PATTERN_PERIOD_PAGES * page_size), 0);

        {
            let mut a = alloc.borrow_mut();
            a.init(0).unwrap();
            a.init_guard_region(GuardRegionConfig {
                guard_region_size: 0,
                unused_pages_guarded: true,
                unused_guard_pattern_period_bytes: None,
                unused_page_check_cycle_period: unused_cycle,
                internal_guard_regions: false,
                crash_on_guard_failure: false,
                enable_timers: true,
            });
            a.set_ready();
            a.setup_unused_pages();
        }

        let settings = make_settings(BIG_VMO_SIZE);
        let vmo = alloc
            .borrow_mut()
            .allocate(BIG_VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
            .unwrap();
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);

        let vmo_offset = alloc.borrow().vmo_region_offset_for_test(&vmo);
        assert_eq!(vmo_offset % (UNUSED_GUARD_PATTERN_PERIOD_PAGES * page_size), 0);

        run_for(&mut exec, loop_duration);
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);

        // One write inside allocated VMO (valid), one write in unused patterned page (corrupt).
        let data = [12u8];
        alloc.borrow().pool_vmo_for_test().write(&data, vmo_offset).unwrap();
        let just_outside = if vmo_offset != 0 {
            vmo_offset - UNUSED_GUARD_PATTERN_PERIOD_PAGES * page_size
        } else {
            vmo_offset + BIG_VMO_SIZE
        };
        assert_eq!(just_outside % (UNUSED_GUARD_PATTERN_PERIOD_PAGES * page_size), 0);
        assert!(just_outside < VMO_SIZE * VMO_COUNT);
        alloc.borrow().pool_vmo_for_test().write(&data, just_outside).unwrap();

        run_for(&mut exec, loop_duration);
        // Pattern is repaired once noticed, so count is exactly 1.
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 1);

        alloc.borrow_mut().delete(vmo);

        // Write-after-free on first byte of first page of former VMO.
        alloc.borrow().pool_vmo_for_test().write(&data, vmo_offset).unwrap();
        run_for(&mut exec, loop_duration);
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 2);

        // Write to first byte of 32 pages of former VMO's location.
        for page_idx in 0..32u64 {
            alloc
                .borrow()
                .pool_vmo_for_test()
                .write(&data, vmo_offset + page_idx * page_size)
                .unwrap();
        }
        run_for(&mut exec, loop_duration);
        // Detecting the multi-page corruption is not required to happen in a single pass (it may
        // span > 1 pass), and may only detect the patterned page at `vmo_offset` due to
        // `UNUSED_GUARD_PATTERN_PERIOD_PAGES` and `UNUSED_TO_PATTERN_PAGES`. Either way we expect
        // at least one more failure beyond the previous count of 2 (`>= 3`).
        assert!(alloc.borrow().failed_guard_region_checks() >= 3);

        // Write over all bytes of first 32 pages of former VMO's location.
        let count_before = alloc.borrow().failed_guard_region_checks();
        let fill = vec![12u8; (32 * page_size) as usize];
        alloc.borrow().pool_vmo_for_test().write(&fill, vmo_offset).unwrap();
        run_for(&mut exec, loop_duration);
        assert!(alloc.borrow().failed_guard_region_checks() > count_before);
    }

    #[fuchsia::test]
    fn free_region_reporting() {
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        prepare_allocator(&alloc);

        let settings = make_settings(VMO_SIZE);
        let mut vmos = Vec::with_capacity(VMO_COUNT as usize);
        for _ in 0..VMO_COUNT {
            let vmo = alloc
                .borrow_mut()
                .allocate(VMO_SIZE, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
                .unwrap();
            vmos.push(Some(vmo));
        }

        // Pattern: blank filled blank blank filled ...
        for i in (0..(VMO_COUNT as usize - 5)).step_by(5) {
            alloc.borrow_mut().delete(vmos[i].take().unwrap());
            alloc.borrow_mut().delete(vmos[i + 2].take().unwrap());
            alloc.borrow_mut().delete(vmos[i + 3].take().unwrap());
        }

        // Top 10 largest regions each have 2 adjacent free VMOs.
        assert_eq!(
            read_uint_prop(&owner.borrow().inspector, "large_contiguous_region_sum"),
            10 * 2 * VMO_SIZE
        );

        for slot in &mut vmos {
            if let Some(vmo) = slot.take() {
                alloc.borrow_mut().delete(vmo);
            }
        }
    }

    #[fuchsia::test]
    fn min_physical_alignment() {
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        prepare_allocator(&alloc);

        // Use the max alignment currently supported by sysmem to minimize the chance of the test
        // passing when it should fail, and allocate a standoff VMO of increasing page counts to
        // try to perturb the alignment of `main_vmo`.
        const MIN_ALIGNMENT: u64 = 1024 * 1024;
        let page_size = u64::from(zx::system_get_page_size());

        for i in 0..10u64 {
            let standoff_vmo = if i != 0 {
                let sz = i * page_size;
                let settings = make_settings(sz);
                Some(
                    alloc
                        .borrow_mut()
                        .allocate(sz, None, &settings, Some(""), BUFFER_COLLECTION_ID, BUFFER_INDEX)
                        .unwrap(),
                )
            } else {
                None
            };

            let settings = make_settings(VMO_SIZE);
            let main_vmo = alloc
                .borrow_mut()
                .allocate(
                    VMO_SIZE,
                    Some(MIN_ALIGNMENT),
                    &settings,
                    Some(""),
                    BUFFER_COLLECTION_ID,
                    BUFFER_INDEX,
                )
                .unwrap();
            // `FakeOwner::bti()` is a fake BTI, so check the pool-relative region offset instead
            // of a real physical address.
            let region_offset = alloc.borrow().vmo_region_offset_for_test(&main_vmo);
            assert_eq!(region_offset % MIN_ALIGNMENT, 0);

            alloc.borrow_mut().delete(main_vmo);
            if let Some(vmo) = standoff_vmo {
                alloc.borrow_mut().delete(vmo);
            }
        }
    }

    #[fuchsia::test]
    fn clear_ready_then_set_ready_resumes_optimal_stepping() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000));

        let granularity = 64 * 1024u64;
        // `max_range_count = 3` (`max_logical_range_count = 2` with `has_mod_protected_range`).
        let owner = Rc::new(RefCell::new(FakeOwner::with_protected_config(granularity, 3)));
        let root = owner.borrow().inspector.root().clone_weak();
        let owner_weak =
            Rc::downgrade(&(Rc::clone(&owner) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
        let alloc = ContiguousPooledMemoryAllocator::new(
            owner_weak,
            &root,
            ContiguousPooledConfig {
                heap_name: c"protected-step-test",
                heap: Some(sysmem_version::make_heap("HEAP_TYPE.PROTECTED_TEST", 0)),
                size: granularity * 8,
                is_always_cpu_accessible: false,
                is_ever_cpu_accessible: true,
                is_ever_zircon_accessible: true,
                is_ready: false,
                can_be_torn_down: true,
                enable_async_tasks: true,
            },
        );
        alloc.borrow_mut().init(granularity.trailing_zeros()).unwrap();
        alloc.borrow_mut().set_ready();

        let settings = make_settings(granularity);
        // Allocate two adjacent blocks and free the first so the optimal-stepping timer is armed
        // while still pending.
        let v1 =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("v1"), 1, 0).unwrap();
        let v2 =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("v2"), 1, 1).unwrap();
        alloc.borrow_mut().delete(v1);
        assert!(alloc.borrow().step_timer_task.is_some());

        // Tear down cleanly before the step timer fires, then re-ready the pool.
        alloc.borrow_mut().delete(v2);
        // SAFETY: Test-only simulated clean SecureMem disconnect with fake HW control.
        unsafe {
            alloc.borrow_mut().clear_ready();
        }
        assert!(alloc.borrow().step_timer_task.is_none());
        assert!(!alloc.borrow().core.is_setup_unused_pages_called);

        // Second `set_ready()` must not panic on `is_setup_unused_pages_called`, and stepping must
        // resume rather than staying stuck because of a stale timer flag. With `max_range_count`
        // equal to 3 (`max_logical_range_count == 2`):
        //   1. Create two active ranges `[0, 64K)` and `[128K, 192K)` separated by a 1-block gap.
        //   2. Extend the second range across `[192K, 448K)` and free `[192K, 384K)` to leave a
        //      larger 3-block interior gap.
        //   3. `delete_range` cannot merge across the unprotected `[64K, 128K)` gap (`use_range`
        //      is disallowed during delete), so merging `[0, 192K)` and splitting `[384K, 448K)`
        //      is deferred to `step_toward_optimal_ranges()` on the timer task.
        alloc.borrow_mut().set_ready();
        let b0 =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("b0"), 2, 0).unwrap();
        let b1 =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("b1"), 2, 1).unwrap();
        let b2 =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("b2"), 2, 2).unwrap();
        alloc.borrow_mut().delete(b1);
        let b3 =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("b3"), 2, 3).unwrap();
        let b4 =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("b4"), 2, 4).unwrap();
        let b5 =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("b5"), 2, 5).unwrap();
        let b6 =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("b6"), 2, 6).unwrap();
        alloc.borrow_mut().delete(b3);
        alloc.borrow_mut().delete(b4);
        alloc.borrow_mut().delete(b5);
        assert!(alloc.borrow().step_timer_task.is_some());

        let ops_before = owner.borrow().protected_ranges_control.add_count
            + owner.borrow().protected_ranges_control.del_count
            + owner.borrow().protected_ranges_control.mod_count;
        run_for(&mut exec, STEP_TOWARD_OPTIMAL_PROTECTED_RANGES_PERIOD * 10);
        let ops_after = owner.borrow().protected_ranges_control.add_count
            + owner.borrow().protected_ranges_control.del_count
            + owner.borrow().protected_ranges_control.mod_count;
        assert!(
            ops_after > ops_before,
            "optimal-range stepping should run after clear_ready -> set_ready"
        );
        assert!(alloc.borrow().step_timer_task.is_none());

        alloc.borrow_mut().delete(b0);
        alloc.borrow_mut().delete(b2);
        alloc.borrow_mut().delete(b6);
        run_for(&mut exec, STEP_TOWARD_OPTIMAL_PROTECTED_RANGES_PERIOD * 10);
        // SAFETY: Test-only clean teardown with fake HW control.
        unsafe {
            alloc.borrow_mut().clear_ready();
        }
    }

    #[fuchsia::test]
    fn on_server_shutdown_quarantines_active_protected_range_without_panic() {
        let exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000));

        let granularity = 64 * 1024u64;
        let owner = Rc::new(RefCell::new(FakeOwner::with_protected_config(granularity, 3)));
        let root = owner.borrow().inspector.root().clone_weak();
        let owner_weak =
            Rc::downgrade(&(Rc::clone(&owner) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
        let alloc = ContiguousPooledMemoryAllocator::new(
            owner_weak,
            &root,
            ContiguousPooledConfig {
                heap_name: c"protected-shutdown-test",
                heap: Some(sysmem_version::make_heap("HEAP_TYPE.PROTECTED_TEST", 1)),
                size: granularity * 4,
                is_always_cpu_accessible: false,
                is_ever_cpu_accessible: true,
                is_ever_zircon_accessible: true,
                is_ready: false,
                can_be_torn_down: false,
                enable_async_tasks: true,
            },
        );
        alloc.borrow_mut().init(granularity.trailing_zeros()).unwrap();
        alloc.borrow_mut().set_ready();

        let settings = make_settings(granularity);
        let live_vmo =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("live"), 3, 0).unwrap();
        assert_eq!(owner.borrow().protected_ranges_control.add_count, 1);

        // Simulate forced server shutdown while a protected allocation and active HW range still
        // exist: `on_server_shutdown()` must safely drop/quarantine the PMT *without* calling
        // `zx_pmt_unpin` (in `FakeBti`, `pmo_count` only decrements on `zx_pmt_unpin`), and must
        // not panic in `ProtectedRanges::drop` or `ContiguousPooledMemoryAllocator::drop`.
        let pmo_count_before = owner.borrow().bti.info().unwrap().pmo_count;
        assert!(pmo_count_before > 0);
        alloc.borrow_mut().on_server_shutdown();
        assert!(!alloc.borrow().is_ready());
        assert_eq!(owner.borrow().protected_ranges_control.del_count, 0);
        assert_eq!(
            owner.borrow().bti.info().unwrap().pmo_count,
            pmo_count_before,
            "on_server_shutdown must quarantine active protected-range PMTs instead of unpinning"
        );
        drop(alloc);
        drop(live_vmo);
    }

    #[fuchsia::test]
    fn clear_ready_with_active_protected_range_unpins_pmt() {
        let exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_nanos(1_000_000));

        let granularity = 64 * 1024u64;
        let owner = Rc::new(RefCell::new(FakeOwner::with_protected_config(granularity, 3)));
        let root = owner.borrow().inspector.root().clone_weak();
        let owner_weak =
            Rc::downgrade(&(Rc::clone(&owner) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
        let alloc = ContiguousPooledMemoryAllocator::new(
            owner_weak,
            &root,
            ContiguousPooledConfig {
                heap_name: c"protected-clear-ready-test",
                heap: Some(sysmem_version::make_heap("HEAP_TYPE.PROTECTED_TEST", 2)),
                size: granularity * 4,
                is_always_cpu_accessible: false,
                is_ever_cpu_accessible: true,
                is_ever_zircon_accessible: true,
                is_ready: false,
                can_be_torn_down: true,
                enable_async_tasks: true,
            },
        );
        alloc.borrow_mut().init(granularity.trailing_zeros()).unwrap();
        alloc.borrow_mut().set_ready();

        let pmo_count_baseline = owner.borrow().bti.info().unwrap().pmo_count;
        let settings = make_settings(granularity);
        let live_vmo =
            alloc.borrow_mut().allocate(granularity, None, &settings, Some("live"), 4, 0).unwrap();
        assert_eq!(owner.borrow().protected_ranges_control.add_count, 1);
        let pmo_count_pinned = owner.borrow().bti.info().unwrap().pmo_count;
        assert!(
            pmo_count_pinned > pmo_count_baseline,
            "active protected range must pin a PMT in FakeBti"
        );

        // SAFETY: Test-only simulated clean SecureMem disconnect with fake HW control.
        unsafe {
            alloc.borrow_mut().clear_ready();
        }
        assert!(!alloc.borrow().is_ready());
        assert_eq!(
            owner.borrow().bti.info().unwrap().pmo_count,
            pmo_count_baseline,
            "clear_ready must unpin active protected-range PMTs in FakeBti"
        );

        alloc.borrow_mut().delete(live_vmo);
        drop(alloc);
    }

    /// Replaces `alloc`'s pool VMO handle with one lacking `rights_to_strip` and returns a
    /// full-rights handle for restoring the pool VMO afterward.
    fn strip_contiguous_vmo_rights(
        alloc: &Rc<RefCell<ContiguousPooledMemoryAllocator>>,
        rights_to_strip: zx::Rights,
    ) -> zx::Vmo {
        let mut a = alloc.borrow_mut();
        let vmo = a.core.contiguous_vmo.take().unwrap();
        let backup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let info = vmo.basic_info().unwrap();
        let restricted = vmo.replace_handle(info.rights - rights_to_strip).unwrap();
        a.core.contiguous_vmo = Some(restricted);
        backup
    }

    /// Replaces `alloc`'s pool VMO handle with one lacking `ZX_RIGHT_DUPLICATE` (so `allocate()`
    /// fails at `create_child` after committing the region) and returns a full-rights handle for
    /// restoring the pool VMO afterward.
    fn make_contiguous_vmo_non_duplicable(
        alloc: &Rc<RefCell<ContiguousPooledMemoryAllocator>>,
    ) -> zx::Vmo {
        strip_contiguous_vmo_rights(alloc, zx::Rights::DUPLICATE)
    }

    /// Creates a ready part-time protected pool (`ProtectedRanges` active, unused pages guarded,
    /// no guard regions) with the specified `can_be_torn_down` setting.
    fn make_part_time_protected_allocator(
        owner: &Rc<RefCell<FakeOwner>>,
        can_be_torn_down: bool,
    ) -> Rc<RefCell<ContiguousPooledMemoryAllocator>> {
        let root = owner.borrow().inspector.root().clone_weak();
        let owner_weak =
            Rc::downgrade(&(Rc::clone(owner) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
        let alloc = ContiguousPooledMemoryAllocator::new(
            owner_weak,
            &root,
            ContiguousPooledConfig {
                heap_name: VMO_NAME,
                heap: Some(sysmem_version::make_heap("HEAP_TYPE.PROTECTED_TEST", 0)),
                size: VMO_SIZE * VMO_COUNT,
                is_always_cpu_accessible: false,
                is_ever_cpu_accessible: true,
                is_ever_zircon_accessible: true,
                is_ready: false,
                can_be_torn_down,
                enable_async_tasks: false,
            },
        );
        {
            let mut a = alloc.borrow_mut();
            a.init(0).unwrap();
            a.init_guard_region(GuardRegionConfig {
                guard_region_size: 0,
                unused_pages_guarded: true,
                unused_guard_pattern_period_bytes: None,
                unused_page_check_cycle_period: zx::MonotonicDuration::from_seconds(600),
                internal_guard_regions: false,
                crash_on_guard_failure: true,
                enable_timers: false,
            });
            a.set_ready();
        }
        alloc
    }

    #[fuchsia::test]
    async fn allocate_rollback_repatterns_unused_pages_in_cpu_accessible_pool() {
        let page_size = u64::from(zx::system_get_page_size());
        let settings = make_settings(VMO_SIZE);

        // CPU-accessible pool with unused guard pattern on every page. Verify that a post-commit
        // failure (`create_child` failing after `check_unused_range` zeroed the guard pattern)
        // re-patterns the freed pages so no false `BAD DMA WRITE` is reported.
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        {
            let mut a = alloc.borrow_mut();
            a.init(0).unwrap();
            a.init_guard_region(GuardRegionConfig {
                guard_region_size: page_size,
                unused_pages_guarded: true,
                unused_guard_pattern_period_bytes: Some(page_size),
                unused_page_check_cycle_period: zx::MonotonicDuration::from_seconds(2),
                internal_guard_regions: true,
                crash_on_guard_failure: true,
                enable_timers: false,
            });
            a.set_ready();
            a.setup_unused_pages();
        }

        let full_vmo = make_contiguous_vmo_non_duplicable(&alloc);
        assert_eq!(
            alloc.borrow_mut().allocate(
                VMO_SIZE,
                None,
                &settings,
                Some("fail-slice"),
                BUFFER_COLLECTION_ID,
                BUFFER_INDEX
            ),
            Err(zx::Status::ACCESS_DENIED)
        );
        // `used_size` must remain 0 (`trace_pool_size` was not called on failed `allocate()`).
        let inspector = owner.borrow().inspector.clone();
        assert_eq!(read_uint_prop_async(&inspector, "used_size").await, 0);
        // Only the two external guard pages carved out by `init_guard_region()` remain accounted
        // for in `region_bookkeeper`.
        assert_eq!(
            alloc.borrow().core.region_bookkeeper.allocated_bytes(),
            2 * page_size,
            "only the two external guard pages should remain allocated in region_bookkeeper"
        );

        alloc.borrow_mut().core.contiguous_vmo = Some(full_vmo);
        for _ in 0..UNUSED_CHECK_PARTIAL_COUNT {
            alloc.borrow_mut().check_unused_pages_tick();
        }
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);

        let vmo = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some("ok"), BUFFER_COLLECTION_ID, BUFFER_INDEX)
            .unwrap();
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);
        alloc.borrow_mut().delete(vmo);
    }

    #[fuchsia::test]
    async fn allocate_rollback_deletes_added_protected_range() {
        let settings = make_settings(VMO_SIZE);

        // Part-time protected pool (`ProtectedRanges` active). Verify that a post-commit failure
        // after `pr.add_range` rolls back the added protected range so `ProtectedRanges` does not
        // leak an active range.
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_part_time_protected_allocator(&owner, true);

        // First allocation establishes the 64 KiB HW range (`FakeProtectedRangesCoreControl`
        // granularity), so a second 4 KiB allocation inside that block succeeds in
        // `pr.add_range` without needing to add another HW range.
        let vmo1 = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some("p1"), BUFFER_COLLECTION_ID, 0)
            .unwrap();

        let full_vmo = make_contiguous_vmo_non_duplicable(&alloc);
        assert_eq!(
            alloc.borrow_mut().allocate(
                VMO_SIZE,
                None,
                &settings,
                Some("p2-fail"),
                BUFFER_COLLECTION_ID,
                1
            ),
            Err(zx::Status::ACCESS_DENIED)
        );

        alloc.borrow_mut().core.contiguous_vmo = Some(full_vmo);
        // If the failed allocation leaked its requested range, deleting `vmo1` alone would leave
        // the shared 64 KiB HW range active.
        alloc.borrow_mut().delete(vmo1);
        assert!(owner.borrow().protected_ranges_control.active_ranges.is_empty());
        assert!(alloc.borrow().is_empty());
    }

    #[fuchsia::test]
    async fn allocate_rollback_on_set_name_failure_deletes_standalone_protected_range() {
        let settings = make_settings(VMO_SIZE);

        // Standalone part-time protected allocation failing at `result_parent_vmo.set_name()`:
        // verifies dropping `result_parent_vmo` before rollback deletes the standalone HW range,
        // unpins its PMT, and returns the region without bumping `used_size`.
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_part_time_protected_allocator(&owner, true);
        let pmo_count_baseline = owner.borrow().bti.info().unwrap().pmo_count;

        // Inject a `set_name()` failure directly: Zircon's `zx_vmo_create_child(SLICE)` always
        // grants `ZX_RIGHT_SET_PROPERTY` on the child handle regardless of the parent VMO's rights.
        alloc.borrow_mut().core.fail_next_allocate =
            Some(AllocateFailPoint::SetName(zx::Status::ACCESS_DENIED));
        assert_eq!(
            alloc.borrow_mut().allocate(
                VMO_SIZE,
                None,
                &settings,
                Some("set-name-fail"),
                BUFFER_COLLECTION_ID,
                0
            ),
            Err(zx::Status::ACCESS_DENIED)
        );

        assert!(owner.borrow().protected_ranges_control.active_ranges.is_empty());
        assert_eq!(owner.borrow().bti.info().unwrap().pmo_count, pmo_count_baseline);
        assert_eq!(alloc.borrow().core.region_bookkeeper.allocated_bytes(), 0);
        let inspector = owner.borrow().inspector.clone();
        assert_eq!(read_uint_prop_async(&inspector, "used_size").await, 0);
        assert!(alloc.borrow().is_empty());
    }

    #[fuchsia::test]
    async fn allocate_rollback_on_pre_guard_write_failure_repatterns_unused_pages() {
        let page_size = u64::from(zx::system_get_page_size());
        let settings = make_settings(VMO_SIZE);

        // CPU-accessible pool with internal guard regions and `can_decommit = false`: stripping
        // `ZX_RIGHT_WRITE` causes `vmo().write()` for the pre-guard region to fail with
        // `ACCESS_DENIED`, exercising the `pre_write_res` rollback path.
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_allocator(&owner, false);
        {
            let mut a = alloc.borrow_mut();
            a.init(0).unwrap();
            a.core.can_decommit = false;
            a.init_guard_region(GuardRegionConfig {
                guard_region_size: page_size,
                unused_pages_guarded: true,
                unused_guard_pattern_period_bytes: Some(page_size),
                unused_page_check_cycle_period: zx::MonotonicDuration::from_seconds(2),
                internal_guard_regions: true,
                crash_on_guard_failure: true,
                enable_timers: false,
            });
            a.set_ready();
            a.setup_unused_pages();
        }

        let full_vmo = strip_contiguous_vmo_rights(&alloc, zx::Rights::WRITE);
        assert_eq!(
            alloc.borrow_mut().allocate(
                VMO_SIZE,
                None,
                &settings,
                Some("pre-guard-fail"),
                BUFFER_COLLECTION_ID,
                0
            ),
            Err(zx::Status::ACCESS_DENIED)
        );
        alloc.borrow_mut().core.contiguous_vmo = Some(full_vmo);

        let inspector = owner.borrow().inspector.clone();
        assert_eq!(read_uint_prop_async(&inspector, "used_size").await, 0);
        assert_eq!(
            alloc.borrow().core.region_bookkeeper.allocated_bytes(),
            2 * page_size,
            "only the two external guard pages should remain allocated in region_bookkeeper"
        );
        for _ in 0..UNUSED_CHECK_PARTIAL_COUNT {
            alloc.borrow_mut().check_unused_pages_tick();
        }
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);
    }

    #[fuchsia::test]
    async fn allocate_rollback_updates_loanable_metrics_for_non_dynamic_pool() {
        let settings = make_settings(VMO_SIZE);
        let pool_size = VMO_SIZE * VMO_COUNT;

        // On a non-dynamic pool, `pr.add_range()` covers the entire pool and `pr.delete_range()`
        // during rollback keeps that range active (`ranges_bytes: 0 -> pool_size`). Verify
        // `rollback_post_commit_allocation()` refreshes Inspect `loanable_bytes` immediately.
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        owner.borrow_mut().protected_ranges_control.is_dynamic = false;
        let alloc = make_part_time_protected_allocator(&owner, true);
        let inspector = owner.borrow().inspector.clone();
        assert_eq!(read_uint_prop_async(&inspector, "loanable_bytes").await, pool_size);

        // Inject a post-`add_range()` `create_child()` failure rather than stripping
        // `ZX_RIGHT_DUPLICATE` from `contiguous_vmo`, because `FakeBti::pin()` inside
        // `add_protected_range()` requires `ZX_RIGHT_DUPLICATE` on the pool VMO.
        alloc.borrow_mut().core.fail_next_allocate =
            Some(AllocateFailPoint::CreateChild(zx::Status::ACCESS_DENIED));
        assert_eq!(
            alloc.borrow_mut().allocate(
                VMO_SIZE,
                None,
                &settings,
                Some("non-dynamic-fail"),
                BUFFER_COLLECTION_ID,
                0
            ),
            Err(zx::Status::ACCESS_DENIED)
        );

        assert_eq!(read_uint_prop_async(&inspector, "loanable_bytes").await, 0);
        assert!(alloc.borrow().is_empty());
        // SAFETY: Test-only fake HW protection control; tear down the remaining non-dynamic
        // protected range cleanly before dropping `alloc`.
        unsafe {
            alloc.borrow_mut().clear_ready();
        }
    }

    #[fuchsia::test]
    async fn allocate_rollback_after_add_range_failure_returns_region() {
        let settings = make_settings(VMO_SIZE);
        let settings_64k = make_settings(64 * 1024);

        // Part-time protected pool where `pr.add_range` fails (its `use_range()` commit fails).
        // This is the only rollback path that calls `on_region_unused(Some(pr), region)`.
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_part_time_protected_allocator(&owner, true);
        let inspector = owner.borrow().inspector.clone();
        let commits_failed_before = read_uint_prop_async(&inspector, "commits_failed").await;

        // Establish a live 64 KiB HW range `[0, 64 KiB)` with `vmo1` (`[0, 4 KiB)`). Then fail a
        // 64 KiB allocation (`[4 KiB, 68 KiB)`) straddling that boundary: rollback must decommit
        // the unprotected page `[64 KiB, 68 KiB)` without decommitting inside `[0, 64 KiB)`.
        let vmo1 = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some("live-vmo1"), BUFFER_COLLECTION_ID, 0)
            .unwrap();
        assert!(alloc.borrow().core.can_decommit);
        let committed_baseline = alloc.borrow().pool_vmo_for_test().info().unwrap().committed_bytes;

        // Let `allocate()`'s own `commit_region([4 KiB, 68 KiB))` succeed, then fail the next
        // commit, which is `ProtectedRanges::add_range` -> `use_range([64 KiB, 128 KiB))`.
        alloc.borrow().core.fail_commit_region_after.set(Some(1));
        assert_eq!(
            alloc.borrow_mut().allocate(
                64 * 1024,
                None,
                &settings_64k,
                Some("add-range-fail"),
                BUFFER_COLLECTION_ID,
                1
            ),
            Err(zx::Status::NO_MEMORY)
        );
        // The injected failure was consumed by `use_range()`, not by `allocate()`'s own
        // `commit_region(region)` (whose failure would bump `commits_failed`).
        assert_eq!(alloc.borrow().core.fail_commit_region_after.get(), None);
        assert_eq!(read_uint_prop_async(&inspector, "commits_failed").await, commits_failed_before);

        // `committed_bytes` returning to exact baseline verifies `on_region_unused(Some(pr), ...)`
        // both ran (decommitting `[64 KiB, 68 KiB)`) and respected `pr` (not decommitting inside
        // the live `[0, 64 KiB)` HW range).
        assert_eq!(
            alloc.borrow().pool_vmo_for_test().info().unwrap().committed_bytes,
            committed_baseline
        );
        assert_eq!(alloc.borrow().core.region_bookkeeper.allocated_bytes(), VMO_SIZE);

        alloc.borrow_mut().delete(vmo1);
        assert_eq!(alloc.borrow().core.region_bookkeeper.allocated_bytes(), 0);
        assert!(owner.borrow().protected_ranges_control.active_ranges.is_empty());
        assert!(alloc.borrow().is_empty());
        for _ in 0..UNUSED_CHECK_PARTIAL_COUNT {
            alloc.borrow_mut().check_unused_pages_tick();
        }
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);

        // The pool remains usable.
        let vmo = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some("ok"), BUFFER_COLLECTION_ID, 2)
            .unwrap();
        alloc.borrow_mut().delete(vmo);
        assert!(owner.borrow().protected_ranges_control.active_ranges.is_empty());
        assert_eq!(alloc.borrow().failed_guard_region_checks(), 0);
    }

    #[fuchsia::test]
    async fn delete_after_clear_ready_succeeds_without_panic() {
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let alloc = make_part_time_protected_allocator(&owner, false);

        // Allocate `2 * VMO_SIZE` so the region covers both a patterned page (page 0) and a
        // loaned page (page 1), allowing us to verify `on_region_unused()` does not run.
        let alloc_size = 2 * VMO_SIZE;
        let settings = make_settings(alloc_size);
        let vmo = alloc
            .borrow_mut()
            .allocate(alloc_size, None, &settings, Some("secure-buf"), BUFFER_COLLECTION_ID, 0)
            .unwrap();
        assert!(!owner.borrow().protected_ranges_control.active_ranges.is_empty());
        assert!(alloc.borrow().core.can_decommit);

        let vmo_offset = alloc.borrow().vmo_region_offset_for_test(&vmo);
        let sentinel = alloc.borrow().core.guard_region_data[0] ^ 0xFF;
        vmo.write(&[sentinel], 0).unwrap();
        vmo.write(&[0x5Au8], VMO_SIZE).unwrap();
        let committed_before = alloc.borrow().pool_vmo_for_test().info().unwrap().committed_bytes;

        // Simulate clean SecureMem disconnect: driver clears HW ranges and disconnects, then
        // sysmem invokes `clear_ready()`.
        {
            let mut o = owner.borrow_mut();
            o.protected_ranges_control.active_ranges.clear();
            o.protected_ranges_control.disconnected = true;
        }
        // SAFETY: Simulated SecureMem disconnect tore down all HW protection ranges above.
        unsafe {
            alloc.borrow_mut().clear_ready();
        }
        assert!(!alloc.borrow().is_ready());

        // Deleting an existing VMO after `clear_ready()` must not assert on `protected_ranges`,
        // touch `ProtectedRangesCoreControl`, or access REE memory via `on_region_unused`.
        alloc.borrow_mut().delete(vmo);
        assert!(alloc.borrow().is_empty());

        let mut read_back = [0u8; 1];
        alloc.borrow().pool_vmo_for_test().read(&mut read_back, vmo_offset).unwrap();
        assert_eq!(
            read_back[0], sentinel,
            "delete() after clear_ready() must not overwrite pages via on_region_unused()"
        );
        assert!(
            alloc.borrow().pool_vmo_for_test().info().unwrap().committed_bytes >= committed_before,
            "delete() after clear_ready() must not decommit pages via on_region_unused()"
        );
    }

    #[fuchsia::test]
    fn non_cpu_accessible_physical_pool_skips_mapping_and_decommit() {
        let owner = Rc::new(RefCell::new(FakeOwner::new()));
        let root = owner.borrow().inspector.root().clone_weak();
        let owner_weak =
            Rc::downgrade(&(Rc::clone(&owner) as Rc<RefCell<dyn MemoryAllocatorOwner>>));
        let alloc = ContiguousPooledMemoryAllocator::new(
            owner_weak,
            &root,
            ContiguousPooledConfig {
                heap_name: c"tee-vdec-test",
                heap: Some(sysmem_version::make_heap("HEAP_TYPE.VDEC_TEST", 0)),
                size: VMO_SIZE * 16,
                is_always_cpu_accessible: false,
                is_ever_cpu_accessible: false,
                is_ever_zircon_accessible: false,
                is_ready: false,
                can_be_torn_down: true,
                enable_async_tasks: false,
            },
        );
        {
            let mut a = alloc.borrow_mut();
            a.init_physical(0x1000_0000).unwrap();
            assert!(
                a.core.mapping.is_none(),
                "!is_ever_cpu_accessible pools must not map their VMO"
            );
            assert!(
                !a.core.can_decommit,
                "!is_ever_cpu_accessible pools must not probe/enable decommit"
            );
            a.set_ready();
        }

        let settings = make_settings(VMO_SIZE);
        let vmo = alloc
            .borrow_mut()
            .allocate(VMO_SIZE, None, &settings, Some("vdec-buf"), BUFFER_COLLECTION_ID, 0)
            .unwrap();
        alloc.borrow_mut().delete(vmo);
        assert!(alloc.borrow().is_empty());

        // Exercise the post-commit rollback path on a `!is_ever_cpu_accessible` pool to confirm
        // `rollback_post_commit_allocation()` also skips `on_region_unused()`.
        let full_vmo = make_contiguous_vmo_non_duplicable(&alloc);
        assert_eq!(
            alloc.borrow_mut().allocate(
                VMO_SIZE,
                None,
                &settings,
                Some("vdec-fail"),
                BUFFER_COLLECTION_ID,
                1
            ),
            Err(zx::Status::ACCESS_DENIED)
        );
        alloc.borrow_mut().core.contiguous_vmo = Some(full_vmo);
        assert!(alloc.borrow().is_empty());
    }
}
